//! Mail (hub.py: render_template, template_source, user_template, user_subject, bug_values, paragraphs,
//! html_to_text, send_mail_now, smtp_send, mail_worker): the same templates (emails/*.html, or the dashboard's edited
//! ones in email_templates), values and subjects; SMTP with the dashboard's settings; a queue that records each
//! message's result in bug_messages.mail_status as Python's worker does.

use crate::admin_views::full_setting;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

const STATUS_SK: [(&str, &str); 6] = [("new", "nové"), ("triaged", "posúdené"), ("in_progress", "rieši sa"),
    ("awaiting_release", "opravené, čaká na aktualizáciu"), ("resolved", "vyriešené"), ("closed", "uzavreté")];

fn templates_dir() -> String {
    std::env::var("HUB_EMAILS_DIR").unwrap_or_else(|_| "/opt/emhub/emails".into())
}

pub fn esc(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#x27;")
}

/// str(value) as Python writes it (None as "None", True as "True").
fn py_str(v: &Value) -> String {
    crate::model::text_of(v)
}

pub fn default_template(name: &str) -> Result<String, String> {
    // read as Python's read_text does: universal newlines
    std::fs::read_to_string(format!("{}/{name}.html", templates_dir())).map(|t| t.replace("\r\n", "\n").replace('\r', "\n")).map_err(|e| format!("{name}: {e}"))
}

pub fn template_source(conn: &Connection, name: &str) -> Result<String, String> {
    let saved: Option<String> = conn.query_row("SELECT html FROM email_templates WHERE name=?1", [name], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
    match saved {
        Some(s) => Ok(s),
        None => default_template(name),
    }
}

/// {{name}} placeholders HTML-escaped, {{{name}}} inserted as they are (hub.render_template).
pub fn render(source: &str, values: &Map<String, Value>) -> String {
    static RE: OnceLock<(regex::Regex, regex::Regex)> = OnceLock::new();
    let (raw, escaped) = RE.get_or_init(|| (regex::Regex::new(r"\{\{\{(\w+)\}\}\}").unwrap(), regex::Regex::new(r"\{\{(\w+)\}\}").unwrap()));
    let get = |k: &str| values.get(k).map(py_str).unwrap_or_default();
    let once = raw.replace_all(source, |c: &regex::Captures| get(&c[1]));
    escaped.replace_all(&once, |c: &regex::Captures| esc(&get(&c[1]))).into_owned()
}

fn is_sk(bug: &Map<String, Value>) -> bool {
    bug.get("lang").and_then(Value::as_str) != Some("en")
}

/// user_ack.sk for Slovak reporters, user_ack for English ones (hub.user_template).
pub fn user_template(name: &str, bug: &Map<String, Value>) -> String {
    if is_sk(bug) { format!("{name}.sk") } else { name.to_string() }
}

fn status_label(bug: &Map<String, Value>) -> String {
    let status = bug.get("status").and_then(Value::as_str).unwrap_or("");
    if is_sk(bug) {
        STATUS_SK.iter().find(|s| s.0 == status).map_or(status.to_string(), |s| s.1.to_string())
    } else {
        status.replace('_', " ")
    }
}

pub fn subject(kind: &str, bug: &Map<String, Value>, version: &str) -> String {
    let code = format!("EM-{:04}", bug.get("id").and_then(Value::as_i64).unwrap_or(0));
    let sk = is_sk(bug);
    match kind {
        "ack" => format!("[{code}] {}", if sk { "Vaše hlásenie sme dostali" } else { "We got your report" }),
        "reply" => format!("Re: [{code}] {}", bug.get("title").and_then(Value::as_str).unwrap_or("")),
        "status" => format!("[{code}] {}", if sk { format!("Stav: {}", status_label(bug)) } else { format!("Status: {}", bug.get("status").and_then(Value::as_str).unwrap_or("").replace('_', " ")) }),
        _ => format!("[{code}] {}", if sk { format!("Opravené vo verzii {version}") } else { format!("Fixed in version {version}") }),
    }
}

/// Python's str.splitlines(): how many lines.
fn line_count(text: &str) -> usize {
    let breaks = ['\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}'];
    let (mut n, mut chars) = (0, text.chars().peekable());
    let mut in_line = false;
    while let Some(c) = chars.next() {
        if breaks.contains(&c) {
            n += 1;
            in_line = false;
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
        } else {
            in_line = true;
        }
    }
    n + usize::from(in_line)
}

/// Plain text from a user or admin as safe HTML paragraphs (hub.paragraphs).
pub fn paragraphs(text: &str) -> String {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\n\s*\n").unwrap());
    re.split(text).map(str::trim).filter(|b| !b.is_empty())
        .map(|b| format!("<p style=\"margin:0 0 14px 0;\">{}</p>", esc(b).replace('\n', "<br>"))).collect()
}

/// A report's values for its mails (hub.bug_values).
pub fn bug_values(bug: &Map<String, Value>, extra: &[(&str, Value)]) -> Map<String, Value> {
    let mut v = bug.clone();
    let sk = is_sk(bug);
    let id = bug.get("id").and_then(Value::as_i64).unwrap_or(0);
    let name = bug.get("name").and_then(Value::as_str).unwrap_or("");
    let created = bug.get("created_at").and_then(Value::as_i64).unwrap_or(0);
    let local = chrono::DateTime::from_timestamp(created, 0).unwrap_or_default().with_timezone(&chrono::Local);
    let public = std::env::var("HUB_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:8080".into()).trim_end_matches('/').to_string();
    v.insert("bug_id".into(), json!(format!("EM-{id:04}")));
    v.insert("name".into(), json!(if !name.is_empty() { name } else if sk { "" } else { "there" }));
    v.insert("created".into(), json!(local.format("%d.%m.%Y %H:%M").to_string()));
    v.insert("status_label".into(), json!(status_label(bug)));
    v.insert("dashboard_url".into(), json!(format!("{public}/dashboard#bug/{id}")));
    v.insert("logs_lines".into(), json!(line_count(bug.get("logs").and_then(Value::as_str).unwrap_or(""))));
    v.insert("description_html".into(), json!(paragraphs(bug.get("description").and_then(Value::as_str).unwrap_or(""))));
    for (k, x) in extra {
        v.insert(k.to_string(), x.clone());
    }
    v
}

/// The plain-text part (hub.html_to_text).
pub fn html_to_text(markup: &str) -> String {
    static RE: OnceLock<[regex::Regex; 5]> = OnceLock::new();
    let [head, style, breaks, tags, blank] = RE.get_or_init(|| [
        regex::Regex::new(r"(?is)<head\b.*?</head>").unwrap(),
        regex::Regex::new(r"(?is)<style\b.*?</style>").unwrap(),
        regex::Regex::new(r"(?i)<br\s*/?>|</p>|</tr>|</h\d>|</div>").unwrap(),
        regex::Regex::new(r"<[^>]+>").unwrap(),
        regex::Regex::new(r"\n\s*\n\s*\n+").unwrap(),
    ]);
    let m = head.replace_all(markup, "");
    let m = style.replace_all(&m, "");
    let m = breaks.replace_all(&m, "\n");
    let text = html_escape::decode_html_entities(&tags.replace_all(&m, "")).into_owned();
    let joined: Vec<&str> = splitlines(&text).into_iter().map(str::trim).collect();
    blank.replace_all(&joined.join("\n"), "\n\n").trim().to_string()
}

/// One mail now (hub.send_mail_now + smtp_send). Err: what went wrong, as the mail_status says it.
pub async fn send_now(to: &str, subject: &str, html: &str, reply_to: &str) -> Result<(), String> {
    use lettre::message::{header::ContentType, MultiPart, SinglePart};
    use lettre::Message;
    let from = crate::admin::open().map(|c| full_setting(&c, "mail_from"))?;
    let mut builder = Message::builder().from(from.parse().map_err(|e| format!("{e}"))?).subject(subject)
        .message_id(Some(format!("<{}.{}@karafa.network>", crate::community::now(), crate::shares::token(9))));
    for addr in to.split(',').map(str::trim).filter(|a| !a.is_empty()) {
        builder = builder.to(addr.parse().map_err(|e| format!("{e}"))?);
    }
    if !reply_to.is_empty() {
        builder = builder.reply_to(reply_to.split(',').next().unwrap_or("").trim().parse().map_err(|e| format!("{e}"))?);
    }
    let message = builder
        .multipart(MultiPart::alternative()
            .singlepart(SinglePart::builder().header(ContentType::TEXT_PLAIN).body(html_to_text(html)))
            .singlepart(SinglePart::builder().header(ContentType::TEXT_HTML).body(html.to_string())))
        .map_err(|e| e.to_string())?;
    smtp_send(message).await
}

/// A whole message out through the SMTP server in Settings (hub.smtp_send).
pub async fn smtp_send(message: lettre::Message) -> Result<(), String> {
    use lettre::AsyncTransport;
    transport()?.send(message).await.map(|_| ()).map_err(|e| e.to_string())
}

/// A message already written (the Mail tab's) out the same way, to these recipients.
pub async fn smtp_send_raw(envelope: lettre::address::Envelope, raw: Vec<u8>) -> Result<(), String> {
    use lettre::AsyncTransport;
    transport()?.send_raw(&envelope, &raw).await.map(|_| ()).map_err(|e| e.to_string())
}

/// HUB_STAGING=1: the staging copy (its database a copy of production's), which never sends mail or reads the mailbox.
pub fn staging() -> bool {
    std::env::var("HUB_STAGING").is_ok_and(|v| v == "1")
}

fn transport() -> Result<lettre::AsyncSmtpTransport<lettre::Tokio1Executor>, String> {
    use lettre::{AsyncSmtpTransport, Tokio1Executor};
    if staging() {
        return Err("staging: mail is off".into());
    }
    let settings: std::collections::HashMap<&str, String> = {
        let conn = crate::admin::open()?;
        ["smtp_host", "smtp_security", "smtp_port", "smtp_user", "smtp_pass"].into_iter().map(|k| (k, full_setting(&conn, k))).collect()
    };
    let s = |k: &str| settings[k].clone();
    let (host, security) = (s("smtp_host"), s("smtp_security"));
    let port: u16 = s("smtp_port").parse().unwrap_or(25);
    let mut transport = match security.as_str() {
        "ssl" => AsyncSmtpTransport::<Tokio1Executor>::relay(&host).map_err(|e| e.to_string())?,
        "starttls" => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&host).map_err(|e| e.to_string())?,
        _ => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&host),
    }
    .port(port)
    .timeout(Some(std::time::Duration::from_secs(20)));
    let user = s("smtp_user");
    if !user.is_empty() {
        transport = transport.credentials(lettre::transport::smtp::authentication::Credentials::new(user, s("smtp_pass")));
    }
    Ok(transport.build())
}

type Queued = (String, String, String, Option<i64>, String);

static WAITING: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Mails waiting to be sent.
pub fn queued() -> usize {
    WAITING.load(std::sync::atomic::Ordering::SeqCst)
}

fn queue() -> &'static tokio::sync::mpsc::UnboundedSender<Queued> {
    static Q: OnceLock<tokio::sync::mpsc::UnboundedSender<Queued>> = OnceLock::new();
    Q.get_or_init(|| {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Queued>();
        tokio::spawn(async move {
            while let Some((to, subject, html, message_id, reply_to)) = rx.recv().await {
                let sent = send_now(&to, &subject, &html, &reply_to).await;
                WAITING.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                let status = match sent {
                    Ok(()) => "sent".to_string(),
                    Err(e) => {
                        eprintln!("[emhub-rs] mail to {to} failed: {e}");
                        format!("failed: {e}").chars().take(300).collect()
                    }
                };
                if let Some(id) = message_id {
                    let _ = crate::admin::open().and_then(|c| c.execute("UPDATE bug_messages SET mail_status=?1 WHERE id=?2", rusqlite::params![status, id]).map_err(|e| e.to_string()));
                }
            }
        });
        tx
    })
}

/// Sends in the background; the result lands in bug_messages.mail_status when message_id is given (hub.queue_mail).
pub fn queue_mail(to: &str, subject: &str, html: &str, message_id: Option<i64>, reply_to: &str) {
    if !to.is_empty() {
        WAITING.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = queue().send((to.into(), subject.into(), html.into(), message_id, reply_to.into()));
    }
}

/// queue_mail, or in tests (HUB_TEST_DB) the mail recorded in `follow`.
pub fn queue_or_record(to: &str, subject: &str, html: &str, message_id: Option<i64>, reply_to: &str, follow: &mut Vec<Value>) {
    if std::env::var("HUB_TEST_DB").is_ok() {
        if !to.is_empty() {
            follow.push(json!({"queued": [to, subject, html, message_id, reply_to]}));
        }
        return;
    }
    queue_mail(to, subject, html, message_id, reply_to);
}

/// What a mail would be: (to, subject, html, reply to). The mails of reports, as Python's functions make them.
pub fn bug_mail(conn: &Connection, kind: &str, request: &Value) -> Result<Vec<(String, String, String, Option<i64>, String)>, String> {
    let row = |sql: &str, id: i64| crate::admin::rows(conn, sql, &[&id]).map(|r| r.into_iter().next());
    let mut out = Vec::new();
    match kind {
        "bug-created" => {
            let Some(bug) = row("SELECT * FROM bugs WHERE id=?1", request["id"].as_i64().unwrap_or(0))? else { return Ok(out) };
            let feature = bug.get("kind").and_then(Value::as_str) == Some("feature");
            let code = format!("EM-{:04}", bug["id"].as_i64().unwrap_or(0));
            let to = staff_mail(conn, if feature { "ideas" } else { "bugs" })?;
            let title = bug.get("title").and_then(Value::as_str).unwrap_or("");
            out.push((to, format!("[{code}] {}: {title}", if feature { "New suggestion" } else { "New bug" }),
                      render(&template_source(conn, "admin_new_bug")?, &bug_values(&bug, &[])), None, String::new()));
            let email = bug.get("email").and_then(Value::as_str).unwrap_or("").to_string();
            if !email.is_empty() {
                out.push((email, subject("ack", &bug, ""), render(&template_source(conn, &user_template("user_ack", &bug))?, &bug_values(&bug, &[])), None, full_setting(conn, "mail_reply_to")));
            }
        }
        "bug-reply" | "bug-status" => {
            let mid = request["message"].as_i64().unwrap_or(0);
            let Some(m) = row("SELECT * FROM bug_messages WHERE id=?1", mid)? else { return Ok(out) };
            let Some(bug) = row("SELECT * FROM bugs WHERE id=?1", m["bug_id"].as_i64().unwrap_or(0))? else { return Ok(out) };
            let email = bug.get("email").and_then(Value::as_str).unwrap_or("").to_string();
            if email.is_empty() {
                return Ok(out);
            }
            if kind == "bug-reply" {
                let values = bug_values(&bug, &[("reply_html", json!(paragraphs(m.get("body").and_then(Value::as_str).unwrap_or("")))), ("agent", request["agent"].clone())]);
                let reply_to = full_setting(conn, "mail_reply_to");
                let reply_to = if reply_to.is_empty() { request["agentEmail"].as_str().unwrap_or("").to_string() } else { reply_to };
                out.push((email, subject("reply", &bug, ""), render(&template_source(conn, &user_template("user_reply", &bug))?, &values), Some(mid), reply_to));
            } else {
                out.push((email, subject("status", &bug, ""), render(&template_source(conn, &user_template("user_status", &bug))?, &bug_values(&bug, &[])), Some(mid), full_setting(conn, "mail_reply_to")));
            }
        }
        _ => {}
    }
    Ok(out)
}

/// A report's mails (bug-created / bug-reply / bug-status), made and queued here: what Python's functions did.
pub fn send_bug_mails(request: &Value) {
    let kind = request["kind"].as_str().unwrap_or("");
    match crate::admin::open().and_then(|conn| bug_mail(&conn, kind, request)) {
        Ok(mails) => mails.into_iter().for_each(|(to, subject, html, mid, reply_to)| queue_mail(&to, &subject, &html, mid, &reply_to)),
        Err(e) => eprintln!("[emhub-rs] {kind} mails: {e}"),
    }
}

#[test]
fn display_name_with_ampersand() {
    assert!("Plan&Ride <par@example.com>".parse::<lettre::message::Mailbox>().is_ok());
}

/// Who hears about new things in a tab: Settings' address, else everyone who may change that tab (hub.staff_mail).
pub fn staff_mail(conn: &Connection, tab: &str) -> Result<String, String> {
    let set = full_setting(conn, "admin_email");
    if !set.is_empty() {
        return Ok(set);
    }
    let users = crate::admin::rows(conn, "SELECT email, role, perms FROM users WHERE email<>''", &[])?;
    Ok(users.into_iter().filter(|u| crate::admin::can(u, tab, "w")).map(|u| u["email"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>().join(","))
}

/// Python's str.splitlines()
pub fn splitlines(text: &str) -> Vec<&str> {
    let breaks = ['\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}', '\u{2029}'];
    let mut out = Vec::new();
    let (mut start, mut chars) = (0, text.char_indices().peekable());
    while let Some((i, c)) = chars.next() {
        if breaks.contains(&c) {
            out.push(&text[start..i]);
            let mut end = i + c.len_utf8();
            if c == '\r' && chars.peek().map(|x| x.1) == Some('\n') {
                chars.next();
                end += 1;
            }
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// For comparing with Python (emhub answer "mail"): a report's mails as they would go out, text part included.
pub fn answer(q: &std::collections::HashMap<String, String>) -> Result<(u16, Value), String> {
    let conn = crate::admin::open()?;
    let request: Value = serde_json::from_str(q.get("request").map(String::as_str).unwrap_or("{}")).map_err(|e| e.to_string())?;
    let mails = bug_mail(&conn, request["kind"].as_str().unwrap_or(""), &request)?;
    Ok((200, json!(mails.into_iter().map(|(to, subject, html, mid, reply)| json!([to, subject, html, html_to_text(&html), mid, reply])).collect::<Vec<_>>())))
}
