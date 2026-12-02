//! The public timetable routes answered in Rust (hub.py: public_api + timetable_query), with the same app key check,
//! per-IP limit, CORS headers, error messages and search counting. Anything else goes on to Python.

use crate::model::{local_date, Timetable};
use crate::proxy::{self, Backend};
use crate::query::{self, DepartureAsk, Groups};
use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
};
use chrono::{NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::Europe::Bratislava;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

pub struct Hub {
    pub backend: Backend,
    pub timetable: RwLock<Option<Arc<Timetable>>>,
    pub app_keys: Vec<String>,
    pub routes: Vec<String>,
    pub secure: bool,
    pub db_path: String,
    limiter: Mutex<HashMap<String, (f64, u32)>>,
}

const LIMIT_PER_HOUR: u32 = 2000; // hub.timetable_limiter

impl Hub {
    pub fn backend_address(&self) -> &str {
        self.backend.address()
    }

    pub fn from_env(backend: Backend) -> Hub {
        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        Hub {
            backend,
            timetable: RwLock::new(None),
            app_keys: env("HUB_APP_KEYS", "dev-key").split(',').map(|k| k.trim().to_string()).filter(|k| !k.is_empty()).collect(),
            routes: env("HUB_RS_ROUTES", "stops,departures,trip,path,community/delay,gtfs-rt,bus,plan,weather,drive,offline,offline/region,p2p/pack,p2p/boards,p2p/key,notices,fares,fares/zones,admin/events,admin/me,admin/notices,admin/replies,admin/audit,admin/labels,admin/releases,admin/bugs,admin/bugs/:n,admin/bugs/:n/images/:n,admin/bugs/:n/video,admin/community/trips,admin/community/reports,admin/community/stats,admin/admins,admin/settings,admin/timetable/searches,admin/timetable/status,admin/fares,admin/timetable/*,auth,admin/stats,mailbox,admin/fleet,admin/server,admin/demo,demo,admin/feeds/health,admin/lines,admin/submissions,admin/submissions/:n/images/:n,admin/templates,admin/templates/*,map,admin/releases/*,admin/site,admin/site/*,site,post:community/reports,post:community/crowd,post:bugs,post:submissions,shares,post:admin").split(',').map(|r| r.trim().to_string()).filter(|r| !r.is_empty()).collect(),
            secure: env("HUB_PUBLIC_URL", "http://localhost:8080").starts_with("https://"),
            db_path: env("HUB_DB", "hub.db"),
            limiter: Mutex::new(HashMap::new()),
        }
    }

    /// hub.RateLimiter: a fixed hour per IP and kind ("timetable" 2000, "p2p" 240, "ask" 240 questions heard).
    fn allow(&self, kind: &str, ip: &str) -> bool {
        let limit = match kind {
            "timetable" => LIMIT_PER_HOUR,
            "report" => 1200,
            "reporter" => 300,
            "bug" => 10,
            "submission" => 20,
            "share" | "eta" => 30,
            "claim" => 12,
            "survey" => 300,
            _ => 240,
        };
        let window = if kind == "claim" { 900.0 } else { 3600.0 };
        let ip = format!("{kind}|{ip}");
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs_f64();
        let mut hits = self.limiter.lock().unwrap();
        let (mut start, mut count) = hits.get(&ip).copied().unwrap_or((now, 0));
        if now - start > window {
            (start, count) = (now, 0);
        }
        if count >= limit {
            return false;
        }
        hits.insert(ip, (start, count + 1));
        if hits.len() > 50_000 {
            hits.retain(|_, v| now - v.0 <= 3600.0);
        }
        true
    }
}

/// parse_qsl + dict(): "+" is a space, blank values are left out, the last of a name wins.
pub fn parse_query(raw: Option<&str>) -> HashMap<String, String> {
    form_urlencoded::parse(raw.unwrap_or("").as_bytes()).filter(|(_, v)| !v.is_empty()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

/// The client as Python's client_ip sees it: CF-Connecting-IP / X-Forwarded-For from a LAN peer, else the peer.
fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> String {
    if proxy::trusted(peer.ip()) {
        let forwarded = headers
            .get("cf-connecting-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
            .or_else(|| headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()).map(|v| v.split(',').next().unwrap_or("").trim().to_string()))
            .filter(|v| !v.is_empty());
        if let Some(ip) = forwarded {
            return ip;
        }
    }
    peer.ip().to_string()
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn answer(hub: &Hub, status: u16, body: &Value) -> Response {
    let mut response = Response::new(Body::from(serde_json::to_vec(body).unwrap_or_default()));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let h = response.headers_mut();
    h.insert("content-type", HeaderValue::from_static("application/json; charset=utf-8"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    if hub.secure {
        h.insert("strict-transport-security", HeaderValue::from_static("max-age=31536000"));
    }
    h.insert("access-control-allow-origin", HeaderValue::from_static("*"));
    h.insert("access-control-allow-headers", HeaderValue::from_static("Content-Type, X-App-Key"));
    h.insert("access-control-allow-methods", HeaderValue::from_static("GET, POST, OPTIONS"));
    h.insert("access-control-max-age", HeaderValue::from_static("86400"));
    h.insert("x-served-by", HeaderValue::from_static("emhub-rs"));
    response
}

fn error(hub: &Hub, status: u16, message: &str) -> Response {
    answer(hub, status, &json!({"error": message}))
}

/// Every request: a Rust route when it is one and the timetable is loaded, else Python.
pub async fn entry(State(hub): State<Arc<Hub>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, request: Request) -> Response {
    let started = std::time::Instant::now();
    let path = request.uri().path().to_string();
    let version = request.headers().get("x-app-version").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let stream = request.headers().contains_key("upgrade")
        || request.headers().get("accept").and_then(|v| v.to_str().ok()).is_some_and(|a| a.contains("text/event-stream"));
    if request.method() == Method::OPTIONS {
        let mut r = Response::new(Body::empty());
        *r.status_mut() = StatusCode::NO_CONTENT;
        let h = r.headers_mut();
        h.insert("content-type", HeaderValue::from_static("text/plain"));
        h.insert("access-control-allow-origin", HeaderValue::from_static("*"));
        h.insert("access-control-allow-headers", HeaderValue::from_static("Content-Type, X-App-Key"));
        h.insert("access-control-allow-methods", HeaderValue::from_static("GET, POST, OPTIONS"));
        h.insert("access-control-max-age", HeaderValue::from_static("86400"));
        h.insert("x-served-by", HeaderValue::from_static("emhub-rs"));
        return r;
    }
    let head = request.method() == Method::HEAD;
    let mut request = request;
    if head && !path.starts_with("/api/v1/timetable/") {
        *request.method_mut() = Method::GET;
    }
    let mut response = entry_inner(hub, peer, request).await;
    if head {
        *response.body_mut() = Body::empty();
    }
    crate::health::note(&path, response.status().as_u16(), started.elapsed().as_secs_f64() * 1000.0, &version, stream);
    response
}

async fn entry_inner(hub: Arc<Hub>, peer: SocketAddr, request: Request) -> Response {
    let path = request.uri().path().to_string();
    if path == "/internal/publish" && request.method() == Method::POST {
        let headers = request.headers().clone();
        let body = axum::body::to_bytes(request.into_body(), 1024).await.unwrap_or_default();
        return crate::admin::internal_publish(peer, &headers, &body);
    }
    if path.starts_with("/internal/") {
        return error(&hub, 404, "Not found"); // between the two servers only: never passed on from outside
    }
    if let Some(route) = path.strip_prefix("/admin/api/") {
        let get = request.method() == Method::GET;
        let editor = (route.starts_with("map/") && (get || request.method() == Method::POST))
            || (get && (route == "links" || route == "links/candidates"))
            || (request.method() == Method::POST && crate::map::is_link_save(route));
        if get && route.starts_with("timetable/") && !["timetable/status", "timetable/searches"].contains(&route) && hub.routes.iter().any(|x| x == "admin/timetable/*") {
            let user = match crate::admin::current_user(request.headers()) {
                Ok(Some(u)) => u,
                Ok(None) => return error(&hub, 401, "Sign in first"),
                Err(e) => return error(&hub, 500, &e),
            };
            let query = parse_query(request.uri().query());
            let ok = crate::admin::open().is_ok_and(|c| crate::admin::allowed(&c, &user, true, route, &query, &json!(null)));
            if !ok {
                return error(&hub, 403, "Your account can't do this");
            }
            let Some(tt) = hub.timetable.read().unwrap().clone() else { return error(&hub, 503, "Timetable is loading, try again in a minute") };
            let gps = if route == "timetable/bus" { Some(crate::live::gps().await) } else { None };
            let r = route["timetable/".len()..].to_string();
            let done = tokio::task::spawn_blocking(move || timetable_query(&tt, &r, &query, gps.as_deref())).await;
            return match done {
                Ok(Ok((status, body))) => answer(&hub, status, &body),
                Ok(Err(m)) => error(&hub, 400, &m),
                Err(_) => error(&hub, 500, "Server error"),
            };
        }
        if route.starts_with("mailbox/") && hub.routes.iter().any(|x| x == "mailbox") && matches!(*request.method(), Method::GET | Method::POST) {
            return crate::mailbox::entry(route.to_string(), request).await;
        }
        if editor && hub.routes.iter().any(|x| x == "map") {
            if get && route == "map/live" {
                return crate::map::socket(request).await;
            }
            return crate::map::entry(hub.clone(), route.to_string(), request).await;
        }
        if request.method() == Method::POST && hub.routes.iter().any(|x| x == "post:admin") && crate::admin_writes::is_mine(route) {
            let (route, headers) = (route.to_string(), request.headers().clone());
            let Ok(raw) = axum::body::to_bytes(request.into_body(), 41_000_000).await else {
                return error(&hub, 413, "Request too large");
            };
            let backend = hub.backend_address().to_string();
            let tt = hub.timetable.read().unwrap().clone();
            return tokio::task::spawn_blocking(move || crate::admin_writes::save_request(&headers, &route, &raw, &backend, tt))
                .await
                .unwrap_or_else(|_| error(&hub, 500, "Server error"));
        }
        let query = parse_query(request.uri().query());
        let tt = hub.timetable.read().unwrap().clone();
        if let Some(response) = crate::admin::route(request.method(), route, request.headers(), &query, &hub.routes, tt).await {
            return response;
        }
        return proxy::forward(&hub.backend, peer, request).await;
    }
    let path = path.as_str();
    if hub.routes.iter().any(|x| x == "demo") {
        let get = request.method() == Method::GET;
        if get && path == "/api/v1/health" {
            return answer(&hub, 200, &json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}));
        }
        if get && (path == "/api/v1/demo/apk" || path == "/api/v1/demo/live") {
            let given = request.headers().get("x-app-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
            if !hub.app_keys.iter().any(|k| same(&given, k)) {
                return error(&hub, 401, "Missing or wrong app key");
            }
            if path == "/api/v1/demo/apk" {
                return match crate::demo::apk() {
                    Some(bytes) => {
                        let mut r = Response::new(Body::from(bytes));
                        r.headers_mut().insert("content-type", HeaderValue::from_static("application/vnd.android.package-archive"));
                        r.headers_mut().insert("x-served-by", HeaderValue::from_static("emhub-rs"));
                        r
                    }
                    None => error(&hub, 404, "No demo build uploaded"),
                };
            }
            let query = parse_query(request.uri().query());
            let device = crate::admin_writes::clean_pub(query.get("id").map(|x| json!(x)).as_ref(), 64);
            let upgrade = request.headers().get("upgrade").and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_lowercase().contains("websocket"));
            if device.is_empty() || !upgrade || !request.headers().contains_key("sec-websocket-key") {
                return error(&hub, 400, "id and a WebSocket request are required");
            }
            use axum::extract::FromRequestParts;
            let (mut parts, _) = request.into_parts();
            return match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
                Ok(ws) => ws.max_message_size(64_000).on_upgrade(move |socket| crate::demo::run_socket(socket, device)),
                Err(e) => axum::response::IntoResponse::into_response(e),
            };
        }
        let post = request.method() == Method::POST;
        if let Some((_, lang)) = crate::pages::site_route(path).filter(|p| p.0 == "openday" && (get || post) && hub.routes.iter().any(|x| x == "site")) {
            let qr = parse_query(request.uri().query()).get("z").map(String::as_str) == Some("qr");
            let allowed = !post || hub.allow("survey", &client_ip(request.headers(), peer));
            let body = if post { Some(axum::body::to_bytes(request.into_body(), 10_000).await.unwrap_or_default()) } else { None };
            let made = tokio::task::spawn_blocking(move || crate::demo::openday(lang, body.as_deref(), qr && !post, allowed)).await;
            return match made {
                Ok(Ok((200, "text/html", page, _))) => html(&hub, page),
                Ok(Ok((303, _, _, Some(to)))) => {
                    let mut r = Response::new(Body::empty());
                    *r.status_mut() = StatusCode::SEE_OTHER;
                    r.headers_mut().insert("location", HeaderValue::from_str(&to).unwrap_or(HeaderValue::from_static("/")));
                    r
                }
                Ok(Ok((status, _, text, _))) => answer(&hub, status, &serde_json::from_str(&text).unwrap_or(json!({}))),
                Ok(Err(e)) => error(&hub, 500, &e),
                Err(_) => error(&hub, 500, "Server error"),
            };
        }
    }
    if hub.routes.iter().any(|x| x == "auth") && !path.starts_with("/api/") {
        let method = request.method().clone();
        let headers = request.headers().clone();
        let query = parse_query(request.uri().query());
        let ip = client_ip(&headers, peer);
        let reads = method == Method::POST && (path == "/auth/login" || path == "/auth/invite");
        let (request, body) = if reads {
            (None, axum::body::to_bytes(request.into_body(), 10_000).await.unwrap_or_default())
        } else {
            (Some(request), Default::default())
        };
        if let Some(r) = crate::auth::entry(path, &method, &headers, &query, &ip, &body).await {
            return r;
        }
        let Some(request) = request else { return error(&hub, 404, "Not found") };
        return entry_pages(hub, peer, path, request).await;
    }
    entry_pages(hub, peer, path, request).await
}

async fn entry_pages(hub: Arc<Hub>, peer: SocketAddr, path: &str, request: Request) -> Response {
    if request.method() == Method::GET && hub.routes.iter().any(|x| x == "site") {
        match crate::pages::public_page(path) {
            Some(Ok(("text/html", body))) => return html(&hub, body),
            Some(Ok((kind, body))) => {
                let mut r = Response::new(Body::from(body));
                let h = r.headers_mut();
                h.insert("content-type", HeaderValue::from_static(kind));
                h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
                h.insert("referrer-policy", HeaderValue::from_static("same-origin"));
                if hub.secure {
                    h.insert("strict-transport-security", HeaderValue::from_static("max-age=31536000"));
                }
                h.insert("x-served-by", HeaderValue::from_static("emhub-rs"));
                return r;
            }
            Some(Err(e)) => eprintln!("[emhub-rs] {path}: {e}"),
            None => {}
        }
    }
    // "stops" for /api/v1/timetable/stops, "community/delay" for /api/v1/community/delay
    let route = path.strip_prefix("/api/v1/timetable/").or_else(|| path.strip_prefix("/api/v1/")).map(str::to_string);
    let tt = hub.timetable.read().unwrap().clone();
    let route_name = route.clone().unwrap_or_default();
    if hub.routes.iter().any(|x| x == "shares") && is_share_or_eta(path, request.method(), &route_name) {
        return shares_and_eta(&hub, peer, path, &route_name, request).await;
    }
    if request.method() == Method::POST && !path.starts_with("/api/v1/timetable/") && POSTS.contains(&route_name.as_str()) && hub.routes.iter().any(|x| x == &format!("post:{route_name}")) {
        return post(&hub, peer, &route_name, request).await;
    }
    let mine = matches!(*request.method(), Method::GET | Method::HEAD)
        && route.as_ref().is_some_and(|r| hub.routes.iter().any(|x| x == r) && OUTSIDE_TIMETABLE.contains(&r.as_str()) != path.starts_with("/api/v1/timetable/"))
        && tt.is_some();
    if !mine {
        return proxy::forward(&hub.backend, peer, request).await;
    }
    let (route, tt) = (route.unwrap(), tt.unwrap());
    let timetable_route = path.starts_with("/api/v1/timetable/");
    let given = request.headers().get("x-app-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if !hub.app_keys.iter().any(|k| same(&given, k)) {
        return error(&hub, 401, "Missing or wrong app key");
    }
    let kind = match route.as_str() { _ if timetable_route => "timetable", "p2p/pack" => "p2p", "p2p/boards" | "gtfs-rt" => "ask", _ => "" };
    if !kind.is_empty() && !hub.allow(kind, &client_ip(request.headers(), peer)) {
        return error(&hub, 429, "Too many requests");
    }
    let query = parse_query(request.uri().query());
    let head = request.method() == Method::HEAD;
    let hub2 = hub.clone();
    let route2 = route.clone();
    if route == "weather" || route == "drive" {
        let mut response = match extras_query(&route, &query).await {
            Ok((status, body)) => answer(&hub, status, &body),
            Err(message) => error(&hub, 400, &message),
        };
        if head {
            *response.body_mut() = Body::empty();
        }
        return response;
    }
    if route == "plan" {
        let mut response = match crate::planapi::plan_answer(tt, query.clone()).await {
            Ok((status, body)) => {
                count_search(&hub, &route, &query, status, &body);
                answer(&hub, status, &body)
            }
            Err(message) => error(&hub, 400, &message),
        };
        if head {
            *response.body_mut() = Body::empty();
        }
        return response;
    }
    if route == "gtfs-rt" {
        let gps = crate::live::gps().await;
        return match tokio::task::spawn_blocking(move || gtfs_rt(&tt, &gps)).await {
            Ok(Ok(bytes)) => {
                let mut response = Response::new(if head { Body::empty() } else { Body::from(bytes) });
                response.headers_mut().insert("content-type", HeaderValue::from_static("application/x-protobuf"));
                response.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
                response
            }
            Ok(Err(message)) => error(&hub, 500, &message),
            Err(_) => error(&hub, 500, "Server error"),
        };
    }
    let gps = if matches!(route.as_str(), "bus" | "p2p/pack" | "p2p/boards") { Some(crate::live::gps().await) } else { None };
    let result = tokio::task::spawn_blocking(move || {
        if route2 == "community/delay" {
            community_query(&tt, &query).map(|(s, b)| (s, b, query))
        } else if !timetable_route {
            public_query(&tt, &route2, &query, gps.as_deref()).map(|(s, b)| (s, b, query))
        } else {
            timetable_query(&tt, &route2, &query, gps.as_deref()).map(|(s, b)| (s, b, query))
        }
    })
    .await;
    let mut response = match result {
        Ok(Ok((status, body, query))) => {
            count_search(&hub2, &route, &query, status, &body);
            answer(&hub, status, &body)
        }
        Ok(Err(message)) => error(&hub, 400, &message),
        Err(_) => error(&hub, 500, "Server error"),
    };
    if head {
        *response.body_mut() = Body::empty();
    }
    response
}

fn int_param(q: &HashMap<String, String>, key: &str, default: i64) -> Result<i64, String> {
    match q.get(key) {
        None => Ok(default),
        Some(v) => v.trim().parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: '{v}'")),
    }
}

fn float_param(v: &str) -> Result<f64, String> {
    v.trim().parse::<f64>().map_err(|_| format!("could not convert string to float: '{v}'"))
}

pub fn limit(q: &HashMap<String, String>, default: i64, top: i64) -> Result<usize, String> {
    Ok(int_param(q, "n", default)?.min(top).max(1) as usize)
}

/// Epoch seconds, or a local ISO time ("2026-09-30T07:00"); empty = now (hub.when_param).
pub fn when_param(value: Option<&String>) -> Result<i64, String> {
    let Some(v) = value else { return Ok(crate::community::now()) };
    if (9..=11).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(v.parse().unwrap());
    }
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(v) {
        return Ok(t.timestamp());
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H", "%Y-%m-%d %H"] {
        if let Ok(local) = NaiveDateTime::parse_from_str(v, format) {
            if let Some(t) = Bratislava.from_local_datetime(&local).earliest() {
                return Ok(t.timestamp());
            }
        }
    }
    if let Ok(d) = NaiveDate::parse_from_str(v, "%Y-%m-%d") {
        if let Some(t) = Bratislava.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap()).earliest() {
            return Ok(t.timestamp());
        }
    }
    Err(format!("Invalid isoformat string: '{v}'"))
}

/// (HTTP status, body) for GET timetable/<route> (hub.timetable_query); Err: a bad parameter (400).
pub fn timetable_query(t: &Timetable, route: &str, q: &HashMap<String, String>, gps: Option<&crate::live::Gps>) -> Result<(u16, Value), String> {
    let groups = Groups::parse(q.get("modes").map(String::as_str));
    let new_app = q.contains_key("modes");
    match route {
        "stops" => {
            if let Some(text) = q.get("q") {
                return Ok((200, json!({"stops": query::search(t, text, limit(q, 18, 50)?, &groups, new_app)})));
            }
            if let (Some(lat), Some(lon)) = (q.get("lat"), q.get("lon")) {
                let (lat, lon) = (float_param(lat)?, float_param(lon)?);
                let radius = int_param(q, "radius", 300)?.min(2000);
                return Ok((200, json!({"stops": query::near(t, lat, lon, radius as f64, limit(q, 10, 50)?, &groups)})));
            }
            Ok((400, json!({"error": "q or lat and lon are required"})))
        }
        "departures" => {
            let stations: Vec<u32> = if let Some(ids) = q.get("stop") {
                ids.split(',').flat_map(|i| if i.starts_with("town:") { t.resolve_many(i) } else { t.by_id.get(i).copied().into_iter().collect() }).collect()
            } else if let (Some(lat), Some(lon)) = (q.get("lat"), q.get("lon")) {
                let (lat, lon) = (float_param(lat)?, float_param(lon)?);
                let radius = int_param(q, "radius", 150)?.min(1000);
                query::near(t, lat, lon, radius as f64, 20, &groups).iter().filter_map(|s| s["id"].as_str().and_then(|id| t.by_id.get(id).copied())).collect()
            } else {
                return Ok((400, json!({"error": "stop or lat and lon are required"})));
            };
            let exclude: Vec<&str> = q.get("exclude").map(|e| e.split(',').filter(|f| !f.is_empty()).collect()).unwrap_or_default();
            let ask = DepartureAsk {
                when: when_param(q.get("time"))?,
                limit: limit(q, 30, 200)?,
                exclude,
                ending: matches!(q.get("ending").map(String::as_str), Some("1" | "true")),
                groups,
            };
            let rows = query::departures(t, &stations, &ask);
            Ok((200, json!({"departures": rows, "stops": stations.iter().map(|&s| t.station_json(s)).collect::<Vec<_>>()})))
        }
        "trip" => {
            let id = q.get("id").map(String::as_str).unwrap_or("");
            if !trip_id_shape(id) {
                return Ok((404, json!({"error": "No such trip"})));
            }
            match query::trip(t, id)? {
                Some(trip) => Ok((200, trip)),
                None => Ok((404, json!({"error": "No such trip"}))),
            }
        }
        "bus" => {
            // 1.52.0: the apps read sadzv themselves and ask here when its bus is old, missing or (2.19.0) not checked
            let number = |k: &str| match q.get(k) { None => Some(0), Some(v) => v.trim().parse::<i64>().ok() };
            let (Some(line_id), Some(trip)) = (number("lineId"), number("trip")) else {
                return Ok((400, json!({"error": "lineId and trip are numbers"})));
            };
            let empty = crate::live::Gps::default();
            Ok((200, crate::live::bus_answer(t, gps.unwrap_or(&empty), line_id, trip, crate::community::now())))
        }
        "offline" => Ok((200, json!({"version": t.built as i64, "regions": crate::extras::REGIONS.iter()
            .map(|(id, name, bbox)| json!({"id": id, "name": name, "bbox": bbox})).collect::<Vec<_>>()}))),
        "offline/region" => {
            let rail = matches!(q.get("rail").map(String::as_str), Some("1" | "true"));
            match q.get("id").and_then(|id| crate::extras::offline_region(t, id, rail)) {
                Some(pack) => Ok((200, (*pack).clone())),
                None => Ok((404, json!({"error": "No such region"}))),
            }
        }
        "path" => {
            // EM-0064: the roads between a trip's stops, as drawn or snapped: of the stations near each position,
            // a pair with a road trace between them; [] without one (a straight line).
            let mut stops: Vec<Vec<f64>> = Vec::new();
            for p in q.get("stops").map(String::as_str).unwrap_or("").split(';').filter(|p| !p.is_empty()) {
                match p.split(',').take(2).map(|x| x.trim().parse::<f64>()).collect::<Result<Vec<f64>, _>>() {
                    Ok(point) => stops.push(point),
                    Err(_) => return Ok((400, json!({"error": "stops: lat,lon;lat,lon;..."}))),
                }
            }
            stops.truncate(80);
            let all = Groups::parse(Some("bus,city,rail"));
            let mut near: Vec<Vec<String>> = Vec::new();
            for p in &stops {
                if p.len() != 2 {
                    return Err(format!("not enough values to unpack (expected 2, got {})", p.len()));
                }
                near.push(query::near(t, p[0], p[1], 300.0, 5, &all).iter().filter_map(|s| s["id"].as_str().map(str::to_string)).collect());
            }
            let hops: Vec<Value> = near
                .windows(2)
                .map(|w| {
                    w[0].iter()
                        .flat_map(|x| w[1].iter().map(move |y| format!("{x}>{y}")))
                        .find_map(|key| t.traces().segments.get(&key).map(|v| (**v).clone()))
                        .unwrap_or_else(|| json!([]))
                })
                .collect();
            Ok((200, json!({"hops": hops})))
        }
        _ => Ok((404, json!({"error": "Not found"}))),
    }
}

/// The public API's writes Rust takes (named "post:<route>" in HUB_RS_ROUTES).
const POSTS: [&str; 4] = ["community/reports", "community/crowd", "bugs", "submissions"];

/// A public POST: the app key, the body (Python reads up to 20 MB, then each route its own limit), the route.
async fn post(hub: &Arc<Hub>, peer: SocketAddr, route: &str, request: Request) -> Response {
    let given = request.headers().get("x-app-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if !hub.app_keys.iter().any(|k| same(&given, k)) {
        return error(hub, 401, "Missing or wrong app key");
    }
    let ip = client_ip(request.headers(), peer);
    let limit = if route == "bugs" { 90_000_000 } else { 20_000_000 };
    let tt = hub.timetable.read().unwrap().clone();
    let Ok(raw) = axum::body::to_bytes(request.into_body(), limit).await else {
        return error(hub, 413, "Request too large");
    };
    let (hub2, route) = (hub.clone(), route.to_string());
    let result = tokio::task::spawn_blocking(move || {
        let mut allow = |kind: &str, key: &str| hub2.allow(kind, key);
        match route.as_str() {
            "community/reports" => crate::writes::report(&raw, &mut allow, &ip).map(|(s, b)| (s, b, None)),
            "bugs" => crate::bugs::submit(&raw, &mut allow, &ip),
            "submissions" => crate::writes::submission(tt.as_deref(), &raw, &mut allow, &ip).map(|(s, b)| (s, b, None)),
            _ => crate::writes::crowd(&raw, &mut allow, &ip).map(|(s, b)| (s, b, None)),
        }
    })
    .await;
    match result {
        Ok(Ok((status, body, new_bug))) => {
            if let Some(id) = new_bug {
                crate::mail::send_bug_mails(&serde_json::json!({"kind": "bug-created", "id": id}));
            }
            answer(hub, status, &body)
        }
        Ok(Err(message)) => error(hub, 400, &message),
        Err(_) => error(hub, 500, "Server error"),
    }
}

fn html(hub: &Hub, body: String) -> Response {
    let mut r = Response::new(Body::from(body));
    let h = r.headers_mut();
    h.insert("content-type", HeaderValue::from_static("text/html; charset=utf-8"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    h.insert("x-frame-options", HeaderValue::from_static("DENY"));
    h.insert("cache-control", HeaderValue::from_static("no-store"));
    h.insert("content-security-policy", HeaderValue::from_static(CSP));
    if hub.secure {
        h.insert("strict-transport-security", HeaderValue::from_static("max-age=31536000"));
    }
    h.insert("x-served-by", HeaderValue::from_static("emhub-rs"));
    r
}

pub const CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; \
font-src https://fonts.gstatic.com; img-src 'self' data:; connect-src 'self'; frame-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'; object-src 'none'";

fn is_share_or_eta(path: &str, method: &Method, route: &str) -> bool {
    let api = path.starts_with("/api/v1/") && !path.starts_with("/api/v1/timetable/");
    (method == Method::GET && path.starts_with("/eta/"))
        || (api && matches!(*method, Method::GET | Method::POST) && (route.starts_with("shares") || (route.starts_with("eta") && method == Method::POST)))
}

/// Shares (with their live socket), arrival links and the arrival page (is_share_or_eta said it is one).
async fn shares_and_eta(hub: &Arc<Hub>, peer: SocketAddr, path: &str, route: &str, request: Request) -> Response {
    shares_and_eta_inner(hub, peer, path, route, request).await
}

async fn shares_and_eta_inner(hub: &Arc<Hub>, peer: SocketAddr, path: &str, route: &str, request: Request) -> Response {
    let method = request.method().clone();
    if method == Method::GET && path.starts_with("/eta/") {
        return html(hub, crate::shares::eta_page(&path["/eta/".len()..]));
    }
    if method == Method::GET && route == "shares/live" {
        let query = parse_query(request.uri().query());
        let upgrade = request.headers().get("upgrade").and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_lowercase().contains("websocket"));
        let found = crate::shares::socket_share(&query);
        let (Some((id, owner)), true, true) = (found, upgrade, request.headers().contains_key("sec-websocket-key")) else {
            return error(hub, 404, "No such share, or not a WebSocket request");
        };
        use axum::extract::FromRequestParts;
        let (mut parts, _) = request.into_parts();
        return match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
            Ok(ws) => ws.max_message_size(64_000).on_upgrade(move |socket| crate::shares::run_socket(socket, id, owner)),
            Err(e) => axum::response::IntoResponse::into_response(e),
        };
    }
    let given = request.headers().get("x-app-key").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if !hub.app_keys.iter().any(|k| same(&given, k)) {
        return error(hub, 401, "Missing or wrong app key");
    }
    let ip = client_ip(request.headers(), peer);
    let query = parse_query(request.uri().query());
    let raw = axum::body::to_bytes(request.into_body(), 20_000_000).await.unwrap_or_default();
    let mut allow = |kind: &str| hub.allow(kind, &ip);
    let result = if route.starts_with("shares") {
        crate::shares::share_api(method == Method::GET, route, &query, &raw, &mut allow)
    } else {
        crate::shares::eta_api(route, &raw, &mut allow)
    };
    match result {
        Ok((status, body)) => answer(hub, status, &body),
        Err(message) => error(hub, 400, &message),
    }
}

/// The public routes outside /api/v1/timetable/ that Rust answers.
const OUTSIDE_TIMETABLE: [&str; 8] = ["gtfs-rt", "community/delay", "p2p/pack", "p2p/boards", "p2p/key", "notices", "fares", "fares/zones"];

/// 2.14: GET gtfs-rt, the delays riders and GPS give now as a GTFS-Realtime feed (protobuf, FULL_DATASET): one
/// TripUpdate per bus with a delay, trip_id "<feed>:<trip_id>" as in emHUB's timetable, start_date its service day.
fn gtfs_rt(t: &Timetable, gps: &crate::live::Gps) -> Result<Vec<u8>, String> {
    let reported = crate::community::reported_since(crate::community::now() - 45 * 60)?;
    let mut delay_of = |keys: &[String]| keys.iter().filter(|k| reported.contains(*k)).find_map(|k| crate::community::trip_delay(k).ok().flatten());
    let vehicles = crate::live::vehicles(t, crate::community::now(), (47.0, 16.5, 50.0, 23.0), &mut delay_of, gps, true);
    let mut feed = Vec::new();
    let mut header = Vec::new();
    pb_bytes(&mut header, 1, b"2.0");
    pb_varint_field(&mut header, 2, 0);
    pb_varint_field(&mut header, 3, crate::community::now() as u64);
    pb_bytes(&mut feed, 1, &header);
    for v in vehicles.iter().filter(|v| v["delay"].is_i64()) {
        let id = v["tripId"].as_str().unwrap_or("");
        let Some((trip_id, day)) = id.rsplit_once(':') else { continue };
        let mut trip = Vec::new();
        pb_bytes(&mut trip, 1, trip_id.as_bytes());
        pb_bytes(&mut trip, 3, day.as_bytes());
        let mut update = Vec::new();
        pb_bytes(&mut update, 1, &trip);
        pb_varint_field(&mut update, 5, v["delay"].as_i64().unwrap_or(0) as i32 as i64 as u64);
        let mut entity = Vec::new();
        pb_bytes(&mut entity, 1, id.as_bytes());
        pb_bytes(&mut entity, 3, &update);
        pb_bytes(&mut feed, 2, &entity);
    }
    Ok(feed)
}

fn pb_varint(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push((x as u8) | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

fn pb_varint_field(out: &mut Vec<u8>, field: u64, x: u64) {
    pb_varint(out, field << 3);
    pb_varint(out, x);
}

fn pb_bytes(out: &mut Vec<u8>, field: u64, bytes: &[u8]) {
    pb_varint(out, field << 3 | 2);
    pb_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

#[cfg(test)]
mod pb_tests {
    #[test]
    fn varints() {
        let mut out = Vec::new();
        super::pb_varint_field(&mut out, 5, -60i32 as i64 as u64);
        assert_eq!(out, [0x28, 0xc4, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]);
        out.clear();
        super::pb_bytes(&mut out, 1, b"2.0");
        assert_eq!(out, [0x0a, 3, b'2', b'.', b'0']);
    }
}

fn slovak_point(q: &HashMap<String, String>) -> Option<(f64, f64)> {
    let lat: f64 = q.get("lat")?.trim().parse().ok()?;
    let lon: f64 = q.get("lon")?.trim().parse().ok()?;
    (47.0 < lat && lat < 50.0 && 16.5 < lon && lon < 23.0).then_some((lat, lon))
}

/// int(x, 16) as Python reads it (sign, 0x, underscores between digits), masked to 24 bits.
fn hex_code(x: &str) -> Option<u32> {
    let x = x.trim();
    let (negative, x) = match x.strip_prefix('-') { Some(r) => (true, r), None => (false, x.strip_prefix('+').unwrap_or(x)) };
    let x = x.strip_prefix("0x").or_else(|| x.strip_prefix("0X")).unwrap_or(x);
    if x.is_empty() || x.starts_with('_') || x.ends_with('_') || x.contains("__") {
        return None;
    }
    let v = i128::from_str_radix(&x.replace('_', ""), 16).ok()?;
    Some(((if negative { -v } else { v }) & 0xFFFFFF) as u32)
}

/// GET p2p/pack, p2p/boards, p2p/key, notices, fares (hub.public_api).
pub fn public_query(t: &Timetable, route: &str, q: &HashMap<String, String>, gps: Option<&crate::live::Gps>) -> Result<(u16, Value), String> {
    let empty = crate::live::Gps::default();
    let gps = gps.unwrap_or(&empty);
    match route {
        "p2p/pack" => match slovak_point(q) {
            None => Ok((400, json!({"error": "lat and lon in Slovakia"}))),
            Some((lat, lon)) => Ok((200, crate::p2p::pack(t, gps, crate::live::round_to(lat, 3), crate::live::round_to(lon, 3))?)),
        },
        "p2p/boards" => {
            let codes: Option<Vec<u32>> = q.get("codes").map(String::as_str).unwrap_or("").split(',').filter(|x| !x.is_empty()).map(hex_code).collect();
            let codes: Vec<u32> = codes.map(|c| c.into_iter().take(3).collect()).unwrap_or_default();
            let point = if codes.is_empty() && q.get("codes").is_some_and(|c| c.split(',').any(|x| !x.is_empty() && hex_code(x).is_none())) { None } else { slovak_point(q) };
            match point {
                Some((lat, lon)) if !codes.is_empty() => Ok((200, crate::p2p::asked(t, gps, &codes, crate::live::round_to(lat, 3), crate::live::round_to(lon, 3))?)),
                _ => Ok((400, json!({"error": "codes, and lat and lon in Slovakia"}))),
            }
        }
        "p2p/key" => {
            use base64::Engine;
            let key = crate::p2p::key().ok_or("no p2p key")?;
            Ok((200, json!({"key": base64::engine::general_purpose::STANDARD.encode(crate::p2p::public_der(&key))})))
        }
        "notices" => Ok((200, json!({"notices": crate::community::active_notices()?}))),
        "fares" => Ok((200, t.fares.clone())),
        "fares/zones" => Ok(crate::fares::zones_query(q)),
        _ => Ok((404, json!({"error": "Not found"}))),
    }
}

/// GET community/delay (hub.public_api): riders' delay, the usual one and how full the bus is.
pub fn community_query(t: &Timetable, q: &HashMap<String, String>) -> Result<(u16, Value), String> {
    let key: String = q.get("trip").map(|k| k.trim().chars().take(300).collect()).unwrap_or_default();
    if key.is_empty() {
        return Ok((400, json!({"error": "trip is required"})));
    }
    Ok((200, crate::community::community_delay(Some(t), &key)?))
}

/// GET timetable/weather and timetable/drive (hub.timetable_query): asked of Open-Meteo and OSRM.
async fn extras_query(route: &str, q: &HashMap<String, String>) -> Result<(u16, Value), String> {
    let floats = |key: &str, n: usize| -> Vec<f64> {
        let parts: Vec<&str> = q.get(key).map(String::as_str).unwrap_or("").split(',').take(2).collect();
        let parsed: Option<Vec<f64>> = parts.iter().map(|x| x.trim().parse::<f64>().ok().map(|f| crate::live::round_to(f, n))).collect();
        parsed.unwrap_or_default()
    };
    if route == "weather" {
        let (Some(lat), Some(lon)) = (q.get("lat").and_then(|v| v.trim().parse::<f64>().ok()), q.get("lon").and_then(|v| v.trim().parse::<f64>().ok())) else {
            return Ok((400, json!({"error": "lat and lon are required"})));
        };
        if !(47.0 < lat && lat < 51.0 && 16.0 < lon && lon < 23.5) {
            return Ok((400, json!({"error": "That place is outside Slovakia"})));
        }
        return Ok(match crate::extras::weather(lat, lon).await {
            Some(w) => (200, w),
            None => (502, json!({"error": "No weather right now"})),
        });
    }
    let (a, b) = (floats("from", 3), floats("to", 4));
    let ok = |p: &Vec<f64>| p.len() == 2 && 47.0 < p[0] && p[0] < 51.0 && 16.0 < p[1] && p[1] < 23.5;
    if !ok(&a) || !ok(&b) {
        return Ok((400, json!({"error": "from and to: lat,lon in Slovakia"})));
    }
    Ok(match crate::extras::drive((a[0], a[1]), (b[0], b[1])).await {
        Ok(Some(seconds)) => (200, json!({"seconds": seconds})),
        _ => (502, json!({"error": "No route by car"})),
    })
}

/// re.fullmatch(r"[^:]+:.+:\d{8}", id)
fn trip_id_shape(id: &str) -> bool {
    let Some((feed, rest)) = id.split_once(':') else { return false };
    if feed.is_empty() || id.len() < 8 {
        return false;
    }
    let (middle, day) = rest.split_at(rest.len().saturating_sub(8));
    day.len() == 8 && day.bytes().all(|b| b.is_ascii_digit()) && middle.len() >= 2 && middle.ends_with(':') && !middle[..middle.len() - 1].is_empty()
}

/// What riders search, counted per day (hub.count_search): each pair of stops a connection was asked for and whether
/// nothing was found, and stop names typed that matched no stop. The apps' searches ahead (pre=1) don't count.
fn count_search(hub: &Hub, route: &str, q: &HashMap<String, String>, status: u16, body: &Value) {
    if status != 200 || q.contains_key("pre") {
        return;
    }
    let (kind, a, b, empty) = if route == "plan" {
        let none = body["connections"].as_array().map_or(true, Vec::is_empty);
        ("route", body["from"]["id"].as_str().unwrap_or("").to_string(), body["to"]["id"].as_str().unwrap_or("").to_string(), i64::from(none))
    } else if route == "stops" {
        let Some(text) = q.get("q") else { return };
        let n = text.trim().chars().count();
        if !body["stops"].as_array().is_some_and(Vec::is_empty) || !(4..=40).contains(&n) {
            return;
        }
        ("stop", crate::text::fold_joined(text), String::new(), 1)
    } else {
        return;
    };
    let day = local_date(chrono::Utc::now().timestamp()).format("%Y-%m-%d").to_string();
    let path = hub.db_path.clone();
    tokio::task::spawn_blocking(move || {
        let result = rusqlite::Connection::open(&path).and_then(|conn| {
            conn.busy_timeout(std::time::Duration::from_secs(10))?;
            conn.execute(
                "INSERT INTO search_stats(day, kind, a, b, n, empty) VALUES (?1,?2,?3,?4,1,?5)
                 ON CONFLICT(day, kind, a, b) DO UPDATE SET n=n+1, empty=empty+excluded.empty",
                rusqlite::params![day, kind, a, b, empty],
            )
        });
        if let Err(e) = result {
            eprintln!("[emhub-rs] search count: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trip_ids() {
        assert!(trip_id_shape("sad-zvolen-as:123-4:20261128"));
        assert!(trip_id_shape("a:b:c:20261128"));
        assert!(!trip_id_shape("a::20261128"));
        assert!(!trip_id_shape(":b:20261128"));
        assert!(!trip_id_shape("a:b:2026112"));
        assert!(!trip_id_shape("a:b:20261128x"));
    }

    #[test]
    fn queries() {
        let q = parse_query(Some("q=zvolen+as&n=&modes=bus%2Crail&n=5"));
        assert_eq!(q["q"], "zvolen as");
        assert_eq!(q["n"], "5");
        assert_eq!(q["modes"], "bus,rail");
        assert_eq!(when_param(Some(&"1795900000".to_string())), Ok(1795900000));
        assert!(when_param(Some(&"nope".to_string())).is_err());
    }
}
