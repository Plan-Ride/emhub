//! Signing in and the pages around it (hub.py: password_login, sessions, invites, Authentik over OpenID Connect with
//! PKCE, sync_roles, group_access, logout), the dashboard, login and invite pages and their static files, /f and the
//! app links file, and POST settings/test-oidc.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const SESSION_DAYS: i64 = 14;
const APP_CERTS: [&str; 4] = [
    "F3:FD:B9:E8:A6:22:ED:94:6E:66:08:55:B1:3E:E6:D3:1E:87:5B:EE:C3:2B:04:58:A0:1B:F9:E7:10:98:AC:6B",
    "F7:31:02:25:C5:6F:3C:CA:D3:67:11:EC:3C:6B:2C:CF:79:7F:25:B2:97:4F:3C:01:4D:E4:1F:38:00:9F:5A:FA",
    "8B:D4:13:A3:90:62:0C:E7:68:72:4C:29:17:A6:73:71:F8:E8:9F:5A:88:F9:C8:E1:C9:4A:8C:46:AE:7C:3F:5D",
    "1F:28:6B:2E:70:27:60:C2:23:62:70:85:85:40:38:5A:01:2D:8E:80:CD:34:BF:7E:35:CE:EF:90:E2:D1:DA:F2",
];
const WELL_KNOWN: &str = "/.well-known/openid-configuration";

fn now() -> i64 {
    crate::community::now()
}

fn public() -> String {
    std::env::var("HUB_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:8080".into()).trim_end_matches('/').to_string()
}

fn secure() -> bool {
    public().starts_with("https://")
}

fn setting(conn: &rusqlite::Connection, k: &str) -> String {
    crate::admin_views::full_setting(conn, k)
}

fn token_hash(token: &str) -> String {
    format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(token.as_bytes()))
}

fn b64url(raw: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

// ---- answers

fn headers_common(r: &mut Response) {
    let h = r.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("referrer-policy", HeaderValue::from_static("same-origin"));
    if secure() {
        h.insert("strict-transport-security", HeaderValue::from_static("max-age=31536000"));
    }
    h.insert("x-served-by", HeaderValue::from_static("emhub-rs"));
}

/// 303 to `location`, with cookies (Handler.redirect).
fn redirect(location: &str, cookies: &[String]) -> Response {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = StatusCode::SEE_OTHER;
    r.headers_mut().insert("content-type", HeaderValue::from_static("text/plain"));
    if let Ok(v) = HeaderValue::from_str(location) {
        r.headers_mut().insert("location", v);
    }
    for c in cookies {
        if let Ok(v) = HeaderValue::from_str(c) {
            r.headers_mut().append("set-cookie", v);
        }
    }
    headers_common(&mut r);
    r
}

fn json_answer(status: u16, v: &Value) -> Response {
    let mut r = Response::new(Body::from(v.to_string()));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    r.headers_mut().insert("content-type", HeaderValue::from_static("application/json; charset=utf-8"));
    headers_common(&mut r);
    r
}

fn static_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var("HUB_HOME").unwrap_or_else(|_| "/opt/emhub".into())).join("static")
}

/// A file of static/ (Handler.static); HTML gets the pages' headers, `csp` instead of the usual one.
fn page(name: &str, kind: &'static str, extra: &[(&'static str, &str)], csp: Option<&str>) -> Response {
    let Ok(bytes) = std::fs::read(static_dir().join(name)) else { return json_answer(404, &json!({"error": "Not found"})) };
    let mut r = Response::new(Body::from(bytes));
    let ctype = if kind == "text/html" { "text/html; charset=utf-8" } else { kind };
    r.headers_mut().insert("content-type", HeaderValue::from_static(ctype));
    if kind == "text/html" {
        r.headers_mut().insert("x-frame-options", HeaderValue::from_static("DENY"));
        r.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
        if let Ok(v) = HeaderValue::from_str(csp.unwrap_or(crate::api::CSP)) {
            r.headers_mut().insert("content-security-policy", v);
        }
    }
    for (k, v) in extra {
        if let Ok(v) = HeaderValue::from_str(v) {
            r.headers_mut().insert(*k, v);
        }
    }
    headers_common(&mut r);
    r
}

fn csp_dashboard() -> String {
    crate::api::CSP.replace("script-src 'self' 'unsafe-inline'", "script-src 'self' 'unsafe-inline' https://unpkg.com")
        .replace("style-src 'self' 'unsafe-inline'", "style-src 'self' 'unsafe-inline' https://unpkg.com")
        .replace("img-src 'self' data:", "img-src 'self' data: https://tile.openstreetmap.org https://unpkg.com")
}

fn session_cookie(token: &str, max_age: i64) -> String {
    let mut c = format!("hub_session={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}");
    if secure() {
        c.push_str("; Secure");
    }
    c
}

fn create_session(conn: &rusqlite::Connection, user_id: i64) -> Result<String, String> {
    let token = crate::shares::token(32);
    conn.execute("INSERT INTO sessions(token_hash, user_id, expires_at) VALUES (?1,?2,?3)", rusqlite::params![token_hash(&token), user_id, now() + SESSION_DAYS * 86400])
        .map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM sessions WHERE expires_at < ?1", [now()]).map_err(|e| e.to_string())?;
    Ok(token)
}

/// Fixed windows per key (hub.RateLimiter): sign-ins 10 per IP in 15 min, 20 per username an hour.
fn allow(kind: &str, key: &str) -> bool {
    static HITS: OnceLock<Mutex<HashMap<String, (i64, u32)>>> = OnceLock::new();
    let (limit, window) = if kind == "ip" { (10, 900) } else { (20, 3600) };
    let mut hits = HITS.get_or_init(Default::default).lock().unwrap();
    if hits.len() > 50_000 {
        hits.clear();
    }
    let e = hits.entry(format!("{kind}|{key}")).or_insert((now(), 0));
    if now() - e.0 > window {
        *e = (now(), 0);
    }
    if e.1 >= limit {
        return false;
    }
    e.1 += 1;
    true
}

fn form(body: &[u8]) -> HashMap<String, String> {
    form_urlencoded::parse(&body[..body.len().min(10_000)]).map(|(k, v)| (k.into_owned(), v.into_owned())).collect()
}

fn user_row(conn: &rusqlite::Connection, sql: &str, arg: &dyn rusqlite::ToSql) -> Option<Map<String, Value>> {
    crate::admin::rows(conn, sql, &[arg]).ok()?.into_iter().next()
}

// ---- Authentik (OpenID Connect)

fn discovery() -> &'static Mutex<Option<Value>> {
    static D: OnceLock<Mutex<Option<Value>>> = OnceLock::new();
    D.get_or_init(Default::default)
}

pub fn forget_discovery() {
    *discovery().lock().unwrap() = None;
}

fn normalize_issuer(v: &str) -> String {
    let v = v.trim();
    let v = v.strip_suffix(WELL_KNOWN).unwrap_or(v);
    if v.is_empty() { String::new() } else { format!("{}/", v.trim_end_matches('/')) }
}

fn enabled(conn: &rusqlite::Connection) -> bool {
    !setting(conn, "oidc_issuer").is_empty() && !setting(conn, "oidc_client_id").is_empty()
}

async fn http_json(url: &str, form: Option<String>, bearer: Option<&str>) -> Result<Value, String> {
    let c = crate::live::client();
    let mut r = match form {
        Some(f) => c.post(url).header("Content-Type", "application/x-www-form-urlencoded").body(f),
        None => c.get(url),
    };
    r = r.header("User-Agent", format!("emhub/{} (+{})", env!("CARGO_PKG_VERSION"), public())).header("Accept", "application/json").timeout(std::time::Duration::from_secs(10));
    if let Some(b) = bearer {
        r = r.header("Authorization", format!("Bearer {b}"));
    }
    let res = r.send().await.map_err(|e| format!("Couldn't reach {url}: {e}"))?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    if !status.is_success() {
        let detail: String = text.chars().take(300).collect::<String>().trim().to_string();
        return Err(format!("{url} answered HTTP {}{}", status.as_u16(), if detail.is_empty() { String::new() } else { format!(": {detail}") }));
    }
    serde_json::from_str(&text).map_err(|_| format!("{url} didn't return JSON"))
}

async fn oidc_config(issuer: &str) -> Result<Value, String> {
    if let Some(c) = discovery().lock().unwrap().clone() {
        return Ok(c);
    }
    let config = http_json(&format!("{}{WELL_KNOWN}", normalize_issuer(issuer).trim_end_matches('/')), None, None).await?;
    let missing: Vec<&str> = ["authorization_endpoint", "token_endpoint", "userinfo_endpoint"].into_iter().filter(|k| !crate::model::truthy(config.get(*k))).collect();
    if !missing.is_empty() {
        return Err(format!("The OpenID configuration has no {}", missing.join(", ")));
    }
    *discovery().lock().unwrap() = Some(config.clone());
    Ok(config)
}

fn redirect_uri() -> String {
    format!("{}/auth/oidc/callback", public())
}

/// A user's (role, perms) from their Authentik groups (hub.group_access).
fn group_access(rules: &[(String, String, String)], groups: &[String]) -> (String, String) {
    let hits: Vec<&(String, String, String)> = rules.iter().filter(|r| groups.contains(&r.0)).collect();
    if hits.iter().any(|r| r.1 == "admin") {
        return ("admin".into(), "{}".into());
    }
    if !hits.is_empty() && hits.iter().all(|r| r.1 == "read-only") {
        return ("read-only".into(), "{}".into());
    }
    let mut perms: std::collections::BTreeMap<String, String> = Default::default();
    for (_, role, stored) in hits {
        let levels: Map<String, Value> = if role == "read-only" {
            crate::admin::TABS.iter().filter(|t| **t != "mail").map(|t| (t.to_string(), json!("r"))).collect()
        } else {
            serde_json::from_str::<Value>(stored).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default()
        };
        for (tab, level) in levels {
            let both = format!("{}{}", perms.get(&tab).cloned().unwrap_or_default(), level.as_str().unwrap_or(""));
            perms.insert(tab, "rw".chars().filter(|c| both.contains(*c)).collect());
        }
    }
    ("custom".into(), crate::writes::py_dumps(&json!(perms)))
}

/// Authentik's groups decide the role at each sign-in (hub.sync_roles); false: it sent no groups.
fn sync_roles(conn: &rusqlite::Connection, user_id: i64, info: &Value) -> bool {
    let text = setting(conn, "oidc_role_map");
    if text.trim().is_empty() {
        return true;
    }
    let Some(groups) = info.get("groups").and_then(Value::as_array) else { return false };
    let groups: Vec<String> = groups.iter().map(crate::build::py_str).collect();
    let rules = crate::admin_writes::role_rules(&text).unwrap_or_default();
    let (role, perms) = group_access(&rules, &groups);
    let changed = conn.execute("UPDATE users SET role=?1, perms=?2 WHERE id=?3 AND (role<>?1 OR perms<>?2) AND (?1='admin' OR role<>'admin' OR EXISTS
        (SELECT 1 FROM users o WHERE o.id<>users.id AND o.role='admin' AND o.password_hash<>'!'))", rusqlite::params![role, perms, user_id]).unwrap_or(0);
    if changed > 0 {
        crate::map::kick(user_id);
    }
    true
}

async fn oidc_start(headers: &axum::http::HeaderMap, mode: &str) -> Result<Response, String> {
    let (issuer, client_id, user) = {
        let conn = crate::admin::open()?;
        if !enabled(&conn) {
            return Ok(redirect("/login?error=oidc_off", &[]));
        }
        (setting(&conn, "oidc_issuer"), setting(&conn, "oidc_client_id"), crate::admin::current_user(headers)?)
    };
    if mode == "link" && user.is_none() {
        return Ok(redirect("/login", &[]));
    }
    let (state, verifier) = (crate::shares::token(24), crate::shares::token(48));
    {
        let conn = crate::admin::open()?;
        conn.execute("DELETE FROM oidc_states WHERE created_at<?1", [now() - 600]).map_err(|e| e.to_string())?;
        conn.execute("INSERT INTO oidc_states(state, verifier, mode, user_id, created_at) VALUES (?1,?2,?3,?4,?5)",
                     rusqlite::params![state, verifier, if mode == "link" { "link" } else { "login" }, user.as_ref().and_then(|u| u.get("id")).and_then(Value::as_i64), now()])
            .map_err(|e| e.to_string())?;
    }
    let challenge = b64url(&<sha2::Sha256 as sha2::Digest>::digest(verifier.as_bytes()));
    let params: String = form_urlencoded::Serializer::new(String::new()).extend_pairs([("response_type", "code"), ("client_id", client_id.as_str()),
        ("redirect_uri", redirect_uri().as_str()), ("scope", "openid email profile"), ("state", state.as_str()), ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256")]).finish();
    match oidc_config(&issuer).await {
        Ok(c) => Ok(redirect(&format!("{}?{params}", c["authorization_endpoint"].as_str().unwrap_or("")), &[])),
        Err(e) => oidc_failed(headers, mode, &e),
    }
}

fn oidc_failed(headers: &axum::http::HeaderMap, mode: &str, error: &str) -> Result<Response, String> {
    forget_discovery();
    eprintln!("[emhub-rs] OIDC {mode} failed: {error}");
    if mode == "link" && crate::admin::current_user(headers)?.is_some() {
        let short: String = error.chars().take(300).collect();
        let quoted: String = form_urlencoded::byte_serialize(short.as_bytes()).collect::<String>().replace('+', "%20");
        return Ok(redirect(&format!("/dashboard#settings/oidc-error:{quoted}"), &[]));
    }
    Ok(redirect("/login?error=oidc_failed", &[]))
}

async fn oidc_callback(headers: &axum::http::HeaderMap, q: &HashMap<String, String>) -> Result<Response, String> {
    let row = {
        let conn = crate::admin::open()?;
        crate::admin::rows(&conn, "DELETE FROM oidc_states WHERE state=?1 AND created_at>=?2 RETURNING *", &[&q.get("state").cloned().unwrap_or_default(), &(now() - 600)])?
            .into_iter().next()
    };
    let Some(row) = row else { return Ok(redirect("/login?error=oidc_state", &[])) };
    let mode = crate::model::text_of(&row["mode"]);
    if q.contains_key("error") || !q.contains_key("code") {
        let reason = q.get("error_description").or_else(|| q.get("error")).cloned().unwrap_or_else(|| "no code returned".into());
        return oidc_failed(headers, &mode, &format!("Authentik said: {reason}"));
    }
    let (issuer, client_id, secret) = {
        let conn = crate::admin::open()?;
        (setting(&conn, "oidc_issuer"), setting(&conn, "oidc_client_id"), setting(&conn, "oidc_client_secret"))
    };
    let info = async {
        let config = oidc_config(&issuer).await?;
        let body = form_urlencoded::Serializer::new(String::new()).extend_pairs([("grant_type", "authorization_code"), ("code", q["code"].as_str()),
            ("redirect_uri", redirect_uri().as_str()), ("client_id", client_id.as_str()), ("client_secret", secret.as_str()),
            ("code_verifier", crate::model::text_of(&row["verifier"]).as_str())]).finish();
        let tokens = http_json(config["token_endpoint"].as_str().unwrap_or(""), Some(body), None).await?;
        let access = tokens.get("access_token").and_then(Value::as_str).filter(|a| !a.is_empty()).ok_or("The token response had no access token")?.to_string();
        let info = http_json(config["userinfo_endpoint"].as_str().unwrap_or(""), None, Some(&access)).await?;
        if !crate::model::truthy(info.get("sub")) {
            return Err("The userinfo response had no user id (sub); add the openid scope to the provider".to_string());
        }
        Ok(info)
    }.await;
    let info = match info {
        Ok(i) => i,
        Err(e) => return oidc_failed(headers, &mode, &e),
    };
    let sub = crate::build::py_str(&info["sub"]);
    let pick = |k: &str| info.get(k).filter(|v| crate::model::truthy(Some(v))).map(crate::build::py_str);
    let label = pick("preferred_username").or_else(|| pick("email")).unwrap_or_else(|| sub.clone());
    let conn = crate::admin::open()?;
    let e = |x: rusqlite::Error| x.to_string();
    if mode == "link" {
        let Some(current) = crate::admin::current_user(headers)?.filter(|u| u.get("id") == row.get("user_id")) else { return Ok(redirect("/login", &[])) };
        let id = current["id"].as_i64().unwrap_or(0);
        if conn.query_row("SELECT 1 FROM users WHERE oidc_sub=?1 AND id<>?2", rusqlite::params![sub, id], |_| Ok(())).is_ok() {
            return Ok(redirect("/dashboard#settings/link-taken", &[]));
        }
        conn.execute("UPDATE users SET oidc_sub=?1, oidc_name=?2 WHERE id=?3", rusqlite::params![sub, label, id]).map_err(e)?;
        sync_roles(&conn, id, &info);
        return Ok(redirect("/dashboard#settings/linked", &[]));
    }
    let Some(user) = user_row(&conn, "SELECT * FROM users WHERE oidc_sub=?1", &sub) else { return Ok(redirect("/login?error=not_linked", &[])) };
    let id = user["id"].as_i64().unwrap_or(0);
    conn.execute("UPDATE users SET oidc_name=?1 WHERE id=?2", rusqlite::params![label, id]).map_err(e)?;
    if !sync_roles(&conn, id, &info) {
        drop(conn);
        return oidc_failed(headers, "login", "Authentik sent no groups: add the profile scope to the provider");
    }
    let token = create_session(&conn, id)?;
    Ok(redirect("/dashboard", &[session_cookie(&token, SESSION_DAYS * 86400)]))
}

/// POST settings/test-oidc (admins): the OpenID configuration fetched afresh.
pub async fn test_oidc() -> (u16, Value) {
    let issuer = match crate::admin::open() {
        Ok(c) if enabled(&c) => setting(&c, "oidc_issuer"),
        Ok(_) => return (400, json!({"error": "Save an issuer and client ID first"})),
        Err(e) => return (500, json!({"error": e})),
    };
    forget_discovery();
    match oidc_config(&issuer).await {
        Ok(c) => (200, json!({"ok": true, "issuer": c.get("issuer").cloned().unwrap_or(json!(""))})),
        Err(e) => {
            forget_discovery();
            (502, json!({"error": e}))
        }
    }
}

// ---- password and invites

fn password_login(ip: &str, body: &[u8]) -> Result<Response, String> {
    let f = form(body);
    let username: String = f.get("username").map(|u| u.trim().chars().take(60).collect()).unwrap_or_default();
    if !allow("ip", ip) || !allow("user", &username.to_lowercase()) {
        return Ok(redirect("/login?error=rate", &[]));
    }
    let conn = crate::admin::open()?;
    let user = user_row(&conn, "SELECT * FROM users WHERE username=?1", &username);
    // a missing user costs the same scrypt as a wrong password
    static DUMMY: OnceLock<String> = OnceLock::new();
    let stored = user.as_ref().map(|u| crate::model::text_of(&u["password_hash"])).unwrap_or_else(|| DUMMY.get_or_init(|| crate::admin_writes::hash_password(&crate::shares::token(16))).clone());
    let ok = crate::admin_writes::check_password_pub(f.get("password").map(String::as_str).unwrap_or(""), &stored);
    let Some(user) = user.filter(|_| ok) else { return Ok(redirect("/login?error=invalid", &[])) };
    let t = |k: &str| crate::model::truthy(user.get(k));
    if t("oidc_only") || (t("oidc_sub") && !setting(&conn, "oidc_role_map").trim().is_empty() && user.get("role").and_then(Value::as_str) != Some("admin")) {
        return Ok(redirect("/login?error=oidc_only", &[]));
    }
    let token = create_session(&conn, user["id"].as_i64().unwrap_or(0))?;
    Ok(redirect("/dashboard", &[session_cookie(&token, SESSION_DAYS * 86400)]))
}

fn invite_row(conn: &rusqlite::Connection, token: &str) -> Option<Map<String, Value>> {
    if token.is_empty() {
        return None;
    }
    crate::admin::rows(conn, "SELECT users.id, users.username FROM invites JOIN users ON users.id=invites.user_id WHERE token_hash=?1 AND expires_at>?2",
                       &[&token_hash(token), &now()]).ok()?.into_iter().next()
}

fn accept_invite(ip: &str, body: &[u8]) -> Result<Response, String> {
    let f = form(body);
    let token = f.get("token").cloned().unwrap_or_default();
    let back = format!("/invite?token={}", form_urlencoded::byte_serialize(token.as_bytes()).collect::<String>().replace('+', "%20"));
    if !allow("ip", ip) {
        return Ok(redirect(&format!("{back}&error=rate"), &[]));
    }
    let password = f.get("password").cloned().unwrap_or_default();
    if password.chars().count() < 10 {
        return Ok(redirect(&format!("{back}&error=short"), &[]));
    }
    if Some(&password) != f.get("confirm") {
        return Ok(redirect(&format!("{back}&error=mismatch"), &[]));
    }
    let conn = crate::admin::open()?;
    let Some(row) = invite_row(&conn, &token) else { return Ok(redirect(&format!("{back}&error=expired"), &[])) };
    let id = row["id"].as_i64().unwrap_or(0);
    conn.execute("UPDATE users SET password_hash=?1 WHERE id=?2", rusqlite::params![crate::admin_writes::hash_password(&password), id]).map_err(|e| e.to_string())?;
    conn.execute("DELETE FROM invites WHERE user_id=?1", [id]).map_err(|e| e.to_string())?;
    let session = create_session(&conn, id)?;
    Ok(redirect("/dashboard#settings", &[session_cookie(&session, SESSION_DAYS * 86400)]))
}

/// The pages and sign-in routes (Handler.pages' rest); None: not one of them.
pub async fn entry(path: &str, method: &axum::http::Method, headers: &axum::http::HeaderMap, query: &HashMap<String, String>, ip: &str, body: &[u8]) -> Option<Response> {
    use axum::http::Method;
    let get = method == Method::GET || method == Method::HEAD;
    let post = method == Method::POST;
    let noindex = [("x-robots-tag", "noindex")];
    let signed_in = || crate::admin::current_user(headers).ok().flatten().is_some();
    let r: Result<Response, String> = match path {
        "/mark.png" | "/favicon.ico" if get => Ok(page("mark.png", "image/png", &[], None)),
        "/brand.css" if get => Ok(page("brand.css", "text/css", &[], None)),
        "/favicon.svg" if get => Ok(page("favicon.svg", "image/svg+xml", &[], None)),
        "/login" if get => Ok(if signed_in() { redirect("/dashboard", &[]) } else { page("login.html", "text/html", &noindex, None) }),
        "/dashboard" if get => Ok(if signed_in() { page("dashboard.html", "text/html", &[], Some(&csp_dashboard())) } else { redirect("/login", &[]) }),
        "/invite" if get => Ok(page("invite.html", "text/html", &noindex, None)),
        "/auth/config" if get => crate::admin::open().map(|c| json_answer(200, &json!({"oidc": enabled(&c), "oidcLabel": setting(&c, "oidc_label")}))),
        "/auth/login" if post => password_login(ip, body),
        "/auth/logout" if post => {
            if let Some(token) = crate::admin::session_token(headers) {
                if let Ok(c) = crate::admin::open() {
                    let _ = c.execute("DELETE FROM sessions WHERE token_hash=?1", [token_hash(&token)]);
                }
            }
            Ok(redirect("/login", &[session_cookie("", 0)]))
        }
        "/auth/invite/check" if get => crate::admin::open().map(|c| {
            let row = invite_row(&c, query.get("token").map(String::as_str).unwrap_or(""));
            json_answer(200, &json!({"ok": row.is_some(), "username": row.map_or(json!(""), |r| r["username"].clone())}))
        }),
        "/auth/invite" if post => accept_invite(ip, body),
        "/auth/oidc/start" if get => oidc_start(headers, query.get("mode").map(String::as_str).unwrap_or("login")).await,
        "/auth/oidc/callback" if get => oidc_callback(headers, query).await,
        "/.well-known/assetlinks.json" if get => Ok(json_answer(200, &json!([{"relation": ["delegate_permission/common.handle_all_urls"],
            "target": {"namespace": "android_app", "package_name": "com.ksjd.testem", "sha256_cert_fingerprints": APP_CERTS}}]))),
        "/f" if get => {
            let trip = query.get("t").cloned().unwrap_or_default();
            let web = crate::admin::open().map(|c| setting(&c, "web_url")).unwrap_or_default().trim_end_matches('/').to_string();
            Ok(if !web.is_empty() && (1..=3000).contains(&trip.len()) && trip.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                redirect(&format!("{web}/?follow={trip}"), &[])
            } else {
                let mut r = Response::new(Body::from("<!doctype html><meta charset=utf-8><title>Plan&amp;Ride</title><p>This shared bus can't be opened here. Open it in Plan&amp;Ride.</p>"));
                *r.status_mut() = StatusCode::NOT_FOUND;
                r.headers_mut().insert("content-type", HeaderValue::from_static("text/html; charset=utf-8"));
                r.headers_mut().insert("content-security-policy", HeaderValue::from_static(crate::api::CSP));
                r.headers_mut().insert("x-frame-options", HeaderValue::from_static("DENY"));
                r.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
                headers_common(&mut r);
                r
            })
        }
        _ => return None,
    };
    Some(r.unwrap_or_else(|e| {
        eprintln!("[emhub-rs] {path}: {e}");
        json_answer(500, &json!({"error": "Server error"}))
    }))
}
