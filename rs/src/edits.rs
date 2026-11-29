//! Dashboard saves that change the timetable or tell reporters (hub.py admin_api): releases/<v>/release (the "fixed in"
//! mails) and its GET draft, submissions/<id>/(approve|reject|done), stops/new and lines (clean_admin_line). Python
//! still builds the timetable: it is asked to read the map edits again and rebuild (/internal/reload "map-edits").

use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};

type Answer = Result<(u16, Value), String>;

fn rebuild() -> Value {
    crate::tt::request_rebuild();
    json!({"path": "/internal/reload", "kind": "map-edits", "rebuild": true})
}

fn release_route(route: &str, what: &str) -> Option<String> {
    let v = route.strip_prefix("releases/")?.strip_suffix(what)?;
    let p: Vec<&str> = v.split('.').collect();
    ((2..=4).contains(&p.len()) && p.iter().all(|x| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit()))).then(|| v.to_string())
}

fn submission_route(route: &str) -> Option<(i64, &'static str)> {
    let p: Vec<&str> = route.split('/').collect();
    match p.as_slice() {
        ["submissions", id, action] if !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) => {
            let status = match *action { "approve" => "approved", "reject" => "rejected", "done" => "done", _ => return None };
            Some((id.parse().ok()?, status))
        }
        _ => None,
    }
}

/// lines, lines/<id>, lines/<id>/delete, lines/delete: (the id as Python reads it, delete).
fn line_route(route: &str) -> Option<(Option<&str>, bool)> {
    let p: Vec<&str> = route.split('/').collect();
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match p.as_slice() {
        ["lines"] => Some((None, false)),
        ["lines", "delete"] => Some((Some("delete"), true)),
        ["lines", id] if digits(id) => Some((Some(id), false)),
        ["lines", id, "delete"] if digits(id) => Some((Some(id), true)),
        _ => None,
    }
}

pub fn is_mine(route: &str) -> bool {
    release_route(route, "/release").is_some() || submission_route(route).is_some() || route == "stops/new" || line_route(route).is_some()
}

/// GET releases/<v>/draft (hub.release_draft): Play notes from what was fixed in it.
pub fn view(conn: &Connection, route: &str) -> Option<Result<Value, String>> {
    let version = release_route(route, "/draft")?;
    Some((|| {
        let items: Vec<Map<String, Value>> = crate::admin::rows(conn, "SELECT id, kind, title, lang FROM bugs WHERE fixed_in=?1 ORDER BY kind DESC, id", &[&version])?
            .into_iter()
            .map(|mut r| {
                let code = format!("EM-{:04}", r["id"].as_i64().unwrap_or(0));
                r.insert("code".into(), json!(code));
                r
            })
            .collect();
        let title = |x: &Map<String, Value>| crate::model::text_of(&x["title"]);
        let notes = |fixed: &str| {
            let ideas = items.iter().filter(|x| x["kind"] == "feature").map(|x| format!("• {}", title(x)));
            let fixes = items.iter().filter(|x| x["kind"] == "bug").map(|x| format!("• {fixed}: {}", title(x)));
            ideas.chain(fixes).collect::<Vec<_>>().join("\n")
        };
        Ok(json!({"version": version, "items": items, "en": notes("Fixed"), "sk": notes("Opravené")}))
    })())
}

/// int(x) as Python reads it.
fn py_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::Bool(b) => Some(*b as i64),
        Value::String(s) => {
            let t = s.trim();
            let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
            (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse().ok()).flatten()
        }
        _ => None,
    }
}

/// Iterating x in Python ("data.get(k) or []" already applied): None when it can't be iterated.
fn py_iter(v: &Value) -> Option<Vec<Value>> {
    match v {
        v if !crate::model::truthy(Some(v)) => Some(vec![]),
        Value::Array(a) => Some(a.clone()),
        Value::String(s) => Some(s.chars().map(|c| json!(c.to_string())).collect()),
        Value::Object(m) => Some(m.keys().map(|k| json!(k)).collect()),
        _ => None,
    }
}

/// str(x) for a scalar as Python prints it.
fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => (if *b { "True" } else { "False" }).into(),
        other => other.to_string(),
    }
}

/// hub.clean_admin_line: the line as stored, or the ValueError's message.
fn clean_line(data: &Map<String, Value>, t: Option<&crate::model::Timetable>) -> Result<Value, String> {
    let one = |k: &str, n: usize| crate::bugs::one_line_pub(data.get(k), n);
    let line = one("line", 12);
    if line.is_empty() {
        return Err("The line needs a number or name".into());
    }
    let get = |k: &str| data.get(k).cloned().unwrap_or(Value::Null);
    let parsed = (|| -> Option<(Vec<i64>, Vec<(String, i64)>, Vec<i64>)> {
        let mut weekdays = Vec::new();
        for x in py_iter(&get("weekdays"))? {
            let n = py_int(&x)?;
            if (0..=6).contains(&n) && !weekdays.contains(&n) {
                weekdays.push(n);
            }
        }
        weekdays.sort();
        let mut stops = Vec::new();
        for s in py_iter(&get("stops"))? {
            let pair = py_iter(&s).filter(|p| p.len() == 2 && crate::model::truthy(Some(&s)))?;
            stops.push((py_str(&pair[0]), py_int(&pair[1])?));
        }
        let mut departures = Vec::new();
        for d in py_iter(&get("departures"))? {
            let text = py_str(&d);
            let parts: Vec<&str> = text.trim().split(':').collect();
            let [h, m] = parts.as_slice() else { return None };
            let (h, m) = (py_int(&json!(h))?, py_int(&json!(m))?);
            if !((0..30).contains(&h) && (0..60).contains(&m)) {
                return None;
            }
            departures.push(h * 3600 + m * 60);
        }
        Some((weekdays, stops, departures))
    })();
    let Some((weekdays, stops, mut departures)) = parsed else { return Err("Times are HH:MM and minutes are whole numbers".into()) };
    if weekdays.is_empty() {
        return Err("Pick at least one day".into());
    }
    if !(2..=80).contains(&stops.len()) {
        return Err("A line has 2 to 80 stops".into());
    }
    let Some(t) = t.filter(|t| stops.iter().all(|(s, _)| t.by_id.contains_key(s))) else { return Err("Each stop must be one of the timetable's stops".into()) };
    if stops[0].1 != 0 || stops.windows(2).any(|w| w[1].1 < w[0].1) || stops[stops.len() - 1].1 > 24 * 60 {
        return Err("Minutes start at 0 and never go back".into());
    }
    if !(1..=300).contains(&departures.len()) {
        return Err("Add 1 to 300 departures".into());
    }
    let valid: Vec<String> = ["validFrom", "validTo"].iter().map(|k| match data.get(*k) { Some(v) if crate::model::truthy(Some(v)) => py_str(v), _ => String::new() }).collect();
    let is_date = |v: &str| v.len() == 10 && v.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() });
    if valid.iter().any(|v| !v.is_empty() && !is_date(v)) || (valid.iter().all(|v| !v.is_empty()) && valid[0] > valid[1]) {
        return Err("Valid from and to are dates, the first not after the second".into());
    }
    departures.sort();
    departures.dedup();
    let headsign = one("headsign", 80);
    let headsign = if headsign.is_empty() { t.names[t.by_id[&stops[stops.len() - 1].0] as usize].clone() } else { headsign };
    let or_none = |v: &str| if v.is_empty() { Value::Null } else { json!(v) };
    Ok(json!({"line": line, "headsign": headsign, "operator": one("operator", 80), "weekdays": weekdays,
              "stops": stops.iter().map(|(s, m)| json!([s, m])).collect::<Vec<_>>(), "departures": departures,
              "validFrom": or_none(&valid[0]), "validTo": or_none(&valid[1])}))
}

/// The saves of this module; None: not one of them.
pub fn save(conn: &Connection, user: &Map<String, Value>, route: &str, raw: &[u8], follow: &mut Vec<Value>, t: Option<&crate::model::Timetable>) -> Option<Answer> {
    if !is_mine(route) {
        return None;
    }
    let e = |x: rusqlite::Error| x.to_string();
    let me = user.get("username").and_then(Value::as_str).unwrap_or("").to_string();
    let now = crate::community::now();
    Some((|| -> Answer {
        if let Some(version) = release_route(route, "/release") {
            // Released: every reporter of a fix in it (who left an email) hears so, once, in their language.
            let notified: Option<Value> = crate::admin::rows(conn, "SELECT notified FROM releases WHERE version=?1", &[&version])?.into_iter().next().map(|r| r["notified"].clone());
            if notified.is_some_and(|n| crate::model::truthy(Some(&n))) {
                return Ok((409, json!({"error": format!("{version} was already announced to its reporters")})));
            }
            conn.execute("INSERT INTO releases(version, released_at, updated_by) VALUES (?1,?2,?3)
                          ON CONFLICT(version) DO UPDATE SET released_at=excluded.released_at, updated_by=excluded.updated_by", rusqlite::params![version, now, me]).map_err(e)?;
            let reply_to = crate::admin_views::full_setting(conn, "mail_reply_to");
            let mut sent = 0;
            for bug in crate::admin::rows(conn, "SELECT * FROM bugs WHERE fixed_in=?1", &[&version])? {
                let id = bug["id"].as_i64().unwrap_or(0);
                if !["resolved", "closed"].contains(&bug.get("status").and_then(Value::as_str).unwrap_or("")) {
                    conn.execute("UPDATE bugs SET status='resolved', updated_at=?1 WHERE id=?2", [now, id]).map_err(e)?;
                }
                let email = bug.get("email").and_then(Value::as_str).unwrap_or("");
                if email.is_empty() {
                    continue;
                }
                conn.execute("INSERT INTO bug_messages(bug_id, created_at, kind, author, body, mail_status) VALUES (?1,?2,?3,?4,?5,?6)",
                             rusqlite::params![id, now, "system", me, format!("Released in {version}: reporter told"), "queued"]).map_err(e)?;
                let mid = conn.last_insert_rowid();
                let html = crate::mail::render(&crate::mail::template_source(conn, &crate::mail::user_template("user_fixed", &bug))?, &crate::mail::bug_values(&bug, &[("version", json!(version))]));
                crate::mail::queue_or_record(email, &crate::mail::subject("fixed", &bug, &version), &html, Some(mid), &reply_to, follow);
                sent += 1;
            }
            conn.execute("UPDATE releases SET notified=1 WHERE version=?1", [&version]).map_err(e)?;
            crate::admin::publish("bugs");
            return Ok((200, json!({"ok": true, "emailed": sent})));
        }
        if let Some((id, status)) = submission_route(route) {
            let note = crate::admin_writes::clean_pub(crate::writes::body(raw, 1_000_000)?.get("note"), 500);
            let kind: Option<String> = conn.query_row("SELECT kind FROM submissions WHERE id=?1", [id], |r| r.get(0)).optional().map_err(e)?;
            let Some(kind) = kind else { return Ok((404, json!({"error": "No such submission"}))) };
            conn.execute("UPDATE submissions SET status=?1, note=?2, reviewed_by=?3, reviewed_at=?4 WHERE id=?5", rusqlite::params![status, note, me, now, id]).map_err(e)?;
            if ["stop", "trip"].contains(&kind.as_str()) && ["approved", "rejected"].contains(&status) {
                follow.push(rebuild()); // the stop or connection in (or out of) the timetable in about half a minute
            }
            crate::admin::publish("submissions");
            return Ok((200, json!({"ok": true, "status": status})));
        }
        if route == "stops/new" {
            // A stop the timetable lacks, placed on the map by an admin (kept like an approved rider's stop).
            let data = crate::writes::body(raw, 1_000_000)?;
            let float = |k: &str| -> Option<f64> {
                match data.get(k)? {
                    Value::Number(n) => n.as_f64(),
                    Value::Bool(b) => Some(*b as i64 as f64),
                    Value::String(s) => match s.trim().to_lowercase().as_str() {
                        "nan" | "+nan" | "-nan" => Some(f64::NAN),
                        "inf" | "+inf" | "infinity" | "+infinity" => Some(f64::INFINITY),
                        "-inf" | "-infinity" => Some(f64::NEG_INFINITY),
                        t if !t.contains(['x', 'n', 'i']) => t.replace('_', "").parse().ok(),
                        _ => None,
                    },
                    _ => None,
                }
            };
            let (Some(lat), Some(lon)) = (float("lat"), float("lon")) else { return Ok((400, json!({"error": "lat and lon are required"}))) };
            let name = crate::bugs::one_line_pub(data.get("name"), 80);
            if name.is_empty() || !(47.0 < lat && lat < 51.0 && 16.0 < lon && lon < 23.5) {
                return Ok((400, json!({"error": "A name and a place in Slovakia are required"})));
            }
            let stored = crate::writes::py_dumps(&json!({"name": name, "lat": crate::live::round_to(lat, 6), "lon": crate::live::round_to(lon, 6)}));
            conn.execute("INSERT INTO submissions(created_at, kind, name, data, status, reviewed_by, reviewed_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                         rusqlite::params![now, "stop", me, stored, "approved", me, now]).map_err(e)?;
            follow.push(rebuild());
            return Ok((200, json!({"ok": true, "id": format!("submitted-{}", conn.last_insert_rowid())})));
        }
        let (id, delete) = line_route(route).unwrap();
        let id: Option<i64> = match id {
            None => None,
            Some(x) => Some(x.parse().map_err(|_| format!("invalid literal for int() with base 10: '{x}'"))?),
        };
        if let Some(id) = id {
            if conn.query_row("SELECT 1 FROM admin_lines WHERE id=?1", [id], |_| Ok(())).optional().map_err(e)?.is_none() {
                return Ok((404, json!({"error": "No such line"})));
            }
        }
        let mut id = id;
        if delete {
            conn.execute("DELETE FROM admin_lines WHERE id=?1", [id]).map_err(e)?;
        } else {
            let stored = match clean_line(&crate::writes::body(raw, 200_000)?, t) {
                Ok(v) => crate::writes::py_dumps(&v),
                Err(message) => return Ok((400, json!({"error": message}))),
            };
            match id {
                None => {
                    conn.execute("INSERT INTO admin_lines(created_at, updated_at, updated_by, data) VALUES (?1,?2,?3,?4)", rusqlite::params![now, now, me, stored]).map_err(e)?;
                    id = Some(conn.last_insert_rowid());
                }
                Some(id) => {
                    conn.execute("UPDATE admin_lines SET data=?1, updated_at=?2, updated_by=?3 WHERE id=?4", rusqlite::params![stored, now, me, id]).map_err(e)?;
                }
            }
        }
        follow.push(rebuild()); // in the planner, boards and offline packs in about half a minute
        Ok((200, json!({"ok": true, "id": id})))
    })())
}
