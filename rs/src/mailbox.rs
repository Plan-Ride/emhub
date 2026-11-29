//! The Mail tab: the shared mailbox over IMAP (imap.rs), replies through the same SMTP as every other email
//! (hub.py: mailbox, imap_connect, mail_folders, imap_name, mail_list, mail_fetch, mail_view, mail_compose,
//! mail_drop_draft, mail_inbox_status, mail_watch, mail_addresses), and GET stats with the unread count.

use crate::imap::Imap;
use mail_parser::MimeHeaders;
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

type Answer = (u16, Value);

fn err(status: u16, m: &str) -> Answer {
    (status, json!({"error": m}))
}

fn setting(k: &str) -> String {
    crate::admin::open().map(|c| crate::admin_views::full_setting(&c, k)).unwrap_or_default()
}

/// The inbox at the last look: (unread, next uid).
fn inbox() -> &'static Mutex<Option<(i64, i64)>> {
    static I: OnceLock<Mutex<Option<(i64, i64)>>> = OnceLock::new();
    I.get_or_init(Default::default)
}

pub fn unread() -> i64 {
    inbox().lock().unwrap().map_or(0, |x| x.0)
}

enum Fail {
    /// not set up (503)
    Setup(String),
    /// the mailbox unreachable or refusing (502)
    Down(String),
    /// a bad request (400)
    Bad(String),
}

fn connect() -> Result<Imap, Fail> {
    let host = setting("imap_host");
    let user = setting("imap_user");
    if host.is_empty() || user.is_empty() {
        return Err(Fail::Setup("The mailbox isn't set up yet: an admin adds the IMAP server in Settings".into()));
    }
    let port = setting("imap_port").parse().unwrap_or(143);
    Imap::connect(&host, port, &setting("imap_security"), &user, &setting("imap_pass")).map_err(Fail::Down)
}

fn folder_arg(name: &str) -> Result<String, Fail> {
    let name = if name.is_empty() { "INBOX" } else { name };
    if name.chars().count() > 200 || name.chars().any(|c| c == '"' || c == '\\' || (c as u32) < 0x20) {
        return Err(Fail::Bad("Unknown folder".into()));
    }
    Ok(format!("\"{name}\""))
}

fn select(c: &mut Imap, folder: &str, readonly: bool) -> Result<(), Fail> {
    let f = folder_arg(folder)?;
    c.run(&format!("{} {f}", if readonly { "EXAMINE" } else { "SELECT" }), None).map(|_| ()).map_err(|_| Fail::Bad("Unknown folder".into()))
}

fn folders(c: &mut Imap) -> Result<Vec<String>, Fail> {
    let re = regex::Regex::new(r#"^\* LIST \((.*?)\) (?:"[^"]*"|NIL) (.*)$"#).unwrap();
    let mut out = Vec::new();
    for line in c.run("LIST \"\" \"*\"", None).map_err(Fail::Down)? {
        let Some(m) = re.captures(&line.text) else { continue };
        if m[1].contains("\\Noselect") {
            continue;
        }
        let name = m[2].trim();
        let name = if name == "{}" && !line.literals.is_empty() { String::from_utf8_lossy(&line.literals[0]).into_owned() }
                   else if name.starts_with('"') && name.ends_with('"') && name.len() >= 2 { name[1..name.len() - 1].replace("\\\"", "\"") } else { name.to_string() };
        out.push(name);
    }
    let order = ["INBOX", "Sent", "Drafts", "Archive", "Starred", "All Mail", "Spam", "Trash"];
    out.sort_by_key(|n| (order.iter().position(|o| o == n).unwrap_or(order.len()), n.to_lowercase()));
    Ok(out)
}

/// IMAP's modified UTF-7 folder names as people read them ("Plaveck&AP0-" is "Plavecký").
fn imap_name(raw: &str) -> String {
    use base64::Engine;
    let re = regex::Regex::new(r"&([A-Za-z0-9+,]*)-").unwrap();
    let mut ok = true;
    let out = re.replace_all(raw, |c: &regex::Captures| {
        if c[1].is_empty() {
            return "&".to_string();
        }
        let b64 = c[1].replace(',', "/");
        let padded = format!("{b64}{}", "=".repeat((4 - b64.len() % 4) % 4));
        match base64::engine::general_purpose::STANDARD.decode(padded) {
            Ok(bytes) if bytes.len() % 2 == 0 => String::from_utf16(&bytes.chunks(2).map(|p| u16::from_be_bytes([p[0], p[1]])).collect::<Vec<_>>()).unwrap_or_else(|_| { ok = false; String::new() }),
            _ => { ok = false; String::new() }
        }
    }).into_owned();
    if ok { out } else { raw.to_string() }
}

fn addresses(a: Option<&mail_parser::Address>) -> String {
    let Some(a) = a else { return String::new() };
    let one = |x: &mail_parser::Addr| -> String {
        let addr = x.address.as_deref().unwrap_or("");
        match x.name.as_deref().filter(|n| !n.is_empty()) {
            Some(n) if addr.is_empty() => n.to_string(),
            Some(n) => {
                let special = n.chars().any(|c| "()<>@,;:\\\".[]".contains(c));
                if special { format!("\"{}\" <{addr}>", n.replace('\\', "\\\\").replace('"', "\\\"")) } else { format!("{n} <{addr}>") }
            }
            None => addr.to_string(),
        }
    };
    match a {
        mail_parser::Address::List(list) => list.iter().map(one).collect::<Vec<_>>().join(", "),
        mail_parser::Address::Group(groups) => groups.iter().flat_map(|g| g.addresses.iter()).map(one).collect::<Vec<_>>().join(", "),
    }
}

/// A header as written (ids keep their <>), lines unfolded.
fn header_text(m: &mail_parser::Message, name: &str) -> String {
    m.header_raw(name).map(|r| r.split_whitespace().collect::<Vec<_>>().join(" ")).unwrap_or_default()
}

fn kind(p: &mail_parser::MessagePart) -> (String, String) {
    p.content_type().map_or(("text".into(), "plain".into()), |c| (c.ctype().to_lowercase(), c.subtype().unwrap_or("").to_lowercase()))
}

/// The attachments as Python's iter_attachments has them: the top part's own, not the body candidates or what a
/// multipart/related page shows inline.
fn attachments<'a>(m: &'a mail_parser::Message<'a>) -> Vec<&'a mail_parser::MessagePart<'a>> {
    let Some(root) = m.parts.first() else { return Vec::new() };
    let (main, sub) = kind(root);
    let mail_parser::PartType::Multipart(ids) = &root.body else { return Vec::new() };
    if main != "multipart" || sub == "alternative" {
        return Vec::new();
    }
    let parts: Vec<&mail_parser::MessagePart> = ids.iter().filter_map(|&i| m.parts.get(i as usize)).collect();
    let bare = |s: &str| s.trim().trim_start_matches('<').trim_end_matches('>').to_string();
    if sub == "related" {
        if let Some(start) = root.content_type().and_then(|c| c.attribute("start")).map(bare) {
            let found = parts.iter().any(|p| p.content_id().map(bare).as_deref() == Some(start.as_str()));
            if found {
                return parts.into_iter().filter(|p| p.content_id().map(bare).as_deref() != Some(start.as_str())).collect();
            }
        }
        return parts.into_iter().skip(1).collect();
    }
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for p in parts {
        let (a, b) = kind(p);
        let body = matches!((a.as_str(), b.as_str()), ("text", "plain") | ("text", "html") | ("multipart", "related") | ("multipart", "alternative"));
        let attached = p.content_disposition().is_some_and(|d| d.ctype().eq_ignore_ascii_case("attachment"));
        if body && !attached && !seen.contains(&b) {
            seen.push(b);
            continue;
        }
        out.push(p);
    }
    out
}

fn date_of(m: &mail_parser::Message) -> i64 {
    m.date().map_or(0, |d| d.to_timestamp())
}

fn internal_date(text: &str) -> f64 {
    chrono::DateTime::parse_from_str(text.trim(), "%d-%b-%Y %H:%M:%S %z").map_or(0.0, |d| d.timestamp() as f64)
}

fn list(c: &mut Imap, folder: &str, q: &str, page: usize) -> Result<Value, Fail> {
    let size = 50;
    select(c, folder, true)?;
    let found = if q.is_empty() { c.run("UID SEARCH ALL", None) } else { c.run("UID SEARCH CHARSET UTF-8 TEXT", Some(q.as_bytes())) };
    let uids: Vec<i64> = found.ok().into_iter().flatten().filter_map(|l| l.text.strip_prefix("* SEARCH").map(str::to_string))
        .flat_map(|t| t.split_whitespace().filter_map(|x| x.parse().ok()).collect::<Vec<i64>>()).collect();
    let total = uids.len();
    let mut arrived: HashMap<i64, f64> = HashMap::new();
    if !uids.is_empty() {
        let re = regex::Regex::new(r#"UID (\d+).*?INTERNALDATE "([^"]+)"|INTERNALDATE "([^"]+)".*?UID (\d+)"#).unwrap();
        for l in c.run("UID FETCH 1:* (UID INTERNALDATE)", None).map_err(Fail::Down)? {
            if let Some(m) = re.captures(&l.text) {
                let (uid, d) = match (m.get(1), m.get(2)) { (Some(u), Some(d)) => (u.as_str(), d.as_str()), _ => (&m[4], &m[3]) };
                arrived.insert(uid.parse().unwrap_or(0), internal_date(d));
            }
        }
    }
    let mut sorted = uids.clone();
    sorted.sort_by(|a, b| (arrived.get(b).copied().unwrap_or(0.0), *b).partial_cmp(&(arrived.get(a).copied().unwrap_or(0.0), *a)).unwrap_or(std::cmp::Ordering::Equal));
    let chunk: Vec<i64> = sorted.into_iter().skip(page * size).take(size).collect();
    if chunk.is_empty() {
        return Ok(json!({"total": total, "messages": []}));
    }
    let ids: Vec<String> = chunk.iter().map(i64::to_string).collect();
    let uid_re = regex::Regex::new(r"UID (\d+)").unwrap();
    let flags_re = regex::Regex::new(r"FLAGS \(([^)]*)\)").unwrap();
    let mut found: HashMap<i64, Value> = HashMap::new();
    for l in c.run(&format!("UID FETCH {} (UID FLAGS BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT DATE)])", ids.join(",")), None).map_err(Fail::Down)? {
        let (Some(uid), Some(head)) = (uid_re.captures(&l.text), l.literals.first()) else { continue };
        let uid: i64 = uid[1].parse().unwrap_or(0);
        let flags = flags_re.captures(&l.text).map(|f| f[1].to_string()).unwrap_or_default();
        let m = mail_parser::MessageParser::default().parse_headers(head.as_slice());
        let (from, to, subject, date) = m.as_ref().map_or((String::new(), String::new(), String::new(), 0), |m| (addresses(m.from()), addresses(m.to()), m.subject().unwrap_or("").to_string(), date_of(m)));
        found.insert(uid, json!({"uid": uid, "from": from, "to": to, "subject": subject, "date": date, "seen": flags.contains("\\Seen"), "answered": flags.contains("\\Answered")}));
    }
    Ok(json!({"total": total, "messages": chunk.iter().filter_map(|u| found.remove(u)).collect::<Vec<_>>()}))
}

fn fetch(c: &mut Imap, folder: &str, uid: i64, mark_seen: bool) -> Result<Vec<u8>, Fail> {
    select(c, folder, !mark_seen)?;
    let lines = c.run(&format!("UID FETCH {uid} (BODY.PEEK[])"), None).map_err(Fail::Down)?;
    let raw = lines.into_iter().find_map(|l| l.literals.into_iter().next()).ok_or_else(|| Fail::Bad("This message isn't there any more".into()))?;
    if mark_seen {
        let _ = c.run(&format!("UID STORE {uid} +FLAGS (\\Seen)"), None);
    }
    Ok(raw)
}

fn view(raw: &[u8]) -> Value {
    let Some(m) = mail_parser::MessageParser::default().parse(raw) else { return json!({}) };
    let html_part = m.html_body.iter().filter_map(|&i| m.parts.get(i)).find(|p| matches!(p.body, mail_parser::PartType::Html(_)));
    let text_part = m.text_body.iter().filter_map(|&i| m.parts.get(i)).find(|p| matches!(p.body, mail_parser::PartType::Text(_)));
    let (content, html) = match (html_part, text_part) {
        (Some(p), _) => (p.text_contents().unwrap_or("").to_string(), true),
        (None, Some(p)) => (p.text_contents().unwrap_or("").to_string(), false),
        _ => (String::new(), false),
    };
    let attachments: Vec<Value> = attachments(&m).into_iter().enumerate().map(|(n, a)| json!({"n": n, "name": a.attachment_name().unwrap_or("attachment"), "size": a.contents().len()})).collect();
    json!({"from": addresses(m.from()), "to": addresses(m.to()), "cc": addresses(m.cc()), "replyTo": addresses(m.reply_to()), "subject": m.subject().unwrap_or(""),
           "date": date_of(&m), "messageId": header_text(&m, "Message-ID"), "html": if html { content.clone() } else { String::new() },
           "text": if html { crate::mail::html_to_text(&content) } else { content }, "attachments": attachments})
}

/// Addresses typed in To or Cc: each must look like one, at most 20 (mail_addresses).
fn mail_addresses(v: Option<&Value>) -> Result<Vec<String>, Fail> {
    let text = crate::bugs::one_line_pub(v, 2000);
    let (mut parts, mut cur, mut quoted, mut angle) = (Vec::new(), String::new(), false, false);
    for ch in text.chars() {
        match ch {
            '"' => quoted = !quoted,
            '<' if !quoted => angle = true,
            '>' if !quoted => angle = false,
            ',' if !quoted && !angle => {
                parts.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(ch);
    }
    parts.push(cur);
    let found: Vec<String> = parts.iter().filter_map(|p| {
        let a = match (p.find('<'), p.rfind('>')) { (Some(i), Some(j)) if j > i => p[i + 1..j].trim().to_string(), _ => p.trim().trim_matches('"').trim().to_string() };
        (!a.is_empty()).then_some(a)
    }).collect();
    if found.len() > 20 || !found.iter().all(|a| crate::bugs::email_ok_pub(a)) {
        return Err(Fail::Bad("Check the addresses".into()));
    }
    Ok(found)
}

fn encode_header(s: &str) -> String {
    use base64::Engine;
    if s.is_ascii() { s.to_string() } else { format!("=?utf-8?b?{}?=", base64::engine::general_purpose::STANDARD.encode(s.as_bytes())) }
}

/// The email written in the Mail tab, as bytes (mail_compose): (message, recipients). A draft may lack both.
fn compose(c: &mut Imap, data: &Map<String, Value>, draft: bool) -> Result<(Vec<u8>, Vec<String>, String), Fail> {
    use base64::Engine;
    let (to, cc) = (mail_addresses(data.get("to"))?, mail_addresses(data.get("cc"))?);
    let subject = crate::bugs::one_line_pub(data.get("subject"), 300);
    let body = crate::admin_writes::clean_pub(data.get("body"), 100_000);
    if !draft && (to.is_empty() || body.is_empty()) {
        return Err(Fail::Bad("Add who it goes to and write something".into()));
    }
    let from = setting("mail_from");
    let domain = from.rsplit_once('@').map(|x| x.1.trim_matches(|c| c == '>' || c == ' ').to_string()).filter(|d| !d.is_empty()).unwrap_or_else(|| "karafa.net".into());
    let original = data.get("replyTo").and_then(Value::as_object).cloned().unwrap_or_default();
    let thread = if crate::model::truthy(original.get("uid")) {
        let folder = original.get("folder").and_then(Value::as_str).filter(|f| !f.is_empty()).unwrap_or("INBOX").to_string();
        let raw = fetch(c, &folder, original["uid"].as_i64().unwrap_or(0), false)?;
        let m = mail_parser::MessageParser::default().parse(raw.as_slice());
        let id = m.as_ref().map(|m| header_text(m, "Message-ID")).unwrap_or_default();
        let refs = m.as_ref().map(|m| header_text(m, "References")).unwrap_or_default();
        (id.clone(), format!("{refs} {id}").trim().to_string())
    } else if crate::model::truthy(data.get("draftUid")) {
        let raw = fetch(c, "Drafts", data["draftUid"].as_i64().unwrap_or(0), false)?;
        let m = mail_parser::MessageParser::default().parse(raw.as_slice());
        (m.as_ref().map(|m| header_text(m, "In-Reply-To")).unwrap_or_default(), m.as_ref().map(|m| header_text(m, "References")).unwrap_or_default())
    } else {
        (String::new(), String::new())
    };
    let mut head = vec![format!("From: {from}")];
    if !to.is_empty() {
        head.push(format!("To: {}", to.join(", ")));
    }
    if !cc.is_empty() {
        head.push(format!("Cc: {}", cc.join(", ")));
    }
    head.push(format!("Subject: {}", encode_header(&subject)));
    head.push(format!("Date: {}", chrono::Utc::now().to_rfc2822()));
    head.push(format!("Message-ID: <{}.{}@{domain}>", crate::community::now(), crate::shares::token(9)));
    if !thread.0.is_empty() {
        head.push(format!("In-Reply-To: {}", thread.0));
        head.push(format!("References: {}", if thread.1.is_empty() { &thread.0 } else { &thread.1 }));
    }
    head.extend(["MIME-Version: 1.0".to_string(), "Content-Type: text/plain; charset=\"utf-8\"".into(), "Content-Transfer-Encoding: base64".into()]);
    let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{body}\n").as_bytes());
    let lines: Vec<&str> = encoded.as_bytes().chunks(76).map(|c| std::str::from_utf8(c).unwrap()).collect();
    let raw = format!("{}\r\n\r\n{}\r\n", head.join("\r\n"), lines.join("\r\n"));
    let mut all = to.clone();
    all.extend(cc);
    Ok((raw.into_bytes(), all, subject))
}

fn drop_draft(c: &mut Imap, uid: i64) -> Result<(), Fail> {
    select(c, "Drafts", false)?;
    c.run(&format!("UID STORE {uid} +FLAGS (\\Deleted)"), None).map_err(Fail::Down)?;
    c.run(&format!("UID EXPUNGE {uid}"), None).map_err(Fail::Down)?;
    Ok(())
}

/// The inbox's unread count and next uid: open dashboards hear "mail" when either changed (mail_inbox_status).
fn inbox_status(c: &mut Imap) {
    let Ok(lines) = c.run("STATUS \"INBOX\" (UNSEEN UIDNEXT)", None) else { return };
    let text: String = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(" ");
    let num = |k: &str| regex::Regex::new(&format!(r"{k} (\d+)")).unwrap().captures(&text).and_then(|m| m[1].parse().ok()).unwrap_or(0);
    let seen = (num("UNSEEN"), num("UIDNEXT"));
    let mut i = inbox().lock().unwrap();
    if *i != Some(seen) {
        *i = Some(seen);
        crate::admin::publish("mail");
    }
}

/// A look at the inbox every 20 s (mail_watch).
pub async fn watch() {
    if crate::mail::staging() {
        return;
    }
    let mut last_error: Option<String> = None;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
        if setting("imap_host").is_empty() || setting("imap_user").is_empty() {
            continue;
        }
        let result = tokio::task::spawn_blocking(|| connect().map(|mut c| { inbox_status(&mut c); c.logout(); })).await;
        match result {
            Ok(Ok(())) => last_error = None,
            Ok(Err(Fail::Down(e) | Fail::Setup(e) | Fail::Bad(e))) => {
                if last_error.as_deref() != Some(e.as_str()) {
                    eprintln!("[emhub-rs] mailbox check failed: {e}");
                    last_error = Some(e);
                }
            }
            Err(_) => {}
        }
    }
}

/// One Mail tab request (Handler.mailbox): (status, JSON answer) or the attachment's bytes and name.
fn answer(user: &Map<String, Value>, route: &str, q: &HashMap<String, String>, data: &Map<String, Value>) -> Result<Answer, (Vec<u8>, String)> {
    let mut c = match connect() {
        Ok(c) => c,
        Err(Fail::Setup(m)) => return Ok(err(503, &m)),
        Err(Fail::Down(m) | Fail::Bad(m)) => return Ok(err(502, &format!("Can't reach the mailbox ({m}). Is Proton Bridge running?"))),
    };
    let folder = q.get("folder").filter(|f| !f.is_empty()).cloned().unwrap_or_else(|| "INBOX".into());
    let username = crate::model::text_of(&user["username"]);
    let audit = |line: &str| { if let Ok(conn) = crate::admin::open() { let _ = crate::admin_writes::audit(&conn, &username, line); } };
    let mut attachment = None;
    let result = (|| -> Result<Answer, Fail> {
        let int = |k: &str| q.get(k).and_then(|x| x.trim().parse::<i64>().ok()).unwrap_or(0);
        match route {
            "mailbox/folders" => {
                let f = folders(&mut c)?;
                let names: Map<String, Value> = f.iter().map(|n| (n.clone(), json!(imap_name(n)))).collect();
                Ok((200, json!({"folders": f, "names": names, "address": setting("mail_from")})))
            }
            "mailbox/list" => {
                let page = q.get("page").filter(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())).and_then(|p| p.parse().ok()).unwrap_or(0);
                list(&mut c, &folder, &crate::bugs::one_line_pub(q.get("q").map(|x| json!(x)).as_ref(), 100), page).map(|v| (200, v))
            }
            "mailbox/message" => Ok((200, view(&fetch(&mut c, &folder, int("uid"), crate::admin::can(user, "mail", "w"))?))),
            "mailbox/attachment" => {
                let raw = fetch(&mut c, &folder, int("uid"), false)?;
                let m = mail_parser::MessageParser::default().parse(raw.as_slice()).ok_or_else(|| Fail::Bad("No such attachment".into()))?;
                let n = int("n");
                let Some(part) = attachments(&m).into_iter().nth(n.max(0) as usize).filter(|_| n >= 0) else { return Ok(err(404, "No such attachment")) };
                let name: String = part.attachment_name().unwrap_or("attachment").chars().map(|ch| if ch.is_alphanumeric() || "_.- ".contains(ch) { ch } else { '_' }).collect();
                attachment = Some((part.contents().to_vec(), name.chars().take(100).collect()));
                Ok((200, json!({})))
            }
            "mailbox/send" => {
                let (raw, to, subject) = compose(&mut c, data, false)?;
                let sent = send_raw(&raw, &to);
                if let Err(e) = sent {
                    return Ok(err(502, &format!("Not sent: {e}")));
                }
                let original = data.get("replyTo").and_then(Value::as_object).cloned().unwrap_or_default();
                if crate::model::truthy(original.get("uid")) {
                    select(&mut c, original.get("folder").and_then(Value::as_str).filter(|f| !f.is_empty()).unwrap_or("INBOX"), false)?;
                    let _ = c.run(&format!("UID STORE {} +FLAGS (\\Answered)", original["uid"].as_i64().unwrap_or(0)), None);
                }
                if crate::model::truthy(data.get("draftUid")) {
                    drop_draft(&mut c, data["draftUid"].as_i64().unwrap_or(0))?;
                }
                audit(&format!("mail to {}: {subject}", to.join(", ")));
                Ok((200, json!({"ok": true})))
            }
            "mailbox/draft" => {
                let (raw, _, _) = compose(&mut c, data, true)?;
                let lines = c.run(&format!("APPEND {} (\\Draft \\Seen)", folder_arg("Drafts")?), Some(&raw)).map_err(|_| Fail::Down("The mailbox didn't save the draft".into()));
                let lines = match lines { Ok(l) => l, Err(_) => return Ok(err(502, "The mailbox didn't save the draft")) };
                if crate::model::truthy(data.get("draftUid")) {
                    drop_draft(&mut c, data["draftUid"].as_i64().unwrap_or(0))?;
                }
                let text: String = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join(" ");
                let uid = regex::Regex::new(r"APPENDUID \d+ (\d+)").unwrap().captures(&text).and_then(|m| m[1].parse::<i64>().ok());
                Ok((200, json!({"ok": true, "uid": uid})))
            }
            "mailbox/move" => {
                select(&mut c, data.get("folder").and_then(Value::as_str).filter(|f| !f.is_empty()).unwrap_or("INBOX"), false)?;
                let target = data.get("to").and_then(Value::as_str).unwrap_or("").to_string();
                if !folders(&mut c)?.contains(&target) {
                    return Ok(err(400, "Unknown folder"));
                }
                if c.run(&format!("UID MOVE {} {}", data.get("uid").and_then(Value::as_i64).unwrap_or(0), folder_arg(&target)?), None).is_err() {
                    return Ok(err(502, "The mailbox refused to move it"));
                }
                audit(&format!("mail moved to {target}"));
                Ok((200, json!({"ok": true})))
            }
            _ => Ok(err(404, "Not found")),
        }
    })();
    if !route.starts_with("mailbox/folders") && !route.starts_with("mailbox/list") && route != "mailbox/attachment" {
        inbox_status(&mut c); // read, moved or replied: the count changes for everyone now
    }
    c.logout();
    if let Some(a) = attachment {
        return Err(a);
    }
    Ok(match result {
        Ok(a) => a,
        Err(Fail::Bad(m)) => err(400, &m),
        Err(Fail::Down(m) | Fail::Setup(m)) => err(502, &format!("The mailbox didn't answer ({m})")),
    })
}

/// Through the same SMTP server as every other email (smtp_send), waited for (this runs on a blocking thread).
fn send_raw(raw: &[u8], to: &[String]) -> Result<(), String> {
    let from = setting("mail_from");
    let envelope = lettre::address::Envelope::new(
        Some(from.rsplit_once('<').map_or(from.as_str(), |x| x.1.trim_end_matches('>')).trim().parse().map_err(|e| format!("{e}"))?),
        to.iter().map(|a| a.parse().map_err(|e| format!("{e}"))).collect::<Result<Vec<_>, String>>()?,
    ).map_err(|e| e.to_string())?;
    tokio::runtime::Handle::try_current().map_err(|e| e.to_string())?.block_on(crate::mail::smtp_send_raw(envelope, raw.to_vec()))
}

fn plain(status: u16, body: &Value) -> Response {
    crate::admin::json_answer(status, body)
}

/// GET/POST /admin/api/mailbox/*: signed in, the Mail tab's access, and for saves the checks every dashboard save has.
pub async fn entry(route: String, request: axum::extract::Request) -> Response {
    let headers = request.headers().clone();
    let get = request.method() == axum::http::Method::GET;
    let user = match crate::admin::current_user(&headers) {
        Ok(Some(u)) => u,
        Ok(None) => return plain(401, &json!({"error": "Sign in first"})),
        Err(e) => return plain(500, &json!({"error": e})),
    };
    let query = crate::api::parse_query(request.uri().query());
    let raw = if get { Default::default() } else {
        match axum::body::to_bytes(request.into_body(), 1_000_000).await { Ok(b) => b, Err(_) => return plain(413, &json!({"error": "Request too large"})) }
    };
    let body: Value = if raw.is_empty() { json!({}) } else { serde_json::from_slice(&raw).unwrap_or(Value::Null) };
    let username = crate::model::text_of(&user["username"]);
    {
        let conn = match crate::admin::open() { Ok(c) => c, Err(e) => return plain(500, &json!({"error": e})) };
        if !get {
            let ctype = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("");
            if !ctype.contains("application/json") {
                return plain(415, &json!({"error": "JSON only"}));
            }
            if let Some(o) = headers.get("origin").and_then(|v| v.to_str().ok()) {
                if !crate::admin_writes::origins_pub().contains(&o.trim_end_matches('/').to_string()) {
                    return plain(403, &json!({"error": "Wrong origin"}));
                }
            }
        }
        if !crate::admin::allowed(&conn, &user, get, &route, &query, &body) {
            if !get {
                let _ = crate::admin_writes::audit(&conn, &username, &format!("refused: {}", route.chars().take(200).collect::<String>()));
            }
            return plain(403, &json!({"error": "Your account can't do this"}));
        }
        if !get && !body.is_object() {
            return plain(400, &json!({"error": "Expected a JSON object"}));
        }
    }
    let data = body.as_object().cloned().unwrap_or_default();
    let r = route.clone();
    let user2 = user.clone();
    let done = tokio::task::spawn_blocking(move || answer(&user2, &r, &query, &data)).await;
    match done {
        Ok(Ok((status, v))) => {
            if !get && status < 400 {
                if let Ok(conn) = crate::admin::open() {
                    let _ = crate::admin_writes::audit(&conn, &username, &route);
                }
            }
            plain(status, &v)
        }
        Ok(Err((bytes, name))) => {
            let mut r = Response::new(axum::body::Body::from(bytes));
            let h = r.headers_mut();
            h.insert("content-type", axum::http::HeaderValue::from_static("application/octet-stream"));
            h.insert("x-content-type-options", axum::http::HeaderValue::from_static("nosniff"));
            if let Ok(v) = axum::http::HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
                h.insert("content-disposition", v);
            }
            r
        }
        Err(_) => plain(500, &json!({"error": "Server error"})),
    }
}

/// For comparing with Python (emhub answer "mailbox/..."): GETs only, as a read-only user (nothing is marked read).
pub fn test(route: &str, q: &HashMap<String, String>) -> (u16, Value) {
    let user = json!({"username": "test", "role": "read-only", "perms": "{}"}).as_object().unwrap().clone();
    match answer(&user, route, q, &Map::new()) {
        Ok(a) => a,
        Err((bytes, name)) => (200, json!({"bytes": bytes.len(), "name": name})),
    }
}

/// GET stats: the tabs' counts this user may see.
pub fn stats(conn: &rusqlite::Connection, user: &Map<String, Value>) -> Result<Value, String> {
    let e = |x: rusqlite::Error| x.to_string();
    let by_status = |kind: &str| -> Result<Map<String, Value>, String> {
        let mut st = conn.prepare("SELECT status, COUNT(*) n FROM bugs WHERE kind=?1 GROUP BY status").map_err(e)?;
        let rows = st.query_map([kind], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).map_err(e)?;
        rows.map(|r| r.map(|(k, n)| (k, json!(n))).map_err(e)).collect()
    };
    let now = crate::community::now();
    let one = |sql: &str, arg: i64| -> Result<i64, String> { conn.query_row(sql, [arg], |r| r.get(0)).map_err(e) };
    let shown = [("bugs", "bugs", Value::Object(by_status("bug")?)), ("ideas", "ideas", Value::Object(by_status("feature")?)),
                 ("activeTrips", "community", json!(one("SELECT COUNT(DISTINCT trip_key) FROM community_reports WHERE created_at>=?1", now - 45 * 60)?)),
                 ("reportsToday", "community", json!(one("SELECT COUNT(*) FROM community_reports WHERE created_at>=?1", now - 86400)?)),
                 ("submissions", "submissions", json!(conn.query_row("SELECT COUNT(*) FROM submissions WHERE status='new'", [], |r| r.get::<_, i64>(0)).map_err(e)?)),
                 ("mailUnread", "mail", json!(unread()))];
    Ok(Value::Object(shown.into_iter().filter(|(_, tab, _)| crate::admin::can(user, tab, "r")).map(|(k, _, v)| (k.to_string(), v)).collect()))
}
