//! The public API's writes (hub.py: submit_report, community/crowd): riders' delay and crowding reports, into the same
//! hub.db. Open dashboards hear of new reports through admin::publish, as Python's publish() tells them.

use crate::community::{crowd_now, now, trip_delay};
use serde_json::{json, Value};

const MAX_ABS_DELAY_S: i64 = 3 * 60 * 60;
const MAX_EARLY_S: i64 = 20 * 60;
const REPORT_KINDS: [&str; 5] = ["arrival", "position", "gps", "departed", "passed"];

/// hub.clean: str(value or "").strip()[:limit].
fn clean(v: Option<&Value>, limit: usize) -> String {
    let text = match v {
        None | Some(Value::Null) => String::new(),
        Some(v) if !crate::model::truthy(Some(v)) => String::new(),
        Some(v) => crate::model::text_of(v),
    };
    text.trim().chars().take(limit).collect()
}

/// int(value or 0) as Python reads a JSON value; Err: Python's ValueError message.
fn int_of(v: Option<&Value>) -> Result<i64, String> {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(0),
        Some(Value::Bool(true)) => Ok(1),
        Some(Value::Number(n)) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).trunc() as i64)),
        Some(Value::String(s)) if s.is_empty() => Ok(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().map_err(|_| format!("invalid literal for int() with base 10: '{s}'")),
        Some(other) => Err(format!("int() argument must be a string, a bytes-like object or a real number, not '{}'", if other.is_array() { "list" } else { "dict" })),
    }
}

/// The JSON object a POST carries (hub.json_body), or the 400 Python gives.
pub fn body(raw: &[u8], limit: usize) -> Result<serde_json::Map<String, Value>, String> {
    if raw.len() > limit {
        return Err("Request too large".into());
    }
    if raw.is_empty() {
        return Ok(serde_json::Map::new());
    }
    match serde_json::from_slice::<Value>(raw) {
        Ok(Value::Object(m)) => Ok(m),
        Ok(_) => Err("Expected a JSON object".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// POST community/reports (hub.submit_report). allow(kind, key): the rate limits ("report" per IP, "reporter" per rider).
pub fn report(raw: &[u8], allow: &mut dyn FnMut(&str, &str) -> bool, ip: &str) -> Result<(u16, Value), String> {
    let data = body(raw, 10_000)?;
    let reporter = clean(data.get("reporter"), 64);
    let trip_key = clean(data.get("tripKey"), 300);
    if reporter.is_empty() || trip_key.is_empty() {
        return Ok((400, json!({"error": "tripKey and reporter are required"})));
    }
    if !(allow("report", ip) && allow("reporter", &reporter)) {
        return Ok((429, json!({"error": "Too many reports"})));
    }
    let scheduled_ms = int_of(data.get("scheduledMs"))?;
    let kind_given = data.get("kind").and_then(Value::as_str);
    // ageMs (apps from 2.19.0 vc 52): how long ago the phone saw it, by its own stopwatch. A report kept without data
    // and sent later is measured at its moment, not on arrival (R 842: +17 min out of +5); up to 12 h back.
    let age = data.get("ageMs").and_then(Value::as_i64).unwrap_or(0).clamp(0, 12 * 3_600_000).div_euclid(1000);
    let observed = now() - age;
    let mut delay = observed - scheduled_ms.div_euclid(1000);
    if kind_given == Some("arrival") {
        delay = delay.max(0);
    }
    if delay > MAX_ABS_DELAY_S || delay < -MAX_EARLY_S {
        return Ok((400, json!({"error": "That stop time is too far from now"})));
    }
    let kind = kind_given.filter(|k| REPORT_KINDS.contains(k)).unwrap_or("position");
    let stop_index = int_of(data.get("stopIndex"))?;
    crate::community::write(|c| {
        let blocked = c.query_row("SELECT 1 FROM blocked_reporters WHERE reporter=?1", [&reporter], |_| Ok(())).is_ok();
        // a kept report sent again (its answer lost on the way) is the same one
        let again = age > 0 && c.query_row("SELECT 1 FROM community_reports WHERE reporter=?1 AND trip_key=?2 AND stop_index=?3 AND scheduled_ms=?4 AND kind=?5 AND ABS(created_at-?6)<=2",
            rusqlite::params![reporter, trip_key, int_of(data.get("stopIndex")).unwrap_or(-1), scheduled_ms, kind, observed], |_| Ok(())).is_ok();
        if !blocked && !again {
            c.execute(
                "INSERT INTO community_reports(created_at, trip_key, line, stop_index, stop_name, scheduled_ms, delay_s, reporter, platform, kind)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                rusqlite::params![observed, trip_key, clean(data.get("line"), 40), stop_index, clean(data.get("stopName"), 120), scheduled_ms,
                                  delay, reporter, clean(data.get("platform"), 20), kind],
            )?;
        }
        Ok(())
    })?;
    // a blocked reporter gets the same answer, so blocking is not obvious to them
    let result = trip_delay(&trip_key)?;
    crate::admin::publish("community");
    Ok((201, json!({"delay": result, "yourDelaySeconds": delay})))
}

/// POST community/crowd: how full the bus is, from a rider on it.
pub fn crowd(raw: &[u8], allow: &mut dyn FnMut(&str, &str) -> bool, ip: &str) -> Result<(u16, Value), String> {
    let data = body(raw, 2_000)?;
    let reporter = clean(data.get("reporter"), 64);
    let key = clean(data.get("tripKey"), 300);
    // level in (1, 2, 3) as Python compares: True and 1.0 are 1
    let level = match data.get("level") {
        Some(Value::Bool(true)) => Some(json!(1)),
        Some(Value::Number(n)) if [1.0, 2.0, 3.0].contains(&n.as_f64().unwrap_or(0.0)) => Some(Value::Number(n.clone())),
        _ => None,
    };
    let Some(level) = level.filter(|_| !reporter.is_empty() && !key.is_empty()) else {
        return Ok((400, json!({"error": "tripKey, reporter and level 1-3 are required"})));
    };
    if !(allow("report", ip) && allow("reporter", &reporter)) {
        return Ok((429, json!({"error": "Too many reports"})));
    }
    crate::community::write(|c| {
        let level: rusqlite::types::Value = match level.as_i64() {
            Some(i) => i.into(),
            None => level.as_f64().unwrap_or(1.0).into(),
        };
        // ageMs (apps from 2.19.0 vc 52): a tap kept without data is stored at its moment; sent twice, once
        let age = data.get("ageMs").and_then(Value::as_i64).unwrap_or(0).clamp(0, 12 * 3_600_000).div_euclid(1000);
        let at = now() - age;
        let again = age > 0 && c.query_row("SELECT 1 FROM crowd_reports WHERE reporter=?1 AND trip_key=?2 AND ABS(created_at-?3)<=2",
            rusqlite::params![reporter, key, at], |_| Ok(())).is_ok();
        if !again {
            c.execute("INSERT INTO crowd_reports(created_at, trip_key, level, reporter) VALUES (?1,?2,?3,?4)", rusqlite::params![at, key, level, reporter])?;
        }
        Ok(())
    })?;
    Ok((201, json!({"crowd": crowd_now(&key)?})))
}

/// Python's json.dumps(value) (", " and ": ", non-ASCII as \uXXXX), objects in the order given.
pub fn py_dumps(v: &Value) -> String {
    match v {
        Value::String(s) => {
            let mut out = String::from("\"");
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    '\u{08}' => out.push_str("\\b"),
                    '\u{0c}' => out.push_str("\\f"),
                    c if (c as u32) < 0x20 || (c as u32) > 0x7e => {
                        let mut buf = [0u16; 2];
                        for unit in c.encode_utf16(&mut buf) {
                            out.push_str(&format!("\\u{unit:04x}"));
                        }
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
            out
        }
        Value::Array(a) => format!("[{}]", a.iter().map(py_dumps).collect::<Vec<_>>().join(", ")),
        Value::Object(m) => format!("{{{}}}", m.iter().map(|(k, v)| format!("{}: {}", py_dumps(&json!(k)), py_dumps(v))).collect::<Vec<_>>().join(", ")),
        Value::Bool(b) => if *b { "true" } else { "false" }.into(),
        Value::Null => "null".into(),
        Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() && f.fract() == 0.0 && f.abs() < 1e16 => format!("{f:.1}"),
            _ => n.to_string(),
        },
    }
}

fn py_object(pairs: &[(&str, Value)]) -> String {
    format!("{{{}}}", pairs.iter().map(|(k, v)| format!("{}: {}", py_dumps(&json!(k)), py_dumps(v))).collect::<Vec<_>>().join(", "))
}

/// float(x) as Python reads a JSON value; Err for what raises.
fn float_of(v: Option<&Value>) -> Result<f64, ()> {
    match v {
        Some(Value::Number(n)) => n.as_f64().ok_or(()),
        Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
        Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| ()),
        _ => Err(()),
    }
}

/// int(x) for weekdays and HH:MM parts; Err for what raises.
fn int_strict(v: &Value) -> Result<i64, ()> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).ok_or(()),
        Value::Bool(b) => Ok(i64::from(*b)),
        Value::String(s) => s.trim().parse::<i64>().map_err(|_| ()),
        _ => Err(()),
    }
}

fn parse_submission(t: Option<&crate::model::Timetable>, data: &serde_json::Map<String, Value>, kind: &str) -> Result<(String, Vec<Vec<u8>>), Option<String>> {
    let one_line = |v: Option<&Value>, n| crate::bugs::one_line_pub(v, n);
    let body = match kind {
        "stop" => {
            let lat = float_of(data.get("lat")).map_err(|_| None)?;
            let lon = float_of(data.get("lon")).map_err(|_| None)?;
            if !(47.0 < lat && lat < 51.0 && 16.0 < lon && lon < 23.5) {
                return Err(Some("That place is outside Slovakia".into()));
            }
            let stop = one_line(data.get("stopName"), 80);
            if stop.is_empty() {
                return Err(Some("The stop needs a name".into()));
            }
            py_object(&[("name", json!(stop)), ("lat", json!(crate::live::round_to(lat, 6))), ("lon", json!(crate::live::round_to(lon, 6)))])
        }
        "trip" => {
            let mut stops: Vec<(String, i64)> = Vec::new();
            let given = match data.get("stops") {
                Some(v) if crate::model::truthy(Some(v)) => v.as_array().cloned().ok_or(None)?,
                _ => Vec::new(),
            };
            for item in &given {
                let pair = item.as_array().filter(|p| p.len() == 2).ok_or(None)?;
                let (sid, hhmm) = (crate::model::text_of(&pair[0]), crate::model::text_of(&pair[1]));
                let parts: Vec<&str> = hhmm.split(':').collect();
                if parts.len() != 2 {
                    return Err(None);
                }
                let h = int_strict(&json!(parts[0])).map_err(|_| None)?;
                let m = int_strict(&json!(parts[1])).map_err(|_| None)?;
                let known = t.is_some_and(|t| t.by_id.contains_key(&sid));
                if !known || !(0..30).contains(&h) || !(0..60).contains(&m) {
                    return Err(Some("Each stop needs a known stop and a time HH:MM".into()));
                }
                stops.push((sid, h * 3600 + m * 60));
            }
            if stops.len() < 2 || stops.len() > 80 || stops.windows(2).any(|w| w[1].1 < w[0].1) {
                return Err(Some("At least two stops, in order of time".into()));
            }
            let mut days: Vec<i64> = Vec::new();
            if let Some(v) = data.get("weekdays").filter(|v| crate::model::truthy(Some(v))) {
                for d in v.as_array().ok_or(None)? {
                    let d = int_strict(d).map_err(|_| None)?;
                    if (0..=6).contains(&d) && !days.contains(&d) {
                        days.push(d);
                    }
                }
            }
            days.sort();
            let line = one_line(data.get("line"), 12);
            if days.is_empty() || line.is_empty() {
                return Err(Some("The line and at least one day are required".into()));
            }
            let stops_json: Vec<Value> = stops.iter().map(|(s, x)| json!([s, x])).collect();
            py_object(&[("line", json!(line)), ("weekdays", json!(days)), ("stops", json!(stops_json)),
                        ("headsign", json!(one_line(data.get("headsign"), 80))), ("operator", json!(one_line(data.get("operator"), 80)))])
        }
        _ => {
            let text = clean(data.get("text"), 2000);
            if text.is_empty() {
                return Err(Some("Say what the problem is".into()));
            }
            py_object(&[("station", json!(clean(data.get("station"), 200))), ("text", json!(text))])
        }
    };
    if data.get("images").and_then(Value::as_array).is_some_and(|a| a.len() > 3) {
        return Err(Some("At most 3 screenshots".into()));
    }
    let shots = crate::bugs::images_pub(data.get("images")).map_err(|e| if e.starts_with(char::is_uppercase) { Some(e) } else { None })?;
    Ok((body, shots))
}

/// POST submissions (hub.submit_submission): a stop, a connection or a problem a rider says the timetable lacks.
pub fn submission(t: Option<&crate::model::Timetable>, raw: &[u8], allow: &mut dyn FnMut(&str, &str) -> bool, ip: &str) -> Result<(u16, Value), String> {
    if !allow("submission", ip) {
        return Ok((429, json!({"error": "Too many submissions, try again later"})));
    }
    let data = body(raw, 18_000_000)?;
    let kind = data.get("kind").and_then(Value::as_str).filter(|k| ["stop", "trip", "problem"].contains(k));
    let name = clean(data.get("name"), 80);
    let Some(kind) = kind.filter(|_| !name.is_empty()) else {
        return Ok((400, json!({"error": "kind (stop, trip or problem) and name are required"})));
    };
    let (stored, shots) = match parse_submission(t, &data, kind) {
        Ok(x) => x,
        Err(message) => return Ok((400, json!({"error": message.unwrap_or_else(|| "Check the details".into())}))),
    };
    let mut id = 0;
    crate::community::write(|c| {
        c.execute("INSERT INTO submissions(created_at, kind, name, email, data) VALUES (?1,?2,?3,?4,?5)",
                  rusqlite::params![now(), kind, name, clean(data.get("email"), 120), stored])?;
        id = c.last_insert_rowid();
        for blob in &shots {
            c.execute("INSERT INTO submission_images(submission_id, created_at, mime, data) VALUES (?1,?2,'image/jpeg',?3)", rusqlite::params![id, now(), blob])?;
        }
        Ok(())
    })?;
    crate::admin::publish("submissions");
    Ok((201, json!({"id": id})))
}
