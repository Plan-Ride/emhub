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
fn origins() -> Vec<String> {
    let mut out = vec![std::env::var("HUB_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:8080".into()).trim_end_matches('/').to_string()];
    out.extend(std::env::var("HUB_EXTRA_ORIGINS").unwrap_or_default().split(',').map(|o| o.trim().trim_end_matches('/').to_string()).filter(|o| !o.is_empty()));
    out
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
pub fn handle(conn: &Connection, user: &Map<String, Value>, route: &str, raw: &[u8], session: &str, follow: &mut Vec<Value>) -> Option<Answer> {
    let username = user.get("username").and_then(Value::as_str).unwrap_or("").to_string();
    if let Some((id, action)) = bug_route(route) {
        return Some(bug_action(conn, user, id, action, raw, follow));
    }
    if let Some(action) = account_route(route) {
        return Some(account(conn, user, action, raw, session));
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
    bug_route(route).is_some() || account_route(route).is_some() || crud_route(route, "notices").is_some() || crud_route(route, "replies").is_some() || route == "community/delete" || route == "community/block"
        || route.strip_prefix("releases/").and_then(|r| r.strip_suffix("/notes")).is_some_and(|v| {
            let p: Vec<&str> = v.split('.').collect();
            (2..=4).contains(&p.len()) && p.iter().all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// A dashboard save from start to end (hub.route's signed POST + admin_api): (status, body).
pub fn save(user: Option<&Map<String, Value>>, route: &str, content_type: &str, origin: Option<&str>, raw: &[u8], session: &str, follow: &mut Vec<Value>) -> Answer {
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
    let (status, answer) = handle(&conn, user, route, raw, session, follow).ok_or("not a Rust save")??;
    if status < 400 {
        audit(&conn, &username, route).map_err(|e| e.to_string())?;
    }
    Ok((status, answer))
}

/// For the server: the user from the cookie, then save().
pub fn save_request(headers: &axum::http::HeaderMap, route: &str, raw: &[u8], backend: &str) -> axum::response::Response {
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
    let result = save(user.as_ref(), route, ctype, origin, raw, &session, &mut follow);
    for request in follow {
        let backend = backend.to_string();
        tokio::runtime::Handle::current().spawn(async move { ask_python(&backend, "/internal/mail", request).await });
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
    let key = std::env::var("HUB_INTERNAL_KEY").unwrap_or_default();
    let result = crate::live::client().post(format!("http://{backend}{path}")).header("X-Internal-Key", key).header("Content-Type", "application/json")
        .body(body.to_string()).timeout(std::time::Duration::from_secs(60)).send().await;
    match result {
        Ok(r) if r.status().as_u16() == 204 => {}
        Ok(r) => eprintln!("[emhub-rs] {path} {body}: {}", r.status()),
        Err(e) => eprintln!("[emhub-rs] {path} {body}: {e}"),
    }
}
