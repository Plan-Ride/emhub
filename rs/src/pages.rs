//! The dashboard's mail templates, website pages, invitations, test mail and reply preview, and the public website
//! (hub.py: TEMPLATES, sample_values, SITE_PAGES, site_url, render_site, robots_txt, sitemap_xml, send_invite, and the
//! admins / templates / site / mail/test / preview routes of admin_api).

use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

use crate::admin_views::full_setting;
use crate::mail::{render, template_source};

type Answer = Result<(u16, Value), String>;

pub const TEMPLATES: [(&str, &str, &[&str]); 11] = [
    ("admin_new_bug", "New bug (to admins)", &["bug_id", "title", "description_html", "name", "email", "category", "platform", "app_version", "device", "logs_lines", "created", "dashboard_url"]),
    ("user_ack", "Report received (to reporter)", &["bug_id", "title", "description_html", "name", "platform", "app_version", "created"]),
    ("user_reply", "Admin reply (to reporter)", &["bug_id", "title", "name", "reply_html", "agent", "status_label"]),
    ("user_status", "Status changed (to reporter)", &["bug_id", "title", "name", "status_label", "created"]),
    ("user_fixed", "Fixed in a released version (to reporter)", &["bug_id", "title", "name", "version", "created"]),
    ("user_ack.sk", "Report received (to reporter, Slovak)", &["bug_id", "title", "description_html", "name", "platform", "app_version", "created"]),
    ("user_reply.sk", "Admin reply (to reporter, Slovak)", &["bug_id", "title", "name", "reply_html", "agent", "status_label"]),
    ("user_status.sk", "Status changed (to reporter, Slovak)", &["bug_id", "title", "name", "status_label", "created"]),
    ("user_fixed.sk", "Fixed in a released version (to reporter, Slovak)", &["bug_id", "title", "name", "version", "created"]),
    ("invite", "Admin invitation", &["username", "invited_by", "invite_url", "expires_hours", "dashboard_url"]),
    ("test", "Test email", &["username", "smtp", "dashboard_url"]),
];
const INVITE_HOURS: i64 = 72;

type Words = (&'static str, &'static str, &'static str);
/// name, path, (menu label, page title, description) in Slovak, then English. Slovak at /path, English at /en/path.
const SITE_PAGES: [(&str, &str, Words, Words); 6] = [
    ("home", "",
     ("Domov", "Plan&Ride: autobusy na Slovensku naživo", "Odchody naživo, vyhľadávač spojení a sledovanie autobusu so živým upozornením."),
     ("Home", "Plan&Ride: every bus in Slovakia, live", "Live departures, a journey planner and following your bus with a live notification.")),
    ("changelog", "changelog",
     ("Čo je nové", "Čo je nové v Plan&Ride", "Zmeny v každej verzii aplikácie Plan&Ride."),
     ("What's new", "What's new in Plan&Ride", "What changed in each version of Plan&Ride.")),
    ("support", "support",
     ("Podpora", "Podpora Plan&Ride", "Ako nahlásiť chybu, navrhnúť funkciu a kontakt."),
     ("Support", "Plan&Ride support", "How to report a bug, suggest a feature, and contact us.")),
    ("privacy", "privacy",
     ("Súkromie", "Zásady ochrany súkromia Plan&Ride", "Čo aplikácia Plan&Ride posiela kam a vaše práva."),
     ("Privacy", "Plan&Ride privacy policy", "What the Plan&Ride app sends where, and your rights.")),
    ("openday", "den",
     ("Deň otvorených dverí", "Plan&Ride: ďakujeme, že ste si ho vyskúšali", "Stiahnite si Plan&Ride do Androidu alebo ho otvorte na iPhone."),
     ("Open day", "Plan&Ride: thanks for trying it", "Get Plan&Ride on Android or open it on an iPhone.")),
    ("sources", "sources",
     ("Zdroje údajov", "Zdroje údajov Plan&Ride", "Otvorené údaje, ktoré Plan&Ride používa, a ich licencie."),
     ("Data sources", "Plan&Ride data sources", "The open data Plan&Ride uses, and their licences.")),
];
const FOOTER_ONLY: [&str; 2] = ["sources", "openday"];
const LANGS: [&str; 2] = ["sk", "en"];

fn public() -> String {
    std::env::var("HUB_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:8080".into()).trim_end_matches('/').to_string()
}

fn site_dir() -> String {
    std::env::var("HUB_SITE_DIR").unwrap_or_else(|_| "/opt/emhub/site".into())
}

fn page(name: &str) -> Option<&'static (&'static str, &'static str, Words, Words)> {
    SITE_PAGES.iter().find(|p| p.0 == name)
}

fn words(name: &str, lang: &str) -> Words {
    let p = page(name).unwrap();
    if lang == "en" { p.3 } else { p.2 }
}

pub fn site_url(name: &str, lang: &str) -> String {
    format!("{}{}", if lang == "en" { "/en/" } else { "/" }, page(name).map_or("", |p| p.1))
}

/// (page, lang) for a website path (hub.site_route).
pub fn site_route(path: &str) -> Option<(&'static str, &'static str)> {
    let (lang, rest) = if path == "/en" || path.starts_with("/en/") { ("en", &path[3..]) } else { ("sk", path) };
    let rest = rest.trim_matches('/');
    SITE_PAGES.iter().find(|p| p.1 == rest).map(|p| (p.0, lang))
}

pub fn robots_txt() -> String {
    ["User-agent: *", "Disallow: /admin/", "Disallow: /api/", "Disallow: /auth/", "", &format!("Sitemap: {}/sitemap.xml", public()), ""].join("\n")
}

pub fn sitemap_xml() -> String {
    let urls: String = SITE_PAGES.iter().filter(|p| p.0 != "openday")
        .flat_map(|p| LANGS.iter().map(move |l| format!("<url><loc>{}{}</loc></url>", public(), site_url(p.0, l)))).collect();
    format!(r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">{urls}</urlset>"#)
}

/// A file read as Python's read_text does (universal newlines).
fn read_text(path: &str) -> Result<String, String> {
    std::fs::read_to_string(path).map(|t| t.replace("\r\n", "\n").replace('\r', "\n")).map_err(|e| format!("{path}: {e}"))
}

fn site_default(name: &str, lang: &str) -> Result<String, String> {
    read_text(&format!("{}/{name}.{lang}.html", site_dir()))
}

fn site_source(conn: &Connection, name: &str, lang: &str) -> Result<String, String> {
    let saved: Option<String> = conn.query_row("SELECT html FROM site_pages WHERE name=?1 AND lang=?2", [name, lang], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
    saved.map_or_else(|| site_default(name, lang), Ok)
}

/// A whole page: the shared layout around the page's (edited or default) content (hub.render_site).
pub fn render_site(conn: &Connection, name: &str, lang: &str, content: Option<&str>) -> Result<String, String> {
    let (_, title, description) = words(name, lang);
    let other = if lang == "sk" { "en" } else { "sk" };
    let nav: String = SITE_PAGES.iter().filter(|p| !FOOTER_ONLY.contains(&p.0))
        .map(|p| format!(r#"<a href="{}"{}>{}</a>"#, site_url(p.0, lang), if p.0 == name { r#" aria-current="page""# } else { "" }, crate::mail::esc(words(p.0, lang).0)))
        .collect();
    let (nav_label, admin, other_word) = if lang == "sk" { ("Hlavná ponuka", "Správa", "English") } else { ("Main menu", "Admin", "Slovensky") };
    let web = full_setting(conn, "web_url");
    let web = if web.is_empty() { "https://app.par.karafa.net".to_string() } else { web };
    let content = match content { Some(c) => c.to_string(), None => site_source(conn, name, lang)? }.replace("%WEB_URL%", &crate::mail::esc(&web));
    let year = chrono::DateTime::from_timestamp(crate::community::now(), 0).unwrap_or_default().with_timezone(&chrono::Local).format("%Y").to_string();
    let p = public();
    let mut v = Map::new();
    for (k, x) in [
        ("lang", json!(lang)), ("page", json!(name)), ("title", json!(title)), ("description", json!(description)), ("nav", json!(nav)), ("nav_label", json!(nav_label)),
        ("home_url", json!(site_url("home", lang))), ("url", json!(format!("{p}{}", site_url(name, lang)))),
        ("url_sk", json!(format!("{p}{}", site_url(name, "sk")))), ("url_en", json!(format!("{p}{}", site_url(name, "en")))),
        ("lang_switch", json!(format!(r#"<a href="{}" hreflang="{other}" lang="{other}">{other_word}</a>"#, site_url(name, other)))),
        ("admin_label", json!(admin)), ("year", json!(year)), ("sources_url", json!(site_url("sources", lang))), ("sources_label", json!(words("sources", lang).0)),
        ("content", json!(content)),
    ] {
        v.insert(k.into(), x);
    }
    Ok(render(&read_text(&format!("{}/layout.html", site_dir()))?, &v))
}

fn smtp_label(conn: &Connection) -> String {
    format!("{}:{} ({})", full_setting(conn, "smtp_host"), full_setting(conn, "smtp_port"), full_setting(conn, "smtp_security"))
}

fn username(user: &Map<String, Value>) -> String {
    user.get("username").and_then(Value::as_str).unwrap_or("").to_string()
}

/// Realistic values for template previews and the test email (hub.sample_values).
fn sample_values(conn: &Connection, name: &str, user: &Map<String, Value>) -> Map<String, Value> {
    let bug = json!({"id": 42, "title": "QR code doesn't refresh after the phone wakes up", "description": "Every morning the code stays old until I reopen the app.\n\nPixel 8, Android 16.",
        "name": "Jana", "email": "jana@example.com", "status": "in_progress", "category": "ticket", "platform": "android",
        "app_version": "2.1.0", "device": "Google Pixel 8, Android 16", "logs": "a\nb\nc", "created_at": crate::community::now(),
        "lang": if name.ends_with(".sk") { "sk" } else { "en" }});
    let me = username(user);
    let mut v = crate::mail::bug_values(bug.as_object().unwrap(), &[
        ("reply_html", json!(crate::mail::paragraphs("Thanks, Jana. A fix is in version 2.1.1.\n\nDoes it also happen on Wi-Fi?"))),
        ("agent", json!(me)), ("version", json!("2.1.1"))]);
    for (k, x) in [("username", json!(if name == "invite" { "newadmin".to_string() } else { me.clone() })), ("invited_by", json!(me)),
                   ("invite_url", json!(format!("{}/invite?token=example", public()))), ("expires_hours", json!(INVITE_HOURS)), ("smtp", json!(smtp_label(conn)))] {
        v.insert(k.into(), x);
    }
    v
}

/// One mail sent before answering (mail/test, invitations). Tests (HUB_TEST_DB) record it in `follow` instead.
fn send_and_wait(to: &str, subject: &str, html: &str, reply_to: &str, follow: &mut Vec<Value>) -> Result<(), String> {
    if std::env::var("HUB_TEST_DB").is_ok() {
        follow.push(json!({"sent": [to, subject, html, reply_to]}));
        return Ok(());
    }
    // saves run on a blocking thread (spawn_blocking), where waiting on the runtime is allowed
    tokio::runtime::Handle::try_current().map_err(|e| e.to_string())?.block_on(crate::mail::send_now(to, subject, html, reply_to))
}

/// GET templates, templates/<name>, site, site/<name>/<lang>; None: not one of them.
pub fn view(conn: &Connection, route: &str) -> Option<Result<Value, String>> {
    let parts: Vec<&str> = route.split('/').collect();
    let e = |x: rusqlite::Error| x.to_string();
    Some((|| -> Result<Value, String> {
        match parts.as_slice() {
            ["templates"] => {
                let edited = crate::admin::rows(conn, "SELECT name, updated_at, updated_by FROM email_templates", &[])?;
                let find = |n: &str| edited.iter().find(|r| r["name"].as_str() == Some(n));
                Ok(json!(TEMPLATES.iter().map(|(n, label, ph)| {
                    let row = find(n);
                    json!({"name": n, "label": label, "placeholders": ph, "custom": row.is_some(),
                           "updated_at": row.map_or(Value::Null, |r| r["updated_at"].clone()), "updated_by": row.map_or(Value::Null, |r| r["updated_by"].clone())})
                }).collect::<Vec<_>>()))
            }
            ["templates", name] if TEMPLATES.iter().any(|t| t.0 == *name) => {
                Ok(json!({"name": name, "html": template_source(conn, name)?, "default": crate::mail::default_template(name)?}))
            }
            ["site"] => {
                let edited = crate::admin::rows(conn, "SELECT name, lang, updated_at, updated_by FROM site_pages", &[])?;
                let mut out = Vec::new();
                for p in SITE_PAGES.iter() {
                    for lang in LANGS {
                        let row = edited.iter().find(|r| r["name"].as_str() == Some(p.0) && r["lang"].as_str() == Some(lang));
                        out.push(json!({"name": p.0, "lang": lang, "label": words(p.0, lang).0, "url": site_url(p.0, lang), "custom": row.is_some(),
                                        "updated_at": row.map_or(Value::Null, |r| r["updated_at"].clone()), "updated_by": row.map_or(Value::Null, |r| r["updated_by"].clone())}));
                    }
                }
                Ok(json!(out))
            }
            ["site", name, lang] if page(name).is_some() && LANGS.contains(lang) => {
                let _ = e;
                Ok(json!({"name": name, "lang": lang, "html": site_source(conn, name, lang)?, "default": site_default(name, lang)?}))
            }
            _ => Err(String::new()),
        }
    })())
    .filter(|r| !matches!(r, Err(e) if e.is_empty()))
}

fn admin_action(route: &str) -> Option<(i64, &str)> {
    let p: Vec<&str> = route.split('/').collect();
    match p.as_slice() {
        ["admins", id, action] if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && ["resend", "access", "remove"].contains(action) => Some((id.parse().ok()?, action)),
        _ => None,
    }
}

pub fn is_mine(route: &str) -> bool {
    let p: Vec<&str> = route.split('/').collect();
    matches!(route, "admins" | "mail/test" | "preview")
        || admin_action(route).is_some()
        || matches!(p.as_slice(), ["templates", n, a] if TEMPLATES.iter().any(|t| t.0 == *n) && ["preview", "save", "reset"].contains(a))
        || matches!(p.as_slice(), ["site", n, l, a] if page(n).is_some() && LANGS.contains(l) && ["preview", "save", "reset"].contains(a))
}

/// str(value) as Python prints it, for what is saved as text.
fn py_str(v: Option<&Value>) -> String {
    match v {
        None => String::new(),
        Some(Value::Null) => "None".into(),
        Some(Value::Bool(b)) => (if *b { "True" } else { "False" }).into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

/// hub.clean_access(data): the role and its perms from a form.
fn access_from(data: &Map<String, Value>) -> Result<(String, String), String> {
    let role = data.get("role").and_then(Value::as_str).unwrap_or("\0");
    let perms = match data.get("perms") {
        Some(p) if crate::model::truthy(Some(p)) => p.clone(),
        _ => json!({}),
    };
    match (&perms, role) {
        (_, r) if r != "custom" => crate::admin_writes::clean_access_pub(r, &Map::new()),
        (Value::Object(m), _) => crate::admin_writes::clean_access_pub(role, m),
        _ => Err(format!("Access looks like bugs:rw, with tabs from: {}", crate::admin::TABS.join(", "))),
    }
}

/// New one-time link (older ones stop working): (link, the mail's error or None) (Handler.send_invite).
fn send_invite(conn: &Connection, invited: &Map<String, Value>, inviter: &Map<String, Value>, follow: &mut Vec<Value>) -> Result<(String, Value), String> {
    static TESTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let token = if std::env::var("HUB_TEST_DB").is_ok() {
        format!("test-token-{}", TESTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    } else {
        crate::shares::token(32)
    };
    let id = invited["id"].as_i64().unwrap_or(0);
    let hash = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(token.as_bytes()));
    conn.execute("DELETE FROM invites WHERE user_id=?1", [id]).map_err(|e| e.to_string())?;
    conn.execute("INSERT INTO invites(token_hash, user_id, expires_at) VALUES (?1,?2,?3)", rusqlite::params![hash, id, crate::community::now() + INVITE_HOURS * 3600])
        .map_err(|e| e.to_string())?;
    let link = format!("{}/invite?token={token}", public());
    let mut v = Map::new();
    for (k, x) in [("username", invited["username"].clone()), ("invited_by", json!(username(inviter))), ("invite_url", json!(link)),
                   ("expires_hours", json!(INVITE_HOURS)), ("dashboard_url", json!(format!("{}/dashboard", public())))] {
        v.insert(k.into(), x);
    }
    let inviter_mail = inviter.get("email").and_then(Value::as_str).unwrap_or("");
    let reply_to = if inviter_mail.is_empty() { full_setting(conn, "mail_reply_to") } else { inviter_mail.to_string() };
    let to = invited.get("email").and_then(Value::as_str).unwrap_or("");
    let sent = send_and_wait(to, "You're invited to emhub", &render(&template_source(conn, "invite")?, &v), &reply_to, follow);
    Ok((link, sent.err().map_or(Value::Null, Value::String)))
}

fn user_row(conn: &Connection, id: i64) -> Result<Option<Map<String, Value>>, String> {
    crate::admin::rows(conn, "SELECT * FROM users WHERE id=?1", &[&id]).map(|r| r.into_iter().next())
}

/// The saves of this module; None: not one of them.
pub fn save(conn: &Connection, user: &Map<String, Value>, route: &str, raw: &[u8], follow: &mut Vec<Value>) -> Option<Answer> {
    if !is_mine(route) {
        return None;
    }
    let e = |x: rusqlite::Error| x.to_string();
    let me = username(user);
    let my_id = user.get("id").and_then(Value::as_i64).unwrap_or(0);
    let parts: Vec<&str> = route.split('/').collect();
    Some((|| -> Answer {
        if route == "admins" {
            let data = crate::writes::body(raw, 1_000_000)?;
            let name = crate::admin_writes::clean_pub(data.get("username"), 60);
            let email = crate::admin_writes::clean_pub(data.get("email"), 200);
            let name_ok = (3..=60).contains(&name.chars().count()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
            if !name_ok {
                return Ok((400, json!({"error": "Username: 3 to 60 letters, digits, dots, dashes or underscores"})));
            }
            if !crate::bugs::email_ok_pub(&email) {
                return Ok((400, json!({"error": "Enter the email address the invitation goes to"})));
            }
            let (role, perms) = access_from(&data)?;
            // "!" can never match a password: the account works only after the invite is accepted.
            let added = conn.execute("INSERT INTO users(username, password_hash, email, created_at, role, perms) VALUES (?1,?2,?3,?4,?5,?6)",
                                     rusqlite::params![name, "!", email, crate::community::now(), role, perms]);
            match added {
                Err(rusqlite::Error::SqliteFailure(f, _)) if f.code == rusqlite::ErrorCode::ConstraintViolation => return Ok((400, json!({"error": "That username is taken"}))),
                other => other.map_err(e)?,
            };
            let invited = user_row(conn, conn.last_insert_rowid())?.ok_or("lost the new user")?;
            let (link, failed) = send_invite(conn, &invited, user, follow)?;
            return Ok((201, json!({"ok": true, "link": link, "mailError": failed})));
        }
        if let Some((id, action)) = admin_action(route) {
            let Some(target) = user_row(conn, id)? else { return Ok((404, json!({"error": "No such admin"}))) };
            match action {
                "resend" => {
                    if target.get("password_hash").and_then(Value::as_str) != Some("!") {
                        return Ok((400, json!({"error": "This admin has already set a password"})));
                    }
                    let (link, failed) = send_invite(conn, &target, user, follow)?;
                    return Ok((200, json!({"ok": true, "link": link, "mailError": failed})));
                }
                "access" => {
                    if id == my_id {
                        return Ok((400, json!({"error": "Another admin has to change your own access"})));
                    }
                    let (role, perms) = access_from(&crate::writes::body(raw, 1_000_000)?)?;
                    // Asked again in the one statement: two admins demoting each other can't both win.
                    let done = conn.execute("UPDATE users SET role=?1, perms=?2 WHERE id=?3 AND (SELECT role FROM users WHERE id=?4)='admin'", rusqlite::params![role, perms, id, my_id]).map_err(e)?;
                    if done == 0 {
                        return Ok((403, json!({"error": "Your account can't do this"})));
                    }
                }
                _ => {
                    if id == my_id {
                        return Ok((400, json!({"error": "You can't remove yourself"})));
                    }
                    let active: i64 = conn.query_row("SELECT COUNT(*) FROM users WHERE role='admin' AND password_hash<>'!' AND id<>?1", [id], |r| r.get(0)).map_err(e)?;
                    if active == 0 {
                        return Ok((400, json!({"error": "At least one admin with a password must stay"})));
                    }
                    if conn.execute("DELETE FROM users WHERE id=?1 AND (SELECT role FROM users WHERE id=?2)='admin'", [id, my_id]).map_err(e)? == 0 {
                        return Ok((403, json!({"error": "Your account can't do this"})));
                    }
                }
            }
            // the map's socket is Python's: it closes theirs, and the dashboard reconnects and is checked again
            follow.push(json!({"path": "/internal/reload", "kind": "kick", "user": id}));
            return Ok((200, json!({"ok": true})));
        }
        if route == "mail/test" {
            let own = user.get("email").and_then(Value::as_str).unwrap_or("");
            let to = if own.is_empty() { full_setting(conn, "admin_email") } else { own.to_string() };
            if to.is_empty() {
                return Ok((400, json!({"error": "Add your email address first"})));
            }
            let html = render(&template_source(conn, "test")?, &sample_values(conn, "test", user));
            return Ok(match send_and_wait(&to, "emhub test email", &html, "", follow) {
                Ok(()) => (200, json!({"ok": true, "to": to})),
                Err(err) => (502, json!({"error": format!("Sending failed: {err}")})),
            });
        }
        if route == "preview" {
            let data = crate::writes::body(raw, 1_000_000)?;
            let id = match data.get("bugId") {
                Some(v) if crate::model::truthy(Some(v)) => match v {
                    Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
                    Value::String(s) => s.trim().parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: '{s}'"))?,
                    Value::Bool(_) => 1,
                    _ => return Err("int() argument must be a string, a bytes-like object or a real number".into()),
                },
                _ => 0,
            };
            let Some(bug) = crate::admin::rows(conn, "SELECT * FROM bugs WHERE id=?1", &[&id])?.into_iter().next() else {
                return Ok((404, json!({"error": "No such bug"})));
            };
            let body = data.get("body").and_then(Value::as_str).unwrap_or("");
            let values = crate::mail::bug_values(&bug, &[("reply_html", json!(crate::mail::paragraphs(body))), ("agent", json!(me))]);
            let name = crate::mail::user_template("user_reply", &values);
            return Ok((200, json!({"html": render(&template_source(conn, &name)?, &values)})));
        }
        let action = *parts.last().unwrap();
        let html = || -> Result<Value, String> { Ok(crate::writes::body(raw, 400_000)?.get("html").cloned().unwrap_or(json!(""))) };
        if parts[0] == "templates" {
            let name = parts[1];
            return Ok(match action {
                "preview" => {
                    // null: the saved template (Python's source=None); not text: Python fails (500)
                    let source = match html()? {
                        Value::Null => template_source(conn, name)?,
                        Value::String(s) => s,
                        _ => return Ok((500, json!({"error": "Server error"}))),
                    };
                    (200, json!({"html": render(&source, &sample_values(conn, name, user))}))
                }
                "save" => {
                    let source = py_str(Some(&html()?));
                    if source.trim().is_empty() {
                        return Ok((400, json!({"error": "The template is empty"})));
                    }
                    conn.execute("INSERT INTO email_templates(name, html, updated_at, updated_by) VALUES (?1,?2,?3,?4)
                                  ON CONFLICT(name) DO UPDATE SET html=excluded.html, updated_at=excluded.updated_at, updated_by=excluded.updated_by",
                                 rusqlite::params![name, source, crate::community::now(), me]).map_err(e)?;
                    (200, json!({"ok": true}))
                }
                _ => {
                    conn.execute("DELETE FROM email_templates WHERE name=?1", [name]).map_err(e)?;
                    (200, json!({"ok": true}))
                }
            });
        }
        let (name, lang) = (parts[1], parts[2]);
        Ok(match action {
            "preview" => (200, json!({"html": render_site(conn, name, lang, Some(&py_str(Some(&html()?))))?})),
            "save" => {
                let source = py_str(Some(&html()?));
                if source.trim().is_empty() {
                    return Ok((400, json!({"error": "The page is empty"})));
                }
                conn.execute("INSERT INTO site_pages(name, lang, html, updated_at, updated_by) VALUES (?1,?2,?3,?4,?5)
                              ON CONFLICT(name, lang) DO UPDATE SET html=excluded.html, updated_at=excluded.updated_at, updated_by=excluded.updated_by",
                             rusqlite::params![name, lang, source, crate::community::now(), me]).map_err(e)?;
                (200, json!({"ok": true}))
            }
            _ => {
                conn.execute("DELETE FROM site_pages WHERE name=?1 AND lang=?2", [name, lang]).map_err(e)?;
                (200, json!({"ok": true}))
            }
        })
    })())
}

/// GET of the public website: the pages (not the open day one, which counts its QR scans in Python), robots.txt and
/// sitemap.xml. (content type, body); None: not one of them.
pub fn public_page(path: &str) -> Option<Result<(&'static str, String), String>> {
    match path {
        "/robots.txt" => Some(Ok(("text/plain", robots_txt()))),
        "/sitemap.xml" => Some(Ok(("application/xml", sitemap_xml()))),
        _ => {
            let (name, lang) = site_route(path).filter(|p| p.0 != "openday")?;
            Some(crate::admin::open().and_then(|conn| render_site(&conn, name, lang, None)).map(|h| ("text/html", h)))
        }
    }
}
