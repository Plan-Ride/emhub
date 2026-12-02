//! The dashboard's saves (hub.py: route()'s signed POST, admin_api's guards and the handlers moved so far): signed
//! in, JSON only, from our own origin, allowed for the user's role; the activity log gets a line for each save that
//! worked (and for each refused one), as Python's record() and audit() do.

use crate::admin::{allowed, current_user, open, plain};
use crate::community::now;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// hub.audit: one line in the activity log; the oldest go after 20 000.
pub fn audit(conn: &Connection, username: &str, action: &str) -> rusqlite::Result<()> {
    let action: String = action.chars().take(200).collect();
    conn.execute("INSERT INTO audit_log(created_at, username, action) VALUES (?1,?2,?3)", rusqlite::params![now(), username, action])?;
    conn.execute("DELETE FROM audit_log WHERE id <= (SELECT MAX(id) FROM audit_log) - 20000", [])?;
    Ok(())
}

/// PUBLIC_URL and HUB_EXTRA_ORIGINS (hub.ORIGINS).
pub fn origins_pub() -> Vec<String> {
    origins()
}

fn origins() -> Vec<String> {
    let mut out = vec![std::env::var("HUB_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:8080".into()).trim_end_matches('/').to_string()];
    out.extend(std::env::var("HUB_EXTRA_ORIGINS").unwrap_or_default().split(',').map(|o| o.trim().trim_end_matches('/').to_string()).filter(|o| !o.is_empty()));
    out
}

fn username_of(user: &Map<String, Value>) -> String {
    user.get("username").and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn clean_pub(v: Option<&Value>, limit: usize) -> String {
    clean(v, limit)
}

pub fn clean_access_pub(role: &str, perms: &Map<String, Value>) -> Result<(String, String), String> {
    clean_access(role, perms)
}

fn clean(v: Option<&Value>, limit: usize) -> String {
    match v {
        Some(v) if crate::model::truthy(Some(v)) => crate::model::text_of(v).trim().chars().take(limit).collect(),
        _ => String::new(),
    }
}

fn one_line(v: Option<&Value>, limit: usize) -> String {
    crate::bugs::one_line_pub(v, limit)
}

/// hub.clean_notice: Err with the message Python's ValueError has.
fn clean_notice(data: &Map<String, Value>) -> Result<Vec<(&'static str, rusqlite::types::Value)>, String> {
    let level = match data.get("level").and_then(Value::as_str) { Some("warning") => "warning", _ => "info" };
    let (title_sk, title_en) = (one_line(data.get("title_sk"), 120), one_line(data.get("title_en"), 120));
    let (body_sk, body_en) = (clean(data.get("body_sk"), 2000), clean(data.get("body_en"), 2000));
    if title_sk.is_empty() && title_en.is_empty() {
        return Err("A notice needs a title in Slovak or English".into());
    }
    let raw_lines = match data.get("lines") { Some(v) if crate::model::truthy(Some(v)) => crate::model::text_of(v), _ => String::new() };
    let mut lines: Vec<&str> = Vec::new();
    for x in raw_lines.split(|c: char| c == ',' || c.is_whitespace()).map(str::trim).filter(|x| !x.is_empty()) {
        if !lines.contains(&x) {
            lines.push(x);
        }
    }
    let lines: String = lines.join(",").chars().take(300).collect();
    let raw_stops = match data.get("stops") { Some(v) if crate::model::truthy(Some(v)) => crate::model::text_of(v), _ => String::new() };
    let stops = clean(Some(&json!(raw_stops)), 1000);
    let when = |k: &str| -> Option<i64> {
        match data.get(k) {
            Some(Value::Number(n)) => n.as_f64().filter(|&f| f > 0.0).map(|f| f.trunc() as i64),
            Some(Value::Bool(true)) => Some(1),
            _ => None,
        }
    };
    let (starts, ends) = (when("starts_at"), when("ends_at"));
    if let (Some(s), Some(e)) = (starts, ends) {
        if e <= s {
            return Err("A notice has to end after it starts".into());
        }
    }
    Ok(vec![("level", level.to_string().into()), ("title_sk", title_sk.into()), ("title_en", title_en.into()), ("body_sk", body_sk.into()),
            ("body_en", body_en.into()), ("lines", lines.into()), ("stops", stops.into()), ("starts_at", starts.into()), ("ends_at", ends.into())])
}

type Answer = Result<(u16, Value), String>;

/// notices(/<id>)?(/delete)?, replies(/<id>)?(/delete)?: (id, delete) or None.
fn crud_route(route: &str, top: &str) -> Option<(Option<i64>, bool)> {
    let rest = route.strip_prefix(top)?;
    let (id_part, delete) = match rest.strip_suffix("/delete") { Some(r) => (r, true), None => (rest, false) };
    if id_part.is_empty() {
        return Some((None, delete));
    }
    let digits = id_part.strip_prefix('/')?;
    (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| (digits.parse().ok(), delete))
}

fn exists(conn: &Connection, table: &str, id: i64) -> rusqlite::Result<bool> {
    Ok(conn.query_row(&format!("SELECT 1 FROM {table} WHERE id=?1"), [id], |_| Ok(())).optional()?.is_some())
}

/// The saves of this module, as Python's handlers; None: not one of them (Python's).
pub fn handle(conn: &Connection, user: &Map<String, Value>, route: &str, raw: &[u8], session: &str, follow: &mut Vec<Value>, t: Option<&crate::model::Timetable>) -> Option<Answer> {
    if let Some(a) = crate::pages::save(conn, user, route, raw, follow) {
        return Some(a);
    }
    if let Some(a) = crate::edits::save(conn, user, route, raw, follow, t) {
        return Some(a);
    }
    let username = user.get("username").and_then(Value::as_str).unwrap_or("").to_string();
    if let Some((id, action)) = bug_route(route) {
        return Some(bug_action(conn, user, id, action, raw, follow));
    }
    if let Some(action) = account_route(route) {
        return Some(account(conn, user, action, raw, session));
    }
    if route == "settings" {
        return Some(settings_save(conn, raw, follow));
    }
    if route == "demo" || route == "demo/apk" {
        let data = match crate::writes::body(raw, if route == "demo" { 1_000_000 } else { 41_000_000 }) { Ok(d) => d, Err(e) => return Some(Err(e)) };
        let who = username_of(user);
        return Some(if route == "demo" { crate::demo::save(&who, &data) } else { crate::demo::upload(&who, &data) });
    }
    if route == "server/backup" {
        return Some(crate::health::backup_db().map(|name| (200, json!({"ok": true, "name": name, "backups": crate::health::list_backups()}))));
    }
    if route == "settings/test-oidc" {
        return Some(tokio::runtime::Handle::try_current().map_err(|e| e.to_string()).map(|h| h.block_on(crate::auth::test_oidc())));
    }
    if route == "timetable/update" {
        crate::downloads::request_update();
        return Some(Ok((202, json!({"ok": true}))));
    }
    if route == "timetable/feeds" {
        let answer = crate::writes::body(raw, 1_000_000).and_then(|d| crate::downloads::save_feeds(conn, &username_of(user), &d));
        if answer.as_ref().is_ok_and(|a| a.0 < 400) {
            follow.push(json!({"path": "/internal/reload", "kind": "settings"}));
        }
        return Some(answer);
    }
    if route == "fares" {
        return Some(fares_save(conn, &username, raw, follow));
    }
    let e = |x: rusqlite::Error| x.to_string();
    if let Some((nid, delete)) = crud_route(route, "notices") {
        return Some((|| -> Answer {
            if route == "notices/delete" {
                return Err("invalid literal for int() with base 10: 'delete'".into()); // Python reads "delete" as the id
            }
            if let Some(id) = nid {
                if !exists(conn, "notices", id).map_err(e)? {
                    return Ok((404, json!({"error": "No such notice"})));
                }
            }
            let mut id = nid;
            if delete {
                conn.execute("DELETE FROM notices WHERE id=?1", [nid]).map_err(e)?;
            } else {
                let n = clean_notice(&crate::writes::body(raw, 20_000)?)?;
                let cols: Vec<&str> = n.iter().map(|c| c.0).collect();
                let mut values: Vec<rusqlite::types::Value> = vec![now().into(), username.clone().into()];
                values.extend(n.into_iter().map(|c| c.1));
                match nid {
                    None => {
                        let mut v = vec![rusqlite::types::Value::from(now())];
                        v.extend(values);
                        conn.execute(&format!("INSERT INTO notices(created_at, updated_at, updated_by, {}) VALUES (?,?,?,{})", cols.join(","), vec!["?"; cols.len()].join(",")),
                                     rusqlite::params_from_iter(v)).map_err(e)?;
                        id = Some(conn.last_insert_rowid());
                    }
                    Some(nid) => {
                        values.push(nid.into());
                        conn.execute(&format!("UPDATE notices SET updated_at=?, updated_by=?, {} WHERE id=?", cols.iter().map(|c| format!("{c}=?")).collect::<Vec<_>>().join(", ")),
                                     rusqlite::params_from_iter(values)).map_err(e)?;
                    }
                }
            }
            Ok((200, json!({"ok": true, "id": id})))
        })());
    }
    if let Some((rid, delete)) = crud_route(route, "replies") {
        return Some((|| -> Answer {
            if route == "replies/delete" {
                return Err("invalid literal for int() with base 10: 'delete'".into()); // Python reads "delete" as the id
            }
            if let Some(id) = rid {
                if !exists(conn, "saved_replies", id).map_err(e)? {
                    return Ok((404, json!({"error": "No such reply"})));
                }
            }
            if delete {
                conn.execute("DELETE FROM saved_replies WHERE id=?1", [rid]).map_err(e)?;
                return Ok((200, json!({"ok": true})));
            }
            let data = crate::writes::body(raw, 40_000)?;
            let (title, sk, en) = (one_line(data.get("title"), 80), clean(data.get("bodySk"), 10_000), clean(data.get("bodyEn"), 10_000));
            if title.is_empty() || (sk.is_empty() && en.is_empty()) {
                return Ok((400, json!({"error": "A reply needs a title and a text in Slovak or English"})));
            }
            let id = match rid {
                None => {
                    conn.execute("INSERT INTO saved_replies(title, body_sk, body_en, updated_at, updated_by) VALUES (?1,?2,?3,?4,?5)",
                                 rusqlite::params![title, sk, en, now(), username]).map_err(e)?;
                    conn.last_insert_rowid()
                }
                Some(id) => {
                    conn.execute("UPDATE saved_replies SET title=?1, body_sk=?2, body_en=?3, updated_at=?4, updated_by=?5 WHERE id=?6",
                                 rusqlite::params![title, sk, en, now(), username, id]).map_err(e)?;
                    id
                }
            };
            Ok((200, json!({"ok": true, "id": id})))
        })());
    }
    match route {
        "community/delete" => Some((|| -> Answer {
            let data = crate::writes::body(raw, 1_000_000)?;
            let id = match data.get("id") {
                Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
                Some(Value::String(s)) => Some(s.trim().parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: '{s}'"))?),
                Some(Value::Bool(b)) => Some(i64::from(*b)),
                _ => None,
            };
            let Some(id) = id else { return Ok((500, json!({"error": "Server error"}))) };
            conn.execute("DELETE FROM community_reports WHERE id=?1", [id]).map_err(e)?;
            Ok((200, json!({"ok": true})))
        })()),
        "community/block" => Some((|| -> Answer {
            let data = crate::writes::body(raw, 1_000_000)?;
            let reporter = clean(data.get("reporter"), 64);
            if crate::model::truthy(data.get("unblock")) {
                conn.execute("DELETE FROM blocked_reporters WHERE reporter=?1", [&reporter]).map_err(e)?;
            } else {
                conn.execute("INSERT OR IGNORE INTO blocked_reporters VALUES (?1,?2)", rusqlite::params![reporter, now()]).map_err(e)?;
            }
            Ok((200, json!({"ok": true})))
        })()),
        _ => {
            // releases/<version>/notes
            let rest = route.strip_prefix("releases/")?.strip_suffix("/notes")?;
            let parts: Vec<&str> = rest.split('.').collect();
            if !(2..=4).contains(&parts.len()) || !parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())) {
                return None;
            }
            Some((|| -> Answer {
                let data = crate::writes::body(raw, 20_000)?;
                conn.execute("INSERT INTO releases(version, notes_en, notes_sk, updated_by) VALUES (?1,?2,?3,?4)
                              ON CONFLICT(version) DO UPDATE SET notes_en=excluded.notes_en, notes_sk=excluded.notes_sk, updated_by=excluded.updated_by",
                             rusqlite::params![rest, clean(data.get("en"), 4000), clean(data.get("sk"), 4000), username]).map_err(e)?;
                Ok((200, json!({"ok": true})))
            })())
        }
    }
}

/// Whether a dashboard save is one of Rust's (so the request is answered here, not passed to Python).
pub fn is_mine(route: &str) -> bool {
    crate::pages::is_mine(route) || route == "timetable/update" || route == "timetable/feeds" || route == "server/backup" || route == "settings/test-oidc" || route == "demo" || route == "demo/apk" || crate::edits::is_mine(route) || bug_route(route).is_some() || account_route(route).is_some() || route == "settings" || route == "fares" || crud_route(route, "notices").is_some() || crud_route(route, "replies").is_some() || route == "community/delete" || route == "community/block"
        || route.strip_prefix("releases/").and_then(|r| r.strip_suffix("/notes")).is_some_and(|v| {
            let p: Vec<&str> = v.split('.').collect();
            (2..=4).contains(&p.len()) && p.iter().all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// A dashboard save from start to end (hub.route's signed POST + admin_api): (status, body).
pub fn save(user: Option<&Map<String, Value>>, route: &str, content_type: &str, origin: Option<&str>, raw: &[u8], session: &str, follow: &mut Vec<Value>,
            t: Option<&crate::model::Timetable>) -> Answer {
    let Some(user) = user else { return Ok((401, json!({"error": "Sign in first"}))) };
    if !content_type.contains("application/json") {
        return Ok((415, json!({"error": "JSON only"})));
    }
    if let Some(o) = origin {
        if !origins().contains(&o.trim_end_matches('/').to_string()) {
            return Ok((403, json!({"error": "Wrong origin"})));
        }
    }
    let conn = open()?;
    let username = user.get("username").and_then(Value::as_str).unwrap_or("").to_string();
    let body: Value = serde_json::from_slice(raw).unwrap_or(Value::Null);
    if !allowed(&conn, user, false, route, &HashMap::new(), &body) {
        audit(&conn, &username, &format!("refused: {}", route.chars().take(200).collect::<String>())).map_err(|e| e.to_string())?;
        return Ok((403, json!({"error": "Your account can't do this"})));
    }
    let (status, answer) = handle(&conn, user, route, raw, session, follow, t).ok_or("not a Rust save")??;
    if status < 400 {
        audit(&conn, &username, route).map_err(|e| e.to_string())?;
    }
    Ok((status, answer))
}

/// For the server: the user from the cookie, then save().
pub fn save_request(headers: &axum::http::HeaderMap, route: &str, raw: &[u8], backend: &str, t: Option<std::sync::Arc<crate::model::Timetable>>) -> axum::response::Response {
    let user = match current_user(headers) {
        Ok(u) => u,
        Err(e) => {
            eprintln!("[emhub-rs] save {route}: {e}");
            return plain(500, r#"{"error": "Server error"}"#);
        }
    };
    let ctype = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    let session = crate::admin::session_hash(headers).unwrap_or_default();
    let mut follow = Vec::new();
    let result = save(user.as_ref(), route, ctype, origin, raw, &session, &mut follow, t.as_deref());
    for mut request in follow {
        match request.as_object_mut().and_then(|r| r.remove("path")).and_then(|p| p.as_str().map(str::to_string)) {
            Some(path) => {
                let backend = backend.to_string();
                tokio::runtime::Handle::current().spawn(async move { ask_python(&backend, &path, request).await });
            }
            None => crate::mail::send_bug_mails(&request),
        }
    }
    match result {
        Ok((status, body)) => crate::admin::json_answer(status, &body),
        Err(message) => crate::admin::json_answer(400, &json!({"error": message})),
    }
}

// ---- a report's actions and the user's own account

const BUG_STATUSES: [&str; 6] = ["new", "triaged", "in_progress", "awaiting_release", "resolved", "closed"];

fn text(m: &Map<String, Value>, k: &str) -> String {
    m.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

fn version_ok(v: &str) -> bool {
    let p: Vec<&str> = v.split('.').collect();
    (2..=4).contains(&p.len()) && p.iter().all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
}

/// POST bugs/<id>/(reply|meta|note|status) (hub.admin_bug); mails asked of Python go into `follow`.
fn bug_action(conn: &Connection, user: &Map<String, Value>, id: i64, action: &str, raw: &[u8], follow: &mut Vec<Value>) -> Answer {
    let e = |x: rusqlite::Error| x.to_string();
    let Some(bug) = crate::admin::rows(conn, "SELECT * FROM bugs WHERE id=?1", &[&id])?.into_iter().next() else {
        return Ok((404, json!({"error": "No such bug"})));
    };
    let data = crate::writes::body(raw, 1_000_000)?;
    let t = now();
    let username = text(user, "username");
    let old_status = text(&bug, "status");
    let status = data.get("status").and_then(Value::as_str).filter(|s| BUG_STATUSES.contains(s)).map(str::to_string).unwrap_or_else(|| old_status.clone());
    match action {
        "reply" => {
            let body = clean(data.get("body"), 20_000);
            if body.is_empty() {
                return Ok((400, json!({"error": "Write a reply first"})));
            }
            if text(&bug, "email").is_empty() {
                return Ok((400, json!({"error": "This reporter left no email address"})));
            }
            conn.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body, mail_status) VALUES (?1,?2,'reply',?3,?4,'queued')",
                         rusqlite::params![id, t, username, body]).map_err(e)?;
            let message = conn.last_insert_rowid();
            conn.execute("UPDATE bugs SET status=?1, updated_at=?2 WHERE id=?3", rusqlite::params![status, t, id]).map_err(e)?;
            follow.push(json!({"kind": "bug-reply", "message": message, "agent": username, "agentEmail": text(user, "email")}));
            Ok((200, json!({"ok": true})))
        }
        "meta" => {
            let lang = match data.get("lang").and_then(Value::as_str) { Some(l @ ("sk" | "en")) => l.to_string(), _ => text(&bug, "lang") };
            let given = data.get("labels").map(crate::model::text_of).unwrap_or_else(|| text(&bug, "labels"));
            let mut labels: Vec<String> = Vec::new();
            for v in given.split(',') {
                let x = one_line(Some(&json!(v)), 30).to_lowercase();
                if !x.is_empty() && !labels.contains(&x) {
                    labels.push(x);
                }
            }
            let labels: String = labels.join(",").chars().take(300).collect();
            let fixed_in = one_line(Some(data.get("fixedIn").unwrap_or(&json!(text(&bug, "fixed_in")))), 20);
            if !fixed_in.is_empty() && !version_ok(&fixed_in) {
                return Ok((400, json!({"error": "A version looks like 2.17.1"})));
            }
            let status = if !fixed_in.is_empty() && old_status != "resolved" && old_status != "closed" {
                "awaiting_release".to_string()
            } else if fixed_in.is_empty() && old_status == "awaiting_release" {
                "in_progress".to_string()
            } else {
                old_status.clone()
            };
            conn.execute("UPDATE bugs SET lang=?1, labels=?2, fixed_in=?3, status=?4, updated_at=?5 WHERE id=?6", rusqlite::params![lang, labels, fixed_in, status, t, id]).map_err(e)?;
            if status != old_status {
                conn.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body) VALUES (?1,?2,'status',?3,?4)",
                             rusqlite::params![id, t, username, format!("{old_status} -> {status}")]).map_err(e)?;
            }
            Ok((200, json!({"ok": true})))
        }
        "note" => {
            let body = clean(data.get("body"), 20_000);
            if body.is_empty() {
                return Ok((400, json!({"error": "Write a note first"})));
            }
            conn.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body) VALUES (?1,?2,'note',?3,?4)", rusqlite::params![id, t, username, body]).map_err(e)?;
            conn.execute("UPDATE bugs SET updated_at=?1 WHERE id=?2", rusqlite::params![t, id]).map_err(e)?;
            Ok((200, json!({"ok": true})))
        }
        "status" => {
            if status == old_status {
                return Ok((200, json!({"ok": true})));
            }
            let notify = crate::model::truthy(data.get("notify")) && !text(&bug, "email").is_empty();
            conn.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body, mail_status) VALUES (?1,?2,'status',?3,?4,?5)",
                         rusqlite::params![id, t, username, format!("{old_status} -> {status}"), if notify { "queued" } else { "" }]).map_err(e)?;
            let message = conn.last_insert_rowid();
            conn.execute("UPDATE bugs SET status=?1, updated_at=?2 WHERE id=?3", rusqlite::params![status, t, id]).map_err(e)?;
            if notify {
                follow.push(json!({"kind": "bug-status", "message": message}));
            }
            Ok((200, json!({"ok": true})))
        }
        _ => Ok((404, json!({"error": "Not found"}))),
    }
}

pub fn check_password_pub(password: &str, stored: &str) -> bool {
    check_password(password, stored)
}

/// hub.check_password: scrypt (n 2^14, r 8, p 1, 64 bytes), "scrypt$<salt>$<digest>".
fn check_password(password: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 3 {
        return false;
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    let (Ok(salt), Ok(digest)) = (b64.decode(parts[1]), b64.decode(parts[2])) else { return false };
    let mut actual = vec![0u8; 64];
    let params = scrypt::Params::new(14, 8, 1, 64).unwrap();
    if scrypt::scrypt(password.as_bytes(), &salt, &params, &mut actual).is_err() {
        return false;
    }
    actual.len() == digest.len() && actual.iter().zip(&digest).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
}

/// hub.hash_password
pub fn hash_password(password: &str) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut salt = [0u8; 16];
    getrandom::getrandom(&mut salt).expect("random");
    let mut digest = vec![0u8; 64];
    scrypt::scrypt(password.as_bytes(), &salt, &scrypt::Params::new(14, 8, 1, 64).unwrap(), &mut digest).expect("scrypt");
    format!("scrypt${}${}", b64.encode(salt), b64.encode(digest))
}

/// POST account/(password|email|unlink|oidc-only): the signed-in user's own account. session: this sign-in's token hash.
fn account(conn: &Connection, user: &Map<String, Value>, action: &str, raw: &[u8], session: &str) -> Answer {
    let e = |x: rusqlite::Error| x.to_string();
    let data = crate::writes::body(raw, 1_000_000)?;
    let uid = user.get("id").and_then(Value::as_i64).unwrap_or(-1);
    let others = |conn: &Connection| conn.execute("DELETE FROM sessions WHERE user_id=?1 AND token_hash<>?2", rusqlite::params![uid, session]);
    match action {
        "password" => {
            let current = data.get("current").and_then(Value::as_str).unwrap_or("");
            if !check_password(current, &text(user, "password_hash")) {
                return Ok((400, json!({"error": "Current password is wrong"})));
            }
            let new = data.get("new").and_then(Value::as_str).unwrap_or("");
            if new.chars().count() < 10 {
                return Ok((400, json!({"error": "Use at least 10 characters"})));
            }
            conn.execute("UPDATE users SET password_hash=?1 WHERE id=?2", rusqlite::params![hash_password(new), uid]).map_err(e)?;
            others(conn).map_err(e)?;
            Ok((200, json!({"ok": true})))
        }
        "email" => {
            let email = clean(data.get("email"), 200);
            if !email.is_empty() && !crate::bugs::email_ok_pub(&email) {
                return Ok((400, json!({"error": "Email address looks wrong"})));
            }
            conn.execute("UPDATE users SET email=?1 WHERE id=?2", rusqlite::params![email, uid]).map_err(e)?;
            Ok((200, json!({"ok": true})))
        }
        "unlink" => {
            if crate::model::truthy(user.get("oidc_only")) {
                return Ok((400, json!({"error": "Turn off \"Authentik only\" first, or you could not sign in at all"})));
            }
            if !crate::admin_views::full_setting(conn, "oidc_role_map").trim().is_empty() && text(user, "role") != "admin" {
                return Ok((400, json!({"error": "Your access comes from your Authentik groups, so ask an admin to unlink you"})));
            }
            conn.execute("UPDATE users SET oidc_sub=NULL, oidc_name='' WHERE id=?1", [uid]).map_err(e)?;
            Ok((200, json!({"ok": true})))
        }
        "oidc-only" => {
            let enabled = crate::model::truthy(data.get("enabled"));
            let oidc = !crate::admin_views::full_setting(conn, "oidc_issuer").is_empty() && !crate::admin_views::full_setting(conn, "oidc_client_id").is_empty();
            if enabled && !(crate::model::truthy(user.get("oidc_sub")) && oidc) {
                return Ok((400, json!({"error": "Link your Authentik account first"})));
            }
            conn.execute("UPDATE users SET oidc_only=?1 WHERE id=?2", rusqlite::params![i64::from(enabled), uid]).map_err(e)?;
            if enabled {
                others(conn).map_err(e)?;
            }
            Ok((200, json!({"ok": true})))
        }
        _ => Err(String::new()),
    }
}

fn bug_route(route: &str) -> Option<(i64, &str)> {
    let mut p = route.split('/');
    let (Some("bugs"), Some(id), Some(action), None) = (p.next(), p.next(), p.next(), p.next()) else { return None };
    if !["reply", "meta", "note", "status"].contains(&action) || id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((id.parse().ok()?, action))
}

fn account_route(route: &str) -> Option<&str> {
    route.strip_prefix("account/").filter(|a| ["password", "email", "unlink", "oidc-only"].contains(a))
}

/// A keyed loopback request to Python (its mails, or what it keeps in memory read again).
pub async fn ask_python(backend: &str, path: &str, body: Value) {
    if backend == "off" {
        return; // Python switched off: nobody to tell
    }
    let key = std::env::var("HUB_INTERNAL_KEY").unwrap_or_default();
    let result = crate::live::client().post(format!("http://{backend}{path}")).header("X-Internal-Key", key).header("Content-Type", "application/json")
        .body(body.to_string()).timeout(std::time::Duration::from_secs(60)).send().await;
    match result {
        Ok(r) if r.status().as_u16() == 204 => {}
        Ok(r) => eprintln!("[emhub-rs] {path} {body}: {}", r.status()),
        Err(e) => eprintln!("[emhub-rs] {path} {body}: {e}"),
    }
}

// ---- settings and fares (both also kept in Python's memory: it is told to read them again)

const CATEGORIES: [&str; 7] = ["full", "child", "student", "senior", "ztp", "donor", "companion"];
const FARES_DEFAULT: &str = include_str!("fares_default.json");

/// Python's json.dumps(value, ensure_ascii=False): ", " and ": ", objects in their own order.
pub fn py_dumps_utf8(v: &Value) -> String {
    match v {
        Value::String(_) => {
            let mut out = String::from("\"");
            for c in v.as_str().unwrap().chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    '\u{08}' => out.push_str("\\b"),
                    '\u{0c}' => out.push_str("\\f"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        Value::Array(a) => format!("[{}]", a.iter().map(py_dumps_utf8).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{}: {}", py_dumps_utf8(&json!(k)), py_dumps_utf8(v))).collect::<Vec<_>>().join(", ")),
        other => crate::writes::py_dumps(other),
    }
}

/// hub.clean_access: (role, perms as stored) or the ValueError's message.
fn clean_access(role: &str, perms: &Map<String, Value>) -> Result<(String, String), String> {
    if !["admin", "read-only", "custom"].contains(&role) {
        return Err("The role must be admin, read-only or custom".into());
    }
    if role != "custom" {
        return Ok((role.into(), "{}".into()));
    }
    let tabs = crate::admin::TABS;
    if perms.iter().any(|(tab, level)| !tabs.contains(&tab.as_str()) || !["r", "w", "rw"].contains(&level.as_str().unwrap_or("?"))) {
        return Err(format!("Access looks like bugs:rw, with tabs from: {}", tabs.join(", ")));
    }
    if perms.get("site").and_then(Value::as_str).is_some_and(|l| l.contains('w')) {
        return Err("Only admins can change the website".into());
    }
    let mut sorted: Vec<(&String, &Value)> = perms.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    Ok(("custom".into(), crate::writes::py_dumps(&Value::Object(sorted.into_iter().map(|(k, v)| (k.clone(), v.clone())).collect()))))
}

/// The Authentik groups setting checked line by line (hub.role_rules); Err: Python's message.
pub fn role_rules(text: &str) -> Result<Vec<(String, String, String)>, String> {
    let breaks = ['\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}'];
    let mut rules = Vec::new();
    let mut lines: Vec<&str> = text.split("\r\n").flat_map(|l| l.split(|c| breaks.contains(&c))).collect();
    if text.ends_with(|c| breaks.contains(&c)) {
        lines.pop();
    }
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let (group, value, sep) = match line.split_once('=') { Some((g, v)) => (g.trim(), v.trim(), true), None => (line.trim(), "", false) };
        if !sep || group.is_empty() || value.is_empty() {
            return Err(format!("Write it as: group = admin ({})", line.trim().chars().take(60).collect::<String>()));
        }
        let lower = value.to_lowercase();
        let (role, perms) = if lower == "admin" || lower == "read-only" {
            clean_access(&lower, &Map::new())?
        } else {
            let mut perms = Map::new();
            for x in lower.split_whitespace() {
                let (tab, level) = x.split_once(':').unwrap_or((x, ""));
                perms.insert(tab.to_string(), json!(level));
            }
            clean_access("custom", &perms)?
        };
        rules.push((group.to_string(), role, perms));
    }
    Ok(rules)
}

fn normalize_issuer(value: &str) -> String {
    let value = value.trim();
    let value = value.strip_suffix("/.well-known/openid-configuration").unwrap_or(value);
    if value.is_empty() { String::new() } else { format!("{}/", value.trim_end_matches('/')) }
}

fn save_settings(conn: &Connection, changes: &[(String, String)]) -> rusqlite::Result<()> {
    for (k, v) in changes {
        conn.execute("INSERT INTO settings(key, value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", rusqlite::params![k, v])?;
    }
    Ok(())
}

/// POST settings (hub.admin_api): the dashboard's settings checked as Python checks them.
fn settings_save(conn: &Connection, raw: &[u8], follow: &mut Vec<Value>) -> Answer {
    let data = crate::writes::body(raw, 1_000_000)?;
    let mut changes: Vec<(String, String)> = Vec::new();
    for (key, _, _, secret) in crate::admin_views::SETTINGS.iter().chain([&("web_url", "HUB_WEB_URL", "", false)]) {
        let Some(v) = data.get(*key) else { continue };
        let value = clean(Some(v), if *key == "oidc_role_map" || *key == "school_holidays" { 4000 } else { 500 });
        if *secret && value.is_empty() && !crate::model::truthy(data.get(&format!("{key}_clear"))) {
            continue;
        }
        changes.push((key.to_string(), value));
    }
    let get = |k: &str| changes.iter().find(|c| c.0 == k).map(|c| c.1.clone());
    role_rules(&get("oidc_role_map").unwrap_or_default())?;
    for (k, msg) in [("smtp_security", "Security must be none, starttls or ssl"), ("imap_security", "Security must be none, starttls or ssl")] {
        if get(k).is_some_and(|v| !["none", "starttls", "ssl"].contains(&v.as_str())) {
            return Ok((400, json!({"error": msg})));
        }
    }
    for k in ["smtp_port", "imap_port"] {
        if get(k).is_some_and(|v| v.is_empty() || !v.chars().all(|c| c.is_ascii_digit())) {
            return Ok((400, json!({"error": "Port must be a number"})));
        }
    }
    for k in ["admin_email", "mail_reply_to"] {
        if get(k).is_some_and(|v| !v.is_empty() && !v.split(',').all(|a| crate::bugs::email_ok_pub(a.trim()))) {
            return Ok((400, json!({"error": "Check the email addresses"})));
        }
    }
    if let Some(i) = changes.iter().position(|c| c.0 == "oidc_issuer" && !c.1.is_empty()) {
        changes[i].1 = normalize_issuer(&changes[i].1);
        if !changes[i].1.starts_with("https://") {
            return Ok((400, json!({"error": "The issuer must be an https:// address"})));
        }
    }
    let get = |k: &str| changes.iter().find(|c| c.0 == k).map(|c| c.1.clone()).unwrap_or_else(|| crate::admin_views::full_setting(conn, k));
    let (issuer, client) = (get("oidc_issuer"), get("oidc_client_id"));
    if issuer.is_empty() != client.is_empty() {
        return Ok((400, json!({"error": "Authentik needs both the issuer URL and the client ID (or neither)"})));
    }
    if issuer.is_empty() && conn.query_row("SELECT 1 FROM users WHERE oidc_only=1", [], |_| Ok(())).optional().map_err(|e| e.to_string())?.is_some() {
        return Ok((400, json!({"error": "Some admins sign in with Authentik only; turn that off before removing Authentik"})));
    }
    save_settings(conn, &changes).map_err(|e| e.to_string())?;
    follow.push(json!({"path": "/internal/reload", "kind": "settings"}));
    crate::auth::forget_discovery(); // the issuer may have changed
    let mut saved: Vec<String> = changes.into_iter().map(|c| c.0).collect();
    saved.sort();
    saved.dedup();
    Ok((200, json!({"ok": true, "saved": saved})))
}

// fares.clean, with Python's errors as messages
fn f_text(v: Option<&Value>, limit: usize) -> Result<String, String> {
    let raw = match v { Some(v) if crate::model::truthy(Some(v)) => crate::model::text_of(v), _ => String::new() };
    let value = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if value.is_empty() || value.chars().count() > limit {
        return Err("A name is missing or too long".into());
    }
    Ok(value)
}

fn f_day(v: Option<&Value>) -> Result<String, String> {
    let value = match v { Some(v) if crate::model::truthy(Some(v)) => crate::model::text_of(v), _ => String::new() }.trim().to_string();
    let ok = value.len() == 10 && value.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() });
    if !value.is_empty() && !ok {
        return Err("A date is written like 2026-11-30".into());
    }
    Ok(value)
}

fn f_pair(v: Option<&Value>) -> Result<Value, String> {
    let Some(a) = v.and_then(Value::as_array).filter(|a| a.len() == 2) else { return Err("A price is [card, cash] in cents".into()) };
    for c in a {
        let ok = c.is_null() || c.as_i64().is_some_and(|n| (0..=100_000).contains(&n)) && !c.is_f64();
        if !ok {
            return Err("A price is a whole number of cents, or empty".into());
        }
    }
    Ok(Value::Array(a.clone()))
}

fn f_int(v: Option<&Value>) -> Result<i64, String> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(0),
        Some(Value::Bool(true)) => Ok(1),
        Some(Value::Number(n)) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Some(Value::String(s)) if s.is_empty() => Ok(0),
        Some(Value::String(s)) => s.trim().parse().map_err(|_| format!("invalid literal for int() with base 10: '{s}'")),
        Some(_) => Err("int() argument must be a string, a bytes-like object or a real number".into()),
    }
}

/// GET fares (dashboard): the table, the categories and the price lists that end within a week (fares.due).
pub fn fares_view(conn: &Connection) -> Value {
    let mut table = fares_load(&crate::admin_views::full_setting(conn, "fares"));
    let limit = (crate::model::local_date(crate::community::now()) + chrono::Duration::days(7)).format("%Y-%m-%d").to_string();
    let due: Vec<Value> = table["tariffs"].as_array().into_iter().flatten()
        .filter(|t| t.get("validTo").and_then(Value::as_str).is_some_and(|v| !v.is_empty() && v <= limit.as_str()))
        .map(|t| json!({"name": t["name"], "validTo": t["validTo"]})).collect();
    table["categories"] = json!(CATEGORIES);
    table["due"] = json!(due);
    table
}

/// fares.load: the saved table cleaned, or with none or a broken one the price lists.
pub fn fares_load(saved: &str) -> Value {
    let default = || serde_json::from_str(FARES_DEFAULT).unwrap();
    match serde_json::from_str::<Value>(saved) {
        Ok(Value::Object(m)) if !saved.is_empty() => fares_clean(&m).unwrap_or_else(|_| default()),
        _ => default(),
    }
}

fn fares_clean(data: &Map<String, Value>) -> Result<Value, String> {
    let Some(tariffs) = data.get("tariffs").and_then(Value::as_array).filter(|t| (1..=40).contains(&t.len())) else {
        return Err("Fares need a list of tariffs".into());
    };
    let (mut out, mut seen) = (Vec::new(), Vec::<String>::new());
    for t in tariffs {
        let Some(t) = t.as_object() else { return Err("A tariff is an object".into()) };
        let id = f_text(t.get("id"), 30)?;
        let kind = t.get("kind").and_then(Value::as_str).filter(|k| *k == "flat" || *k == "units");
        let Some(kind) = kind.filter(|_| !seen.contains(&id)) else { return Err("Each tariff needs its own id and a kind (flat or units)".into()) };
        seen.push(id.clone());
        let ops: Vec<Value> = match t.get("operators") {
            Some(v) if crate::model::truthy(Some(v)) => match v {
                Value::Array(a) => a.iter().map(|o| f_text(Some(o), 80).map(Value::String)).collect::<Result<_, _>>()?,
                Value::String(s) => s.chars().map(|c| f_text(Some(&json!(c.to_string())), 80).map(Value::String)).collect::<Result<_, _>>()?,
                Value::Object(m) => m.keys().map(|k| f_text(Some(&json!(k)), 80).map(Value::String)).collect::<Result<_, _>>()?,
                _ => return Err("'int' object is not iterable".into()),
            },
            _ => Vec::new(),
        };
        let mut row = Map::new();
        row.insert("id".into(), json!(id));
        row.insert("name".into(), json!(f_text(t.get("name"), 60)?));
        row.insert("kind".into(), json!(kind));
        row.insert("operators".into(), Value::Array(ops.into_iter().take(30).collect()));
        row.insert("validFrom".into(), json!(f_day(t.get("validFrom"))?));
        row.insert("validTo".into(), json!(f_day(t.get("validTo"))?));
        if kind == "flat" {
            row.insert("transferMinutes".into(), json!(f_int(t.get("transferMinutes"))?.clamp(0, 600)));
            row.insert("transferCents".into(), json!(f_int(t.get("transferCents"))?.clamp(0, 100_000)));
            let prices = match t.get("prices") { Some(v) if crate::model::truthy(Some(v)) => v.clone(), _ => json!({}) };
            let ok = prices.as_object().is_some_and(|p| p.contains_key("full") && p.keys().all(|k| CATEGORIES.contains(&k.as_str())));
            if !ok {
                return Err("A flat tariff needs prices by category, with at least full".into());
            }
            let mut p = Map::new();
            for c in CATEGORIES {
                if let Some(v) = prices.get(c) {
                    p.insert(c.into(), f_pair(Some(v))?);
                }
            }
            row.insert("prices".into(), Value::Object(p));
        } else {
            let how = match t.get("as") { Some(v) if crate::model::truthy(Some(v)) => v.clone(), _ => json!({}) };
            let ok = how.as_object().is_some_and(|h| h.iter().all(|(k, v)| CATEGORIES.contains(&k.as_str()) && ["full", "discount", "special"].contains(&v.as_str().unwrap_or("?"))));
            if !ok {
                return Err("Categories of a units tariff pay full, discount or special".into());
            }
            let Some(bands) = t.get("bands").and_then(Value::as_array).filter(|b| (1..=60).contains(&b.len())) else {
                return Err("A units tariff needs its bands".into());
            };
            row.insert("as".into(), how);
            row.insert("special".into(), f_pair(t.get("special"))?);
            let mut out_bands = Vec::new();
            for b in bands {
                let b = b.as_object().ok_or("list indices must be integers or slices, not str")?;
                let up = f_int(Some(b.get("upTo").ok_or("'upTo'")?))?;
                let mut band = Map::new();
                band.insert("upTo".into(), json!(up));
                band.insert("minutes".into(), json!(f_int(b.get("minutes"))?));
                band.insert("full".into(), f_pair(b.get("full"))?);
                band.insert("discount".into(), f_pair(b.get("discount"))?);
                out_bands.push(Value::Object(band));
            }
            let ups: Vec<i64> = out_bands.iter().map(|b| b["upTo"].as_i64().unwrap()).collect();
            let mut sorted = ups.clone();
            sorted.sort();
            sorted.dedup();
            if ups != sorted || ups[0] < 1 {
                return Err("Bands go up by tariff units, each once".into());
            }
            row.insert("bands".into(), Value::Array(out_bands));
        }
        out.push(Value::Object(row));
    }
    Ok(json!({"tariffs": out}))
}

/// POST fares: the price table saved as Python saves it (json.dumps, ensure_ascii=False).
fn fares_save(conn: &Connection, username: &str, raw: &[u8], follow: &mut Vec<Value>) -> Answer {
    let data = crate::writes::body(raw, 200_000)?;
    let reset = crate::model::truthy(data.get("reset"));
    let table: Value = if reset { serde_json::from_str(FARES_DEFAULT).unwrap() } else {
        match fares_clean(&data) {
            Ok(t) => t,
            Err(e) => return Ok((400, json!({"error": if e.is_empty() { "Check the fares".to_string() } else { e }}))),
        }
    };
    save_settings(conn, &[("fares".into(), py_dumps_utf8(&table))]).map_err(|e| e.to_string())?;
    audit(conn, username, if reset { "fares reset to the price lists" } else { "fares changed" }).map_err(|e| e.to_string())?;
    follow.push(json!({"path": "/internal/reload", "kind": "settings"}));
    let mut answer = table;
    answer["categories"] = json!(CATEGORIES);
    Ok((200, answer))
}
