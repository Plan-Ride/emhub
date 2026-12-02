//! More of the dashboard's read-only views (hub.py: admin_bug's GETs, community/trips, community/reports,
//! community/stats (rider_stats), admins, settings). From hub.db, as Python's handlers.

use crate::admin::{rows, setting};
use crate::community::now;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// (key, env var, default, secret) of every setting (hub.SETTINGS, in its order).
pub const SETTINGS: [(&str, &str, &str, bool); 20] = [
    ("admin_email", "HUB_ADMIN_EMAIL", "", false),
    ("mail_from", "HUB_MAIL_FROM", "Plan&Ride <noreply@karafa.network>", false),
    ("mail_reply_to", "HUB_MAIL_REPLY_TO", "", false),
    ("smtp_host", "HUB_SMTP_HOST", "localhost", false),
    ("smtp_port", "HUB_SMTP_PORT", "25", false),
    ("smtp_user", "HUB_SMTP_USER", "", false),
    ("smtp_pass", "HUB_SMTP_PASS", "", true),
    ("smtp_security", "HUB_SMTP_SECURITY", "none", false),
    ("imap_host", "HUB_IMAP_HOST", "127.0.0.1", false),
    ("imap_port", "HUB_IMAP_PORT", "1143", false),
    ("imap_user", "HUB_IMAP_USER", "", false),
    ("imap_pass", "HUB_IMAP_PASS", "", true),
    ("imap_security", "HUB_IMAP_SECURITY", "starttls", false),
    ("oidc_issuer", "HUB_OIDC_ISSUER", "", false),
    ("oidc_client_id", "HUB_OIDC_CLIENT_ID", "", false),
    ("oidc_client_secret", "HUB_OIDC_CLIENT_SECRET", "", true),
    ("oidc_label", "HUB_OIDC_LABEL", "Authentik", false),
    ("oidc_role_map", "HUB_OIDC_ROLE_MAP", "", false),
    ("gtfs_feeds", "HUB_GTFS_FEEDS", DEFAULT_FEEDS, false),
    // 2.13: school holidays besides July and August, one range a line ("2026-12-23 2027-01-07"), for the usual delay
    ("school_holidays", "HUB_SCHOOL_HOLIDAYS", "", false),
];
/// timetable.DEFAULT_FEEDS
pub const DEFAULT_FEEDS: &str = "sad-zvolen-as,sad-lucenec-as,sad-zilina-as,sad-trencin-as,sad-prievidza-as,sad-poprad-as,sad-presov-sk,sad-humenne-as,sad-dunajska-streda-as,arriva-liorbus-as,arriva-michalovce-as,arriva-nitra-as,arriva-nove-zamky-as,arriva-trnava-as,eurobus-as,ids-bk_regional,dpmp,slovak-lines-express-as,regiojet-as,a-express-sro,cestovna-kancelaria-daka,zsr,dpb,mhd-pezinok,mhd-malacky,mhd-topolcany";
const WEB_URL: (&str, &str, &str, bool) = ("web_url", "HUB_WEB_URL", "", false);

fn public_url() -> String {
    std::env::var("HUB_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:8080".into()).trim_end_matches('/').to_string()
}

/// The exception of a crash in the logs, without numbers, or "" (hub.crash_signature).
fn crash_signature(logs: &str) -> String {
    static RE: std::sync::OnceLock<(regex::Regex, regex::Regex)> = std::sync::OnceLock::new();
    let (crash, digits) = RE.get_or_init(|| {
        (regex::Regex::new(r"FATAL EXCEPTION[\s\S]{0,400}?\n.*?((?:[\w$]+\.)+[\w$]*(?:Exception|Error)\b[^\n]*)").unwrap(), regex::Regex::new(r"\d+").unwrap())
    });
    match crash.captures(logs) {
        Some(c) => digits.replace_all(c[1].trim(), "#").chars().take(200).collect(),
        None => String::new(),
    }
}

fn words(text: &str) -> HashSet<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"\w{3,}").unwrap()).find_iter(&text.to_lowercase()).map(|m| m.as_str().to_string()).collect()
}

fn similar_bugs(conn: &Connection, bug: &Map<String, Value>) -> Result<Vec<Value>, String> {
    let s = |m: &Map<String, Value>, k: &str| m.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let (mine, crash) = (words(&s(bug, "title")), crash_signature(&s(bug, "logs")));
    let mut found: Vec<(bool, f64, Value)> = Vec::new();
    let others = rows(conn, "SELECT id, title, status, logs FROM bugs WHERE id<>?1 AND kind=?2 ORDER BY id DESC LIMIT 400", &[&bug["id"].as_i64(), &s(bug, "kind")])?;
    for o in others {
        let theirs = words(&s(&o, "title"));
        let overlap = mine.intersection(&theirs).count() as f64 / (mine.union(&theirs).count().max(1)) as f64;
        let same_crash = !crash.is_empty() && crash == crash_signature(&s(&o, "logs"));
        if same_crash || overlap >= 0.5 {
            let id = o["id"].as_i64().unwrap_or(0);
            found.push((same_crash, overlap, json!({"id": id, "code": format!("EM-{id:04}"), "title": o["title"], "status": o["status"],
                                                    "why": if same_crash { "same crash" } else { "similar title" }})));
        }
    }
    found.sort_by(|a, b| (!a.0).cmp(&!b.0).then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal)));
    Ok(found.into_iter().take(5).map(|f| f.2).collect())
}

pub fn video_of(bug_id: i64) -> Option<std::path::PathBuf> {
    let db = crate::community::db_path();
    let dir = std::path::Path::new(&db).with_file_name("bug-videos");
    ["mp4", "mov"].iter().map(|x| dir.join(format!("{bug_id}.{x}"))).find(|f| f.exists())
}

/// GET bugs/<id>: the report with its messages, images, language, similar reports and video. None: no such bug.
fn bug(conn: &Connection, id: i64) -> Result<Option<Value>, String> {
    let Some(mut bug) = rows(conn, "SELECT * FROM bugs WHERE id=?1", &[&id])?.into_iter().next() else { return Ok(None) };
    let messages = rows(conn, "SELECT * FROM bug_messages WHERE bug_id=?1 ORDER BY id", &[&id])?;
    let images = rows(conn, "SELECT id, mime, length(data) size FROM bug_images WHERE bug_id=?1 ORDER BY id", &[&id])?;
    let lang = if bug.get("lang").and_then(Value::as_str) == Some("en") { "en" } else { "sk" };
    let similar = similar_bugs(conn, &bug)?;
    let video = video_of(id).and_then(|f| f.metadata().ok()).map(|m| json!({"size": m.len()}));
    bug.insert("code".into(), json!(format!("EM-{id:04}")));
    bug.insert("messages".into(), json!(messages));
    bug.insert("images".into(), json!(images));
    bug.insert("lang".into(), json!(lang));
    bug.insert("similar".into(), json!(similar));
    bug.insert("video".into(), video.unwrap_or(Value::Null));
    Ok(Some(Value::Object(bug)))
}

/// [start, end) of a YYYY-MM-DD day in Slovakia (hub.local_day_range).
fn day_range(day: &str) -> Option<(i64, i64)> {
    use chrono::TimeZone;
    let d = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    let start = chrono_tz::Europe::Bratislava.from_local_datetime(&d.and_hms_opt(0, 0, 0)?).earliest()?.timestamp();
    Some((start, start + 86400))
}

fn community_trips(conn: &Connection, q: &HashMap<String, String>) -> Result<(u16, Value), String> {
    let span = match q.get("day") {
        Some(day) => match day_range(day) {
            Some(s) => s,
            None => return Ok((400, json!({"error": "day must be YYYY-MM-DD"}))),
        },
        None => (now() - 6 * 3600, now() + 60),
    };
    let mut sql = "SELECT trip_key, line, MIN(created_at) first, MAX(created_at) last, COUNT(*) n,
                   COUNT(DISTINCT reporter) riders FROM community_reports WHERE created_at>=?1 AND created_at<?2"
        .to_string();
    let line: Option<String> = q.get("line").map(|l| l.trim().chars().take(40).collect());
    if line.is_some() {
        sql += " AND line=?3";
    }
    sql += " GROUP BY trip_key ORDER BY last DESC LIMIT 300";
    let found = match &line {
        Some(l) => rows(conn, &sql, &[&span.0, &span.1, l])?,
        None => rows(conn, &sql, &[&span.0, &span.1])?,
    };
    let mut out = Vec::new();
    for mut r in found {
        let key = r["trip_key"].as_str().unwrap_or("").to_string();
        let last: Option<(Value, Value)> = conn
            .query_row("SELECT delay_s, stop_name FROM community_reports WHERE trip_key=?1 ORDER BY created_at DESC LIMIT 1", [&key], |x| {
                Ok((json!(x.get::<_, Option<i64>>(0)?), json!(x.get::<_, Option<String>>(1)?)))
            })
            .optional()
            .map_err(|e| e.to_string())?;
        let worst: Option<i64> = conn.query_row("SELECT MAX(delay_s) FROM community_reports WHERE trip_key=?1", [&key], |x| x.get(0)).map_err(|e| e.to_string())?;
        let (last_delay, last_stop) = last.unwrap_or((Value::Null, Value::Null));
        r.insert("delay".into(), crate::community::trip_delay(&key)?.unwrap_or(Value::Null));
        r.insert("history".into(), crate::community::trip_history(&key)?);
        r.insert("last_delay".into(), last_delay);
        r.insert("last_stop".into(), last_stop);
        r.insert("max_delay".into(), json!(worst));
        out.push(Value::Object(r));
    }
    Ok((200, Value::Array(out)))
}

fn community_reports(conn: &Connection, q: &HashMap<String, String>) -> Result<Value, String> {
    let found = match q.get("trip") {
        Some(t) => rows(conn, "SELECT * FROM community_reports WHERE trip_key=?1 ORDER BY created_at DESC LIMIT 300", &[t])?,
        None => rows(conn, "SELECT * FROM community_reports ORDER BY created_at DESC LIMIT 300", &[])?,
    };
    let blocked: HashSet<String> = rows(conn, "SELECT reporter FROM blocked_reporters", &[])?.into_iter().filter_map(|r| r["reporter"].as_str().map(str::to_string)).collect();
    Ok(Value::Array(found.into_iter().map(|mut r| {
        let b = r.get("reporter").and_then(Value::as_str).is_some_and(|x| blocked.contains(x));
        r.insert("blocked".into(), json!(b));
        Value::Object(r)
    }).collect()))
}

/// Per line: trips reported, usual delay, how many were 3+ min late, by hour; and how full (hub.rider_stats).
fn rider_stats(conn: &Connection, days: i64) -> Result<Value, String> {
    let since = now() - days * 86400;
    let last = rows(conn, "SELECT line, trip_key, delay_s, scheduled_ms FROM community_reports c
                           WHERE created_at>=?1 AND id=(SELECT MAX(id) FROM community_reports WHERE trip_key=c.trip_key)", &[&since])?;
    let mut order: Vec<String> = Vec::new();
    let mut lines: HashMap<String, (i64, i64, i64, Vec<(i64, i64)>)> = HashMap::new(); // trips, late, sum, hours
    for r in &last {
        let line = r.get("line").and_then(Value::as_str).filter(|l| !l.is_empty()).unwrap_or("?").to_string();
        if !lines.contains_key(&line) {
            order.push(line.clone());
        }
        let x = lines.entry(line).or_insert((0, 0, 0, vec![(0, 0); 24]));
        let delay = r["delay_s"].as_i64().unwrap_or(0);
        x.0 += 1;
        x.2 += delay;
        x.1 += i64::from(delay >= 180);
        if let Some(ms) = r.get("scheduled_ms").and_then(Value::as_i64).filter(|&m| m != 0) {
            use chrono::Timelike;
            let h = chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default().with_timezone(&chrono_tz::Europe::Bratislava).hour() as usize;
            x.3[h].0 += 1;
            x.3[h].1 += delay;
        }
    }
    let mut delays: Vec<(i64, i64, Value)> = order.iter().map(|line| {
        let x = &lines[line];
        let avg = (x.2 as f64 / x.0 as f64).round_ties_even() as i64;
        let by_hour: Vec<Value> = x.3.iter().map(|&(n, s)| if n > 0 { json!((s as f64 / n as f64).round_ties_even() as i64) } else { Value::Null }).collect();
        (avg, x.0, json!({"line": line, "trips": x.0, "avgDelay": avg, "lateShare": crate::live::round_to(x.1 as f64 / x.0 as f64, 2), "byHour": by_hour}))
    }).collect();
    delays.sort_by_key(|d| (-d.0, -d.1));
    let mut corder: Vec<String> = Vec::new();
    let mut crowd: HashMap<String, [i64; 3]> = HashMap::new();
    for r in rows(conn, "SELECT trip_key, level FROM crowd_reports WHERE created_at>=?1", &[&since])? {
        let key = r["trip_key"].as_str().unwrap_or("");
        let parts: Vec<&str> = key.split('|').collect();
        let line = if !key.starts_with("sadzv|") { parts[0].to_string() } else if parts.len() >= 5 { parts[4].to_string() } else { "?".into() };
        if !crowd.contains_key(&line) {
            corder.push(line.clone());
        }
        let level = r["level"].as_i64().unwrap_or(1);
        let c = crowd.entry(line).or_insert([0; 3]);
        c[((level - 1).rem_euclid(3)) as usize] += 1;
    }
    let mut crowd_out: Vec<(i64, Value)> = corder.iter().map(|k| {
        let v = crowd[k];
        (-(v[2] * 2 + v[1]), json!({"line": k, "seats": v[0], "standing": v[1], "full": v[2]}))
    }).collect();
    crowd_out.sort_by_key(|c| c.0);
    Ok(json!({"days": days, "delays": delays.into_iter().take(200).map(|d| d.2).collect::<Vec<_>>(),
              "crowd": crowd_out.into_iter().take(100).map(|c| c.1).collect::<Vec<_>>(), "weekly": weekly(conn)?}))
}

/// 2.13: each line's last 8 weeks (Monday to Sunday): trips reported, usual delay, share late (3 min or more), by the
/// trip's last report as in rider_stats. Lines with the most reports first.
fn weekly(conn: &Connection) -> Result<Value, String> {
    use chrono::Datelike;
    let today = crate::model::local_date(now());
    let monday = today - chrono::Duration::days(today.weekday().num_days_from_monday() as i64);
    let first = monday - chrono::Duration::weeks(7);
    let since = first.and_hms_opt(0, 0, 0).unwrap().and_local_timezone(chrono_tz::Europe::Bratislava).earliest().map_or(0, |d| d.timestamp());
    let last = rows(conn, "SELECT line, delay_s, created_at FROM community_reports c
                           WHERE created_at>=?1 AND id=(SELECT MAX(id) FROM community_reports WHERE trip_key=c.trip_key)", &[&since])?;
    let mut lines: HashMap<String, Vec<(i64, i64, i64)>> = HashMap::new(); // per week: trips, late, delay sum
    for r in &last {
        let line = r.get("line").and_then(Value::as_str).filter(|l| !l.is_empty()).unwrap_or("?").to_string();
        let day = crate::model::local_date(r["created_at"].as_i64().unwrap_or(0));
        let w = ((day - first).num_days() / 7) as usize;
        if w >= 8 {
            continue;
        }
        let delay = r["delay_s"].as_i64().unwrap_or(0);
        let x = &mut lines.entry(line).or_insert_with(|| vec![(0, 0, 0); 8])[w];
        x.0 += 1;
        x.1 += i64::from(delay >= 180);
        x.2 += delay;
    }
    let mut out: Vec<(i64, Value)> = lines.into_iter().map(|(line, weeks)| {
        let total: i64 = weeks.iter().map(|w| w.0).sum();
        let cells: Vec<Value> = weeks.iter().map(|&(n, late, sum)| if n == 0 { Value::Null } else {
            json!({"trips": n, "avgDelay": (sum as f64 / n as f64).round() as i64, "lateShare": crate::live::round_to(late as f64 / n as f64, 2)})
        }).collect();
        (-total, json!({"line": line, "weeks": cells}))
    }).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1["line"].as_str().cmp(&b.1["line"].as_str())));
    let starts: Vec<String> = (0..8).map(|i| (first + chrono::Duration::weeks(i)).format("%Y-%m-%d").to_string()).collect();
    Ok(json!({"starts": starts, "lines": out.into_iter().take(60).map(|x| x.1).collect::<Vec<_>>()}))
}

fn admins(conn: &Connection, user: &Map<String, Value>) -> Result<Value, String> {
    let groups = !setting(conn, "oidc_role_map").trim().is_empty();
    let found = rows(conn, "SELECT id, username, email, oidc_name, oidc_only, created_at, role, perms, password_hash='!' AS invited,
                       (SELECT MAX(expires_at) FROM invites WHERE user_id=users.id) AS invite_expires FROM users ORDER BY id", &[])?;
    Ok(Value::Array(found.into_iter().map(|mut r| {
        let me = r.get("id") == user.get("id");
        let perms: Value = serde_json::from_str(r.get("perms").and_then(Value::as_str).unwrap_or("{}")).unwrap_or(json!({}));
        let from_groups = groups && crate::model::truthy(r.get("oidc_name"));
        r.insert("me".into(), json!(me));
        r.insert("perms".into(), perms);
        r.insert("fromGroups".into(), json!(from_groups));
        Value::Object(r)
    }).collect()))
}

fn settings(conn: &Connection) -> Value {
    let mut out = Map::new();
    for (key, _, _, secret) in SETTINGS.iter().chain([&WEB_URL]) {
        out.insert(key.to_string(), json!(if *secret { String::new() } else { full_setting(conn, key) }));
    }
    for (key, _, _, secret) in SETTINGS.iter().chain([&WEB_URL]) {
        if *secret {
            out.insert(format!("{key}_set"), json!(!full_setting(conn, key).is_empty()));
        }
    }
    out.insert("redirect_uri".into(), json!(format!("{}/auth/oidc/callback", public_url())));
    Value::Object(out)
}

/// setting() over the whole SETTINGS table.
pub fn full_setting(conn: &Connection, key: &str) -> String {
    let saved: Option<String> = conn.query_row("SELECT value FROM settings WHERE key=?1", [key], |r| r.get(0)).optional().ok().flatten();
    if let Some(v) = saved {
        return v;
    }
    let (_, env, default, _) = SETTINGS.iter().chain([&WEB_URL]).find(|s| s.0 == key).copied().unwrap_or((key, "", "", false));
    std::env::var(env).unwrap_or_else(|_| default.to_string())
}

/// The route's name for HUB_RS_ROUTES: numbers become ":n" ("bugs/12/images/3" -> "bugs/:n/images/:n").
pub fn pattern(route: &str) -> String {
    route.split('/').map(|p| if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) { ":n" } else { p }).collect::<Vec<_>>().join("/")
}

pub enum Answer {
    Json(u16, Value),
    Bytes(u16, Vec<u8>, String, Vec<(&'static str, String)>),
}

/// The views of this module; None: not one of them.
pub fn view(conn: &Connection, user: &Map<String, Value>, route: &str, q: &HashMap<String, String>, range: Option<&str>, t: Option<&crate::model::Timetable>) -> Option<Result<Answer, String>> {
    if let Some(a) = view_with_timetable(conn, t, route, q) {
        return Some(a);
    }
    let parts: Vec<&str> = route.split('/').collect();
    let run = || -> Result<Answer, String> {
        if parts[0] == "bugs" && parts.len() >= 2 {
            let id: i64 = parts[1].parse().map_err(|_| "id".to_string())?;
            let exists: bool = conn.query_row("SELECT 1 FROM bugs WHERE id=?1", [id], |_| Ok(())).optional().map_err(|e| e.to_string())?.is_some();
            if !exists {
                return Ok(Answer::Json(404, json!({"error": "No such bug"})));
            }
            let code = format!("EM-{id:04}");
            let safe = |name: String| vec![("Cache-Control", "private, max-age=86400".to_string()), ("Content-Security-Policy", "default-src 'none'; sandbox".to_string()),
                                           ("Content-Disposition", format!("inline; filename=\"{name}\""))];
            if parts.len() == 2 {
                return Ok(Answer::Json(200, bug(conn, id)?.unwrap()));
            }
            if parts.len() == 4 && parts[2] == "images" {
                let image: Option<(String, Vec<u8>)> = conn.query_row("SELECT mime, data FROM bug_images WHERE id=?1 AND bug_id=?2", rusqlite::params![parts[3].parse::<i64>().unwrap_or(-1), id],
                                                                     |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(|e| e.to_string())?;
                return Ok(match image {
                    Some((mime, data)) => Answer::Bytes(200, data, mime, safe(format!("{code}-{}.jpg", parts[3]))),
                    None => Answer::Json(404, json!({"error": "No such image"})),
                });
            }
            if parts.len() == 3 && parts[2] == "video" {
                let Some(file) = video_of(id) else { return Ok(Answer::Json(404, json!({"error": "No video"}))) };
                let blob = std::fs::read(&file).map_err(|e| e.to_string())?;
                let total = blob.len() as i64;
                let suffix = file.extension().and_then(|x| x.to_str()).unwrap_or("mp4");
                let mime = if suffix == "mov" { "video/quicktime" } else { "video/mp4" }.to_string();
                let mut headers = safe(format!("{code}.{suffix}"));
                headers.insert(2, ("Accept-Ranges", "bytes".into()));
                if let Some(r) = range.and_then(|r| r.strip_prefix("bytes=")).and_then(|r| r.split_once('-')) {
                    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
                    if digits(r.0) && digits(r.1) && (!r.0.is_empty() || !r.1.is_empty()) {
                        let (first, last) = if !r.0.is_empty() {
                            (r.0.parse::<i64>().unwrap_or(0), r.1.parse::<i64>().map_or(total - 1, |l| l.min(total - 1)))
                        } else {
                            ((total - r.1.parse::<i64>().unwrap_or(0)).max(0), total - 1)
                        };
                        if first > last {
                            return Ok(Answer::Bytes(416, Vec::new(), "text/plain".into(), vec![("Content-Range", format!("bytes */{total}"))]));
                        }
                        headers.push(("Content-Range", format!("bytes {first}-{last}/{total}")));
                        return Ok(Answer::Bytes(206, blob[first as usize..=last as usize].to_vec(), mime, headers));
                    }
                }
                return Ok(Answer::Bytes(200, blob, mime, headers));
            }
            return Err(String::new());
        }
        Ok(match route {
            "community/trips" => { let (s, v) = community_trips(conn, q)?; Answer::Json(s, v) }
            "community/reports" => Answer::Json(200, community_reports(conn, q)?),
            "community/stats" => {
                let raw = q.get("days").cloned().unwrap_or_else(|| "30".into());
                let days = if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) { raw.parse::<i64>().unwrap_or(30).clamp(1, 365) } else { 30 };
                Answer::Json(200, rider_stats(conn, days)?)
            }
            "admins" => Answer::Json(200, admins(conn, user)?),
            "stats" => Answer::Json(200, crate::mailbox::stats(conn, user)?),
            "settings" => Answer::Json(200, settings(conn)),
            _ => return Err(String::new()),
        })
    };
    match run() {
        Err(e) if e.is_empty() => None,
        other => Some(other),
    }
}

/// The station's name for an id, or the id itself (a town, a stop gone from the timetable).
fn name_of(t: Option<&crate::model::Timetable>, sid: &str) -> String {
    t.and_then(|t| t.by_id.get(sid).map(|&s| t.names[s as usize].clone())).unwrap_or_else(|| sid.to_string())
}

/// GET timetable/searches (hub.search_stats): the last `days` days, most searched first.
fn search_stats(conn: &Connection, t: Option<&crate::model::Timetable>, days: i64) -> Result<Value, String> {
    let since = (crate::model::local_date(now()) - chrono::Duration::days(days - 1)).format("%Y-%m-%d").to_string();
    let routes: Vec<Value> = rows(conn, "SELECT a, b, SUM(n) n, SUM(empty) e FROM search_stats WHERE kind='route' AND day>=?1 GROUP BY a, b ORDER BY n DESC LIMIT 400", &[&since])?
        .into_iter()
        .map(|r| json!({"from": name_of(t, r["a"].as_str().unwrap_or("")), "to": name_of(t, r["b"].as_str().unwrap_or("")), "searches": r["n"], "empty": r["e"]}))
        .collect();
    let stops: Vec<Value> = rows(conn, "SELECT a, SUM(n) n FROM search_stats WHERE kind='stop' AND day>=?1 GROUP BY a ORDER BY n DESC LIMIT 40", &[&since])?
        .into_iter().map(|r| json!({"text": r["a"], "searches": r["n"]})).collect();
    let per_day: Vec<Value> = rows(conn, "SELECT day, SUM(n) n, SUM(empty) e FROM search_stats WHERE kind='route' AND day>=?1 GROUP BY day ORDER BY day", &[&since])?
        .into_iter().map(|r| json!({"day": r["day"], "searches": r["n"], "empty": r["e"]})).collect();
    let mut order: Vec<String> = Vec::new();
    let mut places: HashMap<String, i64> = HashMap::new();
    for r in &routes {
        for end in ["from", "to"] {
            let k = r[end].as_str().unwrap_or("").to_string();
            if !places.contains_key(&k) {
                order.push(k.clone());
            }
            *places.entry(k).or_insert(0) += r["searches"].as_i64().unwrap_or(0);
        }
    }
    let mut top: Vec<(String, i64)> = order.into_iter().map(|k| { let v = places[&k]; (k, v) }).collect();
    top.sort_by_key(|p| -p.1);
    let mut empty: Vec<&Value> = routes.iter().filter(|r| crate::model::truthy(r.get("empty"))).collect();
    empty.sort_by_key(|r| -r["empty"].as_i64().unwrap_or(0));
    Ok(json!({"days": days, "perDay": per_day, "routes": routes.iter().take(40).collect::<Vec<_>>(),
              "empty": empty.into_iter().take(40).collect::<Vec<_>>(),
              "stops": top.into_iter().take(40).map(|(k, v)| json!({"name": k, "searches": v})).collect::<Vec<_>>(), "notFound": stops}))
}

fn feeds_health(conn: &Connection) -> Result<Value, String> {
    let mut days: Vec<String> = rows(conn, "SELECT DISTINCT day FROM feed_history ORDER BY day DESC LIMIT 30", &[])?
        .into_iter().filter_map(|r| r["day"].as_str().map(str::to_string)).collect();
    days.reverse();
    let first = days.first().cloned().unwrap_or_default();
    let mut feeds = Map::new();
    for r in rows(conn, "SELECT * FROM feed_history WHERE day>=?1 ORDER BY feed, day", &[&first])? {
        let feed = crate::model::text_of(&r["feed"]);
        let entry = feeds.entry(feed).or_insert_with(|| json!({}));
        entry[crate::model::text_of(&r["day"])] = json!({"trips": r["trips"], "alerted": r["alerted"], "result": r["result"]});
    }
    let builds: Vec<Value> = rows(conn, "SELECT built, changes FROM build_snapshots ORDER BY built DESC LIMIT 10", &[])?
        .into_iter()
        .map(|r| {
            let changes = r.get("changes").and_then(Value::as_str).filter(|c| !c.is_empty()).unwrap_or("{}");
            json!({"built": r["built"], "changes": serde_json::from_str::<Value>(changes).unwrap_or(json!({}))})
        })
        .collect();
    Ok(json!({"days": days, "feeds": feeds, "builds": builds}))
}

fn lines_view(conn: &Connection, t: Option<&crate::model::Timetable>) -> Result<Value, String> {
    let mut out = Vec::new();
    for mut r in rows(conn, "SELECT * FROM admin_lines ORDER BY id DESC", &[])? {
        let mut data: Value = serde_json::from_str(r.get("data").and_then(Value::as_str).unwrap_or("{}")).map_err(|e| e.to_string())?;
        let names: Vec<String> = data["stops"].as_array().into_iter().flatten().map(|s| name_of(t, s[0].as_str().unwrap_or(""))).collect();
        data["stopNames"] = json!(names);
        r.insert("data".into(), data);
        out.push(Value::Object(r));
    }
    let mut operators: Vec<&str> = t.map(|t| t.trips.iter().map(|x| x.4.as_str()).filter(|o| !o.is_empty()).collect::<HashSet<_>>().into_iter().collect()).unwrap_or_default();
    operators.sort();
    Ok(json!({"lines": out, "operators": operators}))
}

fn submissions(conn: &Connection, t: Option<&crate::model::Timetable>) -> Result<Value, String> {
    let mut shots: HashMap<i64, Vec<i64>> = HashMap::new();
    for r in rows(conn, "SELECT id, submission_id FROM submission_images ORDER BY id", &[])? {
        shots.entry(r["submission_id"].as_i64().unwrap_or(0)).or_default().push(r["id"].as_i64().unwrap_or(0));
    }
    let mut out = Vec::new();
    for mut r in rows(conn, "SELECT * FROM submissions ORDER BY status='new' DESC, id DESC LIMIT 300", &[])? {
        let mut data: Value = serde_json::from_str(r.get("data").and_then(Value::as_str).unwrap_or("{}")).map_err(|e| e.to_string())?;
        if r.get("kind").and_then(Value::as_str) == Some("trip") && t.is_some() {
            let names: Vec<String> = data["stops"].as_array().into_iter().flatten().map(|s| name_of(t, s[0].as_str().unwrap_or(""))).collect();
            data["stopNames"] = json!(names);
        }
        let id = r["id"].as_i64().unwrap_or(0);
        r.insert("data".into(), data);
        r.insert("images".into(), json!(shots.get(&id).cloned().unwrap_or_default()));
        out.push(Value::Object(r));
    }
    Ok(json!({"submissions": out}))
}

/// Views that also read the timetable (station names, operators); None: not one of them.
pub fn view_with_timetable(conn: &Connection, t: Option<&crate::model::Timetable>, route: &str, q: &HashMap<String, String>) -> Option<Result<Answer, String>> {
    let parts: Vec<&str> = route.split('/').collect();
    Some((|| -> Result<Answer, String> {
        Ok(match route {
            "timetable/searches" => {
                let days = match q.get("days") {
                    None => 30,
                    Some(d) => d.trim().parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: '{d}'"))?,
                };
                Answer::Json(200, search_stats(conn, t, days.clamp(1, 90))?)
            }
            "feeds/health" => Answer::Json(200, feeds_health(conn)?),
            "timetable/status" => Answer::Json(200, crate::downloads::status(conn, t)),
            "lines" => Answer::Json(200, lines_view(conn, t)?),
            "submissions" => Answer::Json(200, submissions(conn, t)?),
            _ if parts.len() == 4 && parts[0] == "submissions" && parts[2] == "images" => {
                let (sub, image) = (parts[1].parse::<i64>().unwrap_or(-1), parts[3].parse::<i64>().unwrap_or(-1));
                let found: Option<(String, Vec<u8>)> = conn.query_row("SELECT mime, data FROM submission_images WHERE id=?1 AND submission_id=?2", rusqlite::params![image, sub],
                                                                     |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(|e| e.to_string())?;
                match found {
                    Some((mime, data)) => Answer::Bytes(200, data, mime, vec![("Cache-Control", "private, max-age=86400".into()),
                        ("Content-Security-Policy", "default-src 'none'; sandbox".into()), ("Content-Disposition", format!("inline; filename=\"submission-{}-{}.jpg\"", parts[1], parts[3]))]),
                    None => Answer::Json(404, json!({"error": "No such image"})),
                }
            }
            _ => return Err(String::new()),
        })
    })())
    .and_then(|r| match r {
        Err(e) if e.is_empty() => None,
        other => Some(other),
    })
}
