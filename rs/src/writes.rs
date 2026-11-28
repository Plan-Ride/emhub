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
    let mut delay = now() - scheduled_ms.div_euclid(1000);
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
        if !blocked {
            c.execute(
                "INSERT INTO community_reports(created_at, trip_key, line, stop_index, stop_name, scheduled_ms, delay_s, reporter, platform, kind)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                rusqlite::params![now(), trip_key, clean(data.get("line"), 40), stop_index, clean(data.get("stopName"), 120), scheduled_ms,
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
        c.execute("INSERT INTO crowd_reports(created_at, trip_key, level, reporter) VALUES (?1,?2,?3,?4)", rusqlite::params![now(), key, level, reporter])?;
        Ok(())
    })?;
    Ok((201, json!({"crowd": crowd_now(&key)?})))
}
