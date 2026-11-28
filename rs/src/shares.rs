//! Sharing a bus by a one-time code, and live arrival links (hub.py: Shares, share_api, share_socket, position_of,
//! fresh_position, Etas, eta_api, eta_page). In memory, as in Python: a restart ends them.

use crate::community::now;
use axum::extract::ws::{Message, WebSocket};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use tokio::sync::mpsc::UnboundedSender;

const CODE_S: i64 = 10 * 60;
const POSITION_S: i64 = 5 * 60;
const KEEP_S: i64 = 6 * 3600;
const ETA_MAX: usize = 20_000;

/// secrets.token_urlsafe(n)
pub fn token(n: usize) -> String {
    let mut bytes = vec![0u8; n];
    getrandom::getrandom(&mut bytes).expect("random");
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn below(n: u32) -> u32 {
    loop {
        let mut b = [0u8; 4];
        getrandom::getrandom(&mut b).expect("random");
        let v = u32::from_le_bytes(b);
        if v < u32::MAX - u32::MAX % n {
            return v % n;
        }
    }
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Clone)]
pub struct Share {
    id: String,
    code: String,
    owner: String,
    trip: String,
    label: String,
    created: i64,
    expires: i64,
    status: String,
    name: String,
    claim: Option<String>,
    claim_token: Option<String>,
    pos: Option<Value>,
    claim_pos: Option<Value>,
}

#[derive(Default)]
struct Store {
    items: HashMap<String, Share>,
    /// share id -> (owner, claim) open sockets
    sockets: HashMap<String, (Vec<(u64, UnboundedSender<String>)>, Vec<(u64, UnboundedSender<String>)>)>,
    next_socket: u64,
}

fn store() -> &'static Mutex<Store> {
    static S: OnceLock<Mutex<Store>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Store::default()))
}

fn sweep(s: &mut Store, t: i64) {
    s.items.retain(|_, v| !(t - v.created > KEEP_S || (v.status == "waiting" && t > v.expires)));
}

fn push(s: &mut Store, id: &str, owner_side: bool, message: &Value) {
    if let Some((owner, claim)) = s.sockets.get_mut(id) {
        let side = if owner_side { owner } else { claim };
        let text = message.to_string();
        side.retain(|(_, tx)| tx.send(text.clone()).is_ok());
    }
}

/// Status news to both sides (Shares.changed).
fn changed(s: &mut Store, share: &Share) {
    push(s, &share.id, true, &json!({"type": "status", "status": share.status, "name": share.name}));
    let mut body = json!({"type": "status", "status": share.status, "label": share.label});
    if share.status == "accepted" {
        body["trip"] = json!(share.trip);
    }
    push(s, &share.id, false, &body);
}

fn fresh(pos: &Option<Value>) -> Value {
    match pos {
        Some(p) if now() - p["at"].as_i64().unwrap_or(0) <= POSITION_S => p.clone(),
        _ => Value::Null,
    }
}

/// A position from one side: checked numbers only (hub.position_of). Err: Python's TypeError/ValueError.
fn position_of(data: &Value) -> Result<Value, String> {
    let f = |k: &str| -> Result<f64, String> {
        match data.get(k) {
            Some(Value::Number(n)) => n.as_f64().ok_or_else(|| "number".into()),
            Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
            Some(Value::String(s)) => s.trim().parse().map_err(|_| format!("could not convert string to float: '{s}'")),
            _ => Err("float() argument must be a string or a real number".into()),
        }
    };
    let (lat, lon) = (f("lat")?, f("lon")?);
    if !((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)) {
        return Err("Bad position".into());
    }
    let accuracy = match data.get("accuracy") {
        None | Some(Value::Null) => 0,
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) if s.is_empty() => 0,
        Some(Value::String(s)) => s.trim().parse().map_err(|_| format!("invalid literal for int() with base 10: '{s}'"))?,
        _ => return Err("int()".into()),
    };
    Ok(json!({"lat": crate::live::round_to(lat, 6), "lon": crate::live::round_to(lon, 6), "accuracy": accuracy.clamp(0, 10_000), "at": now()}))
}

fn owned<'a>(s: &'a mut Store, id: &str, token: &str) -> Option<&'a mut Share> {
    s.items.get_mut(id).filter(|v| same(&v.owner, token))
}

fn claimed_id(s: &Store, claim_id: &str, token: &str) -> Option<String> {
    s.items.values().find(|v| v.claim.as_deref() == Some(claim_id)).filter(|v| same(v.claim_token.as_deref().unwrap_or(""), token)).map(|v| v.id.clone())
}

fn str_of(v: Option<&Value>) -> String {
    match v {
        Some(v) if crate::model::truthy(Some(v)) => crate::model::text_of(v),
        _ => String::new(),
    }
}

/// The share routes (hub.share_api); (status, body). allow(kind): the limits per IP ("share", "claim").
pub fn share_api(get: bool, route: &str, q: &HashMap<String, String>, raw: &[u8], allow: &mut dyn FnMut(&str) -> bool) -> Result<(u16, Value), String> {
    let parts: Vec<&str> = route.trim_matches('/').split('/').collect();
    let not_found = || Ok((404, json!({"error": "Not found"})));
    if !get && route == "shares" {
        if !allow("share") {
            return Ok((429, json!({"error": "Too many shares, try again later"})));
        }
        let data = crate::writes::body(raw, 8_000)?;
        let trip = str_of(data.get("trip"));
        if trip.is_empty() || trip.len() > 3000 || !trip.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            return Ok((400, json!({"error": "trip is required"})));
        }
        let label = crate::bugs::one_line_pub(data.get("label"), 120);
        let t = now();
        let mut s = store().lock().unwrap();
        sweep(&mut s, t);
        let active: Vec<String> = s.items.values().filter(|v| v.status == "waiting").map(|v| v.code.clone()).collect();
        let code = (0..100).map(|_| format!("{:06}", below(1_000_000))).find(|c| !active.contains(c)).ok_or("no free code")?;
        let share = Share { id: token(12), code, owner: token(24), trip, label, created: t, expires: t + CODE_S, status: "waiting".into(), name: String::new(),
                            claim: None, claim_token: None, pos: None, claim_pos: None };
        let answer = json!({"id": share.id, "code": share.code, "token": share.owner, "expiresAt": share.expires});
        s.items.insert(share.id.clone(), share);
        return Ok((201, answer));
    }
    if !get && route == "shares/claim" {
        if !allow("claim") {
            return Ok((429, json!({"error": "Too many tries, wait a few minutes"})));
        }
        let data = crate::writes::body(raw, 2_000)?;
        let code = str_of(data.get("code")).trim().to_string();
        let name = crate::bugs::one_line_pub(data.get("name"), 80);
        if code.len() != 6 || !code.bytes().all(|b| b.is_ascii_digit()) || name.is_empty() {
            return Ok((400, json!({"error": "A 6-digit code and your name are needed"})));
        }
        let t = now();
        let mut s = store().lock().unwrap();
        sweep(&mut s, t);
        let Some(id) = s.items.values().find(|v| v.code == code && v.status == "waiting" && t <= v.expires).map(|v| v.id.clone()) else {
            return Ok((404, json!({"error": "No such code, or it was already used or expired"})));
        };
        let share = s.items.get_mut(&id).unwrap();
        share.status = "asked".into();
        share.name = name;
        share.claim = Some(token(12));
        share.claim_token = Some(token(24));
        let share = share.clone();
        changed(&mut s, &share);
        return Ok((200, json!({"claimId": share.claim, "token": share.claim_token, "label": share.label})));
    }
    let mut s = store().lock().unwrap();
    if get && parts.len() == 3 && parts[1] == "claim" {
        let Some(id) = claimed_id(&s, parts[2], q.get("token").map(String::as_str).unwrap_or("")) else { return not_found() };
        let share = &s.items[&id];
        let mut body = json!({"status": share.status, "label": share.label});
        if share.status == "accepted" {
            body["trip"] = json!(share.trip);
            body["position"] = fresh(&share.pos);
        }
        return Ok((200, body));
    }
    if !get && parts.len() == 4 && parts[1] == "claim" && parts[3] == "position" {
        let data = Value::Object(crate::writes::body(raw, 2_000)?);
        let token = str_of(data.get("token"));
        let id = claimed_id(&s, parts[2], &token).filter(|id| s.items[id].status == "accepted");
        let Some(id) = id else { return Ok((404, json!({"error": "Not shared"}))) };
        let pos = position_of(&data)?;
        s.items.get_mut(&id).unwrap().claim_pos = Some(pos.clone());
        push(&mut s, &id, true, &json!({"type": "position", "position": pos}));
        let other = fresh(&s.items[&id].pos);
        return Ok((200, json!({"ok": true, "position": other})));
    }
    if parts.len() >= 2 {
        let data = if get { Value::Object(Default::default()) } else { Value::Object(crate::writes::body(raw, 2_000)?) };
        let token = if get { q.get("token").cloned().unwrap_or_default() } else { str_of(data.get("token")) };
        let Some(share) = owned(&mut s, parts[1], &token) else { return not_found() };
        if get && parts.len() == 2 {
            let status = if share.status == "waiting" && now() > share.expires { "expired".to_string() } else { share.status.clone() };
            let position = if status == "accepted" { fresh(&share.claim_pos) } else { Value::Null };
            return Ok((200, json!({"status": status, "name": share.name, "code": share.code, "expiresAt": share.expires, "position": position})));
        }
        if !get && parts.len() == 3 && parts[2] == "position" {
            if share.status != "accepted" {
                return Ok((409, json!({"error": "Not accepted"})));
            }
            let pos = position_of(&data)?;
            share.pos = Some(pos.clone());
            let (id, other) = (share.id.clone(), fresh(&share.claim_pos));
            push(&mut s, &id, false, &json!({"type": "position", "position": pos}));
            return Ok((200, json!({"ok": true, "position": other})));
        }
        if !get && parts.len() == 3 && ["accept", "decline", "cancel"].contains(&parts[2]) {
            if parts[2] != "cancel" && share.status != "asked" {
                return Ok((409, json!({"error": "Nobody has entered the code yet"})));
            }
            share.status = match parts[2] { "accept" => "accepted", "decline" => "declined", _ => "cancelled" }.into();
            let share = share.clone();
            changed(&mut s, &share);
            return Ok((200, json!({"status": share.status})));
        }
    }
    not_found()
}

/// Which share and side a live socket is for (hub.share_socket's check), or None.
pub fn socket_share(q: &HashMap<String, String>) -> Option<(String, bool)> {
    let s = store().lock().unwrap();
    let (id, token) = (q.get("id").map(String::as_str).unwrap_or(""), q.get("token").map(String::as_str).unwrap_or(""));
    match q.get("side").map(String::as_str) {
        Some("owner") => s.items.get(id).filter(|v| same(&v.owner, token)).map(|v| (v.id.clone(), true)),
        Some("claim") => claimed_id(&s, id, token).map(|id| (id, false)),
        _ => None,
    }
}

/// A share over a WebSocket: what happened so far, the other side's last position, then pushes both ways.
pub async fn run_socket(mut ws: WebSocket, id: String, owner_side: bool) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let me;
    let first: Vec<String> = {
        let mut s = store().lock().unwrap();
        s.next_socket += 1;
        me = s.next_socket;
        let entry = s.sockets.entry(id.clone()).or_default();
        if owner_side { entry.0.push((me, tx)) } else { entry.1.push((me, tx)) };
        let Some(share) = s.items.get(&id) else { return };
        let mut status = json!({"type": "status", "status": share.status, "name": share.name, "label": share.label});
        if !owner_side && share.status == "accepted" {
            status["trip"] = json!(share.trip);
        }
        let mut out = vec![status.to_string()];
        let other = fresh(if owner_side { &share.claim_pos } else { &share.pos });
        if !other.is_null() && share.status == "accepted" {
            out.push(json!({"type": "position", "position": other}).to_string());
        }
        out
    };
    for m in first {
        if ws.send(Message::Text(m.into())).await.is_err() {
            break;
        }
    }
    let mut waiting_pong = false;
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(text) => if ws.send(Message::Text(text.into())).await.is_err() { break },
                None => break,
            },
            got = tokio::time::timeout(std::time::Duration::from_secs(30), ws.recv()) => match got {
                Err(_) => {
                    if waiting_pong { break }
                    waiting_pong = true;
                    if ws.send(Message::Ping(Vec::new().into())).await.is_err() { break }
                }
                Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => break,
                Ok(Some(Ok(Message::Text(text)))) => {
                    waiting_pong = false;
                    if text.len() > 64_000 { break }
                    let Ok(message) = serde_json::from_str::<Value>(&text) else { continue };
                    if message.get("type").and_then(Value::as_str) != Some("position") { continue }
                    let mut s = store().lock().unwrap();
                    let accepted = s.items.get(&id).is_some_and(|v| v.status == "accepted");
                    if !accepted { continue }
                    let Ok(pos) = position_of(&message) else { continue };
                    let share = s.items.get_mut(&id).unwrap();
                    if owner_side { share.pos = Some(pos.clone()) } else { share.claim_pos = Some(pos.clone()) }
                    push(&mut s, &id, !owner_side, &json!({"type": "position", "position": pos}));
                }
                Ok(Some(Ok(_))) => waiting_pong = false,
            },
        }
    }
    let mut s = store().lock().unwrap();
    if let Some((owner, claim)) = s.sockets.get_mut(&id) {
        let side = if owner_side { owner } else { claim };
        side.retain(|(n, _)| *n != me);
    }
}

// ---- live arrival links

#[derive(Clone)]
struct Eta {
    token: String,
    label: String,
    stop: String,
    created: i64,
    updated: i64,
    arrival_ms: i64,
    delay_seconds: i64,
    line: String,
    ended: bool,
}

fn etas() -> &'static Mutex<HashMap<String, Eta>> {
    static E: OnceLock<Mutex<HashMap<String, Eta>>> = OnceLock::new();
    E.get_or_init(|| Mutex::new(HashMap::new()))
}

fn int_field(v: Option<&Value>) -> Result<i64, ()> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(0),
        Some(Value::Bool(true)) => Ok(1),
        Some(Value::Number(n)) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Some(Value::String(s)) if s.is_empty() => Ok(0),
        Some(Value::String(s)) => s.trim().parse().map_err(|_| ()),
        _ => Err(()),
    }
}

/// POST eta, eta/<id>, eta/<id>/end (hub.eta_api).
pub fn eta_api(route: &str, raw: &[u8], allow: &mut dyn FnMut(&str) -> bool) -> Result<(u16, Value), String> {
    let parts: Vec<&str> = route.split('/').collect();
    if route == "eta" {
        let data = crate::writes::body(raw, 2_000)?;
        if !allow("eta") {
            return Ok((429, json!({"error": "Too many shared arrivals"})));
        }
        let t = now();
        let mut e = etas().lock().unwrap();
        e.retain(|_, v| t - v.created <= KEEP_S);
        if e.len() >= ETA_MAX {
            return Ok((503, json!({"error": "Sharing is busy, try again later"})));
        }
        let id = token(9);
        let item = Eta { token: token(24), label: crate::bugs::one_line_pub(data.get("label"), 60), stop: crate::bugs::one_line_pub(data.get("stop"), 80),
                         created: t, updated: 0, arrival_ms: 0, delay_seconds: 0, line: String::new(), ended: false };
        let public = std::env::var("HUB_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:8080".into()).trim_end_matches('/').to_string();
        let answer = json!({"id": id, "token": item.token, "url": format!("{public}/eta/{id}")});
        e.insert(id, item);
        return Ok((201, answer));
    }
    if parts.len() == 2 || parts.len() == 3 {
        let data = crate::writes::body(raw, 2_000)?;
        let mut e = etas().lock().unwrap();
        let token = str_of(data.get("token"));
        let Some(item) = e.get_mut(parts[1]).filter(|v| same(&v.token, &token)) else { return Ok((404, json!({"error": "No such arrival"}))) };
        if parts.len() == 3 && parts[2] == "end" {
            item.ended = true;
        } else {
            match (int_field(data.get("arrivalMs")), int_field(data.get("delaySeconds"))) {
                (Ok(a), Ok(d)) => {
                    item.arrival_ms = a;
                    item.delay_seconds = d;
                    item.line = crate::bugs::one_line_pub(data.get("line"), 12);
                    item.updated = now();
                }
                _ => return Ok((400, json!({"error": "arrivalMs and delaySeconds are numbers"}))),
            }
        }
        return Ok((200, json!({"ok": true})));
    }
    Ok((404, json!({"error": "Not found"})))
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

/// GET /eta/<id>: the shared arrival as a small page that refreshes itself (hub.eta_page).
pub fn eta_page(id: &str) -> String {
    let head = concat!(
        "<!doctype html><html lang=\"sk\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">",
        "<meta name=\"robots\" content=\"noindex\"><title>Plan&amp;Ride · arrival</title>",
        "<style>:root{color-scheme:light dark;--bg:#F4F6FA;--card:#fff;--text:#0E1726;--muted:#5B6678;--accent:#1D4FB8}",
        "@media (prefers-color-scheme:dark){:root{--bg:#0B0F14;--card:#141B24;--text:#E8EDF5;--muted:#93A0B4;--accent:#8AB4FF}}",
        "body{margin:0;min-height:100vh;display:grid;place-items:center;background:var(--bg);color:var(--text);",
        "font:16px/1.4 system-ui,-apple-system,\"Segoe UI\",sans-serif}main{background:var(--card);border-radius:24px;",
        "padding:28px 26px;margin:16px;max-width:380px;width:calc(100% - 32px);box-shadow:0 10px 40px rgba(0,0,0,.12)}",
        ".k{color:var(--muted);font-size:14px;margin:0}.t{font-size:56px;font-weight:800;letter-spacing:-.02em;margin:6px 0;",
        "color:var(--accent)}.s{margin:4px 0 0}.f{color:var(--muted);font-size:12px;margin-top:18px}</style>"
    );
    let item = etas().lock().unwrap().get(id).cloned().filter(|v| now() - v.created <= KEEP_S);
    let Some(item) = item else {
        return format!("{head}<main><p class=t style='font-size:28px'>Not shared any more</p><p class=s>This arrival link has ended.</p></main>");
    };
    if item.ended {
        return format!("{head}<main><p class=k>{}</p><p class=t style='font-size:30px'>Arrived</p></main>", esc(&item.label));
    }
    if item.arrival_ms == 0 {
        return format!("{head}<meta http-equiv=refresh content=20><main><p class=k>{} is on the way to {}</p><p class=t style='font-size:28px'>Waiting for the bus…</p></main>",
                       esc(&item.label), esc(&item.stop));
    }
    use chrono::TimeZone;
    let at = chrono_tz::Europe::Bratislava.timestamp_millis_opt(item.arrival_ms).single().map(|t| t.format("%H:%M").to_string()).unwrap_or_default();
    let now_f = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let minutes = (((item.arrival_ms as f64 / 1000.0) - now_f) / 60.0).round_ties_even().max(0.0) as i64;
    let late = item.delay_seconds.div_euclid(60);
    let status = if late >= 2 { format!("{late} min late") } else if late > -2 { "on time".into() } else { format!("{} min early", -late) };
    format!("{head}<meta http-equiv=refresh content=20><main><p class=k>{} arrives at {}</p><p class=t>{at}</p><p class=s>in {minutes} min · line {} · {status}</p>\
             <p class=f>Updated {} min ago · Plan&amp;Ride</p></main>",
            esc(&item.label), esc(&item.stop), esc(&item.line), ((now() - item.updated).div_euclid(60)).max(0))
}
