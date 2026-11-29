//! The dashboard's map editor (hub.py map_api, MapRoom, map_socket, history_targets, map_conflict, map_todo, snapping,
//! bulk snapping) and the bus links of the Lines tab (links, link_candidates). Saves change the kept build (tt.rs)
//! and the timetable is swapped in; Python is told to read the edits too, for the pages it still serves.

use crate::model::{meters, Timetable, Trip};
use axum::extract::ws::{Message, WebSocket};
use axum::response::Response;
use indexmap::IndexMap;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

type Answer = (u16, Value);

fn err(status: u16, message: &str) -> Answer {
    (status, json!({"error": message}))
}

fn now() -> i64 {
    crate::community::now()
}

fn py_str(v: Option<&Value>) -> String {
    v.map_or_else(|| "None".to_string(), crate::build::py_str)
}

fn truthy(v: Option<&Value>) -> bool {
    crate::model::truthy(v)
}

fn one_line(v: Option<&Value>, n: usize) -> String {
    crate::bugs::one_line_pub(v, n)
}

/// float(x) as Python reads it: Err(Some(message)) is Python's ValueError (400), Err(None) its TypeError (500).
fn py_float(v: Option<&Value>) -> Result<f64, Option<String>> {
    match v {
        Some(Value::Number(n)) => Ok(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::Bool(b)) => Ok(*b as i64 as f64),
        Some(Value::String(s)) => {
            let t = s.trim().to_lowercase();
            match t.as_str() {
                "nan" | "+nan" | "-nan" => Ok(f64::NAN),
                "inf" | "+inf" | "infinity" | "+infinity" => Ok(f64::INFINITY),
                "-inf" | "-infinity" => Ok(f64::NEG_INFINITY),
                x if !x.is_empty() && !x.contains(['i', 'n', 'x']) => x.replace('_', "").parse().map_err(|_| Some(format!("could not convert string to float: '{s}'"))),
                _ => Err(Some(format!("could not convert string to float: '{s}'"))),
            }
        }
        _ => Err(None),
    }
}

// ---- who has the map open, and who saved what (MapRoom, _map_seen, _map_saved)

struct Person {
    name: String,
    tab: String,
    station: Option<String>,
    trip: Option<String>,
    user: i64,
    tx: tokio::sync::mpsc::UnboundedSender<Option<String>>,
}

#[derive(Default)]
struct State {
    people: IndexMap<u64, Person>,
    next: u64,
    seen: HashMap<String, HashMap<&'static str, Instant>>,
    saved: HashMap<(String, String, String), (Instant, String, String)>,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// One save at a time (Python's _map_lock): a save's write and the edits read after it are one step.
fn map_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(Default::default)
}

fn push(message: &Value, skip_tab: Option<&str>) {
    let text = message.to_string();
    for p in state().lock().unwrap().people.values() {
        if Some(p.tab.as_str()) != skip_tab {
            let _ = p.tx.send(Some(text.clone()));
        }
    }
}

fn presence() {
    let editors: Vec<Value> = state().lock().unwrap().people.values().map(|p| json!({"name": p.name, "tab": p.tab, "station": p.station, "trip": p.trip})).collect();
    push(&json!({"type": "presence", "editors": editors}), None);
}

/// Access changed: their dashboards reconnect and are checked again (MapRoom.kick).
pub fn kick(user_id: i64) {
    for p in state().lock().unwrap().people.values() {
        if p.user == user_id {
            let _ = p.tx.send(None);
        }
    }
}

fn map_loaded(tab: &str, kind: &'static str) {
    if tab.is_empty() {
        return;
    }
    let mut s = state().lock().unwrap();
    if s.seen.len() > 500 {
        s.seen.clear();
    }
    s.seen.entry(tab.to_string()).or_default().insert(kind, Instant::now());
}

fn kind_of(table: &str) -> &'static str {
    if ["map_stops", "map_stations", "map_children"].contains(&table) { "station" } else { "trip" }
}

/// Who changed one of these rows since this tab last loaded it (map_conflict).
fn conflict(tab: &str, targets: &[(String, String, String)]) -> Option<String> {
    let s = state().lock().unwrap();
    let seen = s.seen.get(tab);
    for target in targets {
        if let Some((at, by_tab, who)) = s.saved.get(target) {
            let loaded = seen.and_then(|x| x.get(kind_of(&target.0)));
            if by_tab != tab && loaded.is_some_and(|l| at > l) {
                return Some(who.clone());
            }
        }
    }
    None
}

// ---- the rows a save changes, for the history (history_targets, map_row, undo_map_change)

const MAP_TABLES: [(&str, &str); 7] = [("map_stops", "station_id"), ("map_stations", "station_id"), ("map_children", "child_id"), ("map_segments", "segment"),
                                       ("map_vias", "segment"), ("map_routes", "route_key"), ("map_ways", "way_key")];

fn trip_index(t: &Timetable, trip_id: &str) -> Result<Option<u32>, String> {
    let (feed, rest) = trip_id.split_once(':').ok_or("not enough values to unpack (expected 2, got 1)")?;
    let tid = rest.rsplit_once(':').map_or(rest, |x| x.0);
    Ok(t.trip_index.get(&(feed.to_string(), tid.to_string())).copied().filter(|_| feed != "extra"))
}

/// The way a trip belongs to, whose stops the editor can set (Timetable.route_key).
fn route_key(t: &Timetable, trip_id: &str) -> Result<Option<String>, String> {
    Ok(trip_index(t, trip_id)?.and_then(|i| t.map().route_keys.get(i as usize).cloned().flatten()))
}

/// (line, headsign, operator) of the trip as the timetable has it (own_trip).
fn own_trip(t: &Timetable, trip_id: &str) -> Option<(String, String, String)> {
    let i = trip_index(t, trip_id).ok()??;
    Some(t.map().own.get(&i).cloned().unwrap_or_else(|| { let x = &t.trips[i as usize]; (x.2.clone(), x.3.clone(), x.4.clone()) }))
}

fn trip_id_ok(id: &str) -> bool {
    // [^:]+:.+:\d{8}
    let Some((feed, rest)) = id.split_once(':') else { return false };
    let Some((mid, day)) = rest.rsplit_once(':') else { return false };
    !feed.is_empty() && !mid.is_empty() && day.len() == 8 && day.bytes().all(|b| b.is_ascii_digit())
}

fn way_edit_key(t: &Timetable, data: &Map<String, Value>) -> Option<String> {
    let trip_id = data.get("trip").filter(|v| truthy(Some(v))).map(crate::build::py_str).unwrap_or_default();
    if !trip_id_ok(&trip_id) {
        return None;
    }
    let own = own_trip(t, &trip_id)?;
    if data.get("scope").and_then(Value::as_str) == Some("line") {
        Some(format!("l:{}|{}", own.2, own.0))
    } else {
        route_key(t, &trip_id).ok().flatten()
    }
}

fn history_targets(t: &Timetable, route: &str, data: &Map<String, Value>) -> Vec<(String, String, String)> {
    let seg = format!("{}>{}", py_str(data.get("from")), py_str(data.get("to")));
    let row = |table: &str, col: &str, key: String| vec![(table.to_string(), col.to_string(), key)];
    match route {
        "stop" | "stop/reset" => row("map_stops", "station_id", py_str(data.get("id"))),
        "station" => row("map_stations", "station_id", py_str(data.get("id"))),
        "child" | "child/remove" => row("map_children", "child_id", py_str(data.get("child"))),
        "segment" | "segment/reset" => row("map_segments", "segment", seg),
        "snap" if truthy(data.get("from")) => row("map_segments", "segment", seg),
        "via" => row("map_vias", "segment", seg),
        "route" => route_key(t, &data.get("trip").filter(|v| truthy(Some(v))).map(crate::build::py_str).unwrap_or_default()).ok().flatten()
            .map_or_else(Vec::new, |k| row("map_routes", "route_key", k)),
        "way" => way_edit_key(t, data).map_or_else(Vec::new, |k| row("map_ways", "way_key", k)),
        _ => Vec::new(),
    }
}

fn map_row(conn: &Connection, table: &str, col: &str, key: &str) -> Result<Option<Map<String, Value>>, String> {
    crate::admin::rows(conn, &format!("SELECT * FROM {table} WHERE {col}=?1"), &[&key]).map(|r| r.into_iter().next())
}

fn dumps(row: &Option<Map<String, Value>>) -> Option<String> {
    row.as_ref().map(|r| crate::writes::py_dumps(&Value::Object(r.clone())))
}

fn undo_change(conn: &Connection, entry: &Map<String, Value>) -> Result<(), String> {
    let (table, col) = (crate::model::text_of(&entry["tbl"]), crate::model::text_of(&entry["key_col"]));
    if !MAP_TABLES.iter().any(|(t, c)| *t == table && *c == col) {
        return Err("Not a map table".into());
    }
    let e = |x: rusqlite::Error| x.to_string();
    let key = crate::model::text_of(&entry["key"]);
    conn.execute(&format!("DELETE FROM {table} WHERE {col}=?1"), [&key]).map_err(e)?;
    if let Some(Value::Object(before)) = entry.get("before").and_then(Value::as_str).and_then(|b| serde_json::from_str::<Value>(b).ok()) {
        let cols: Vec<&String> = before.keys().filter(|c| !c.is_empty() && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')).collect();
        let values: Vec<rusqlite::types::Value> = cols.iter().map(|c| match &before[*c] {
            Value::Null => rusqlite::types::Value::Null,
            Value::Number(n) if n.is_i64() => n.as_i64().unwrap().into(),
            Value::Number(n) => n.as_f64().unwrap_or(0.0).into(),
            Value::String(s) => s.clone().into(),
            other => other.to_string().into(),
        }).collect();
        conn.execute(&format!("INSERT INTO {table}({}) VALUES ({})", cols.iter().map(|c| c.as_str()).collect::<Vec<_>>().join(","), vec!["?"; cols.len()].join(",")),
                     rusqlite::params_from_iter(values)).map_err(e)?;
    }
    conn.execute("UPDATE map_history SET undone_at=?1 WHERE id=?2", rusqlite::params![now(), entry["id"].as_i64()]).map_err(e)?;
    Ok(())
}

// ---- what the map shows (Timetable.stations_in, station_detail, serving, line_routes, trip_shape; map_todo)

fn zfill(s: &str, n: usize) -> String {
    let len = s.chars().count();
    if len >= n {
        return s.to_string();
    }
    let (sign, rest) = match s.chars().next() { Some(c @ ('+' | '-')) => (c.to_string(), &s[1..]), _ => (String::new(), s) };
    format!("{sign}{}{rest}", "0".repeat(n - len))
}

fn serving(t: &Timetable, s: u32) -> Value {
    let mut lines: IndexMap<String, BTreeSet<String>> = IndexMap::new();
    let mut platforms: BTreeSet<String> = BTreeSet::new();
    let mut ways: IndexMap<String, (BTreeSet<String>, IndexMap<String, i64>, i64)> = IndexMap::new();
    for &(ti, k) in &t.stops_at[s as usize] {
        let trip = &t.trips[ti as usize];
        let k = k as usize;
        if k < trip.7.len() - 1 {
            let head = if trip.3.is_empty() { t.names[trip.7[trip.7.len() - 1] as usize].clone() } else { trip.3.clone() };
            lines.entry(trip.2.clone()).or_default().insert(head.clone());
            let way = ways.entry(t.names[trip.7[k + 1] as usize].clone()).or_default();
            way.0.insert(trip.2.clone());
            *way.1.entry(head).or_insert(0) += 1;
            way.2 += 1;
        }
        if !trip.10[k].is_empty() {
            platforms.insert(trip.10[k].clone());
        }
    }
    let order = |x: &str| (x.chars().count() > 3, zfill(x, 6));
    let mut ways: Vec<(String, (BTreeSet<String>, IndexMap<String, i64>, i64))> = ways.into_iter().collect();
    ways.sort_by_key(|w| -w.1 .2);
    let directions: Vec<Value> = ways.into_iter().take(12).map(|(next, (ls, heads, trips))| {
        let mut ls: Vec<String> = ls.into_iter().collect();
        ls.sort_by_key(|x| order(x));
        let mut heads: Vec<(String, i64)> = heads.into_iter().collect();
        heads.sort_by_key(|h| -h.1);
        json!({"next": next, "lines": ls, "trips": trips, "headsigns": heads.into_iter().take(8).map(|h| h.0).collect::<Vec<_>>()})
    }).collect();
    let mut lines: Vec<(String, BTreeSet<String>)> = lines.into_iter().collect();
    lines.sort_by_key(|l| order(&l.0));
    let mut platforms: Vec<String> = platforms.into_iter().collect();
    platforms.sort_by_key(|p| zfill(p, 4));
    json!({"lines": lines.into_iter().map(|(l, h)| json!({"line": l, "headsigns": h.into_iter().take(3).collect::<Vec<_>>()})).collect::<Vec<_>>(),
           "platforms": platforms, "directions": directions})
}

fn with_info(mut base: Value, info: &Value) -> Value {
    if let (Value::Object(b), Value::Object(i)) = (&mut base, info) {
        for (k, v) in i {
            b.insert(k.clone(), v.clone());
        }
    }
    base
}

fn station_detail(t: &Timetable, s: u32) -> Value {
    let mut out = t.station_json(s);
    let parent = t.parent_of.get(&s).map(|(p, info)| with_info(t.station_json(*p), info));
    let children: Vec<Value> = t.children.get(&s).into_iter().flatten().map(|(c, info)| {
        let mut v = with_info(t.station_json(*c), info);
        v["serving"] = serving(t, *c);
        v
    }).collect();
    for (k, v) in [("places", json!(t.places.get(&s).cloned().unwrap_or_default())), ("zone", t.zones.get(&s).cloned().unwrap_or(Value::Null)),
                   ("central", json!(t.central.contains(&s))), ("serving", serving(t, s)), ("moved", json!(t.map().moved.contains(&t.station_ids[s as usize]))),
                   ("deleted", json!(t.deleted.contains(&s))), ("timetableName", t.map().orig_names.get(&s).map_or(Value::Null, |n| json!(n))),
                   ("parent", parent.unwrap_or(Value::Null)), ("children", json!(children))] {
        out[k] = v;
    }
    out
}

fn stations_in(t: &Timetable, bx: (f64, f64, f64, f64)) -> Vec<Value> {
    let (south, west, north, east) = bx;
    let mut out: Vec<(i64, Value)> = Vec::new();
    for s in 0..t.names.len() as u32 {
        let Some((lat, lon)) = t.point(s) else { continue };
        if !(south <= lat && lat <= north && west <= lon && lon <= east) {
            continue;
        }
        let mut row = t.station_json(s);
        row["weight"] = json!(t.weight[s as usize]);
        row["moved"] = json!(t.map().moved.contains(&t.station_ids[s as usize]));
        if let Some(p) = t.places.get(&s) {
            row["places"] = json!(p);
        }
        if let Some(z) = t.zones.get(&s) {
            row["zone"] = z.clone();
        }
        if t.central.contains(&s) {
            row["central"] = json!(true);
        }
        if let Some((p, _)) = t.parent_of.get(&s) {
            row["parent"] = json!(t.station_ids[*p as usize]);
        }
        if t.deleted.contains(&s) {
            row["deleted"] = json!(true);
        }
        out.push((t.weight[s as usize], row));
    }
    out.sort_by_key(|r| -r.0);
    out.into_iter().take(4000).map(|r| r.1).collect()
}

fn next_day(t: &Timetable, trip: &Trip, today: i64) -> String {
    let days = if trip.6 >= 0 { t.services.get(trip.6 as usize) } else { None };
    let n = days.and_then(|d| d.iter().filter(|&&d| d >= today).min().copied()).or_else(|| days.and_then(|d| d.iter().max().copied())).unwrap_or(today);
    (t.first_day + chrono::Duration::days(n)).format("%Y%m%d").to_string()
}

fn today(t: &Timetable) -> i64 {
    t.day_number(crate::model::local_date(now()))
}

fn line_routes(t: &Timetable, line: &str) -> Vec<Value> {
    let want = crate::text::line_key(line);
    if want.is_empty() {
        return Vec::new();
    }
    let today = today(t);
    let mut groups: IndexMap<(String, Vec<u32>), Vec<usize>> = IndexMap::new();
    for (i, trip) in t.trips.iter().enumerate() {
        if crate::text::line_key(&trip.2) == want {
            groups.entry((trip.0.clone(), trip.7.clone())).or_default().push(i);
        }
    }
    if groups.is_empty() {
        static SPLIT: OnceLock<regex::Regex> = OnceLock::new();
        let split = SPLIT.get_or_init(|| regex::Regex::new(r"\s*(?:→|->|>|\s-\s)\s*").unwrap());
        let parts: Vec<&str> = split.split(line).filter(|p| !p.trim().is_empty()).take(2).collect();
        let groups_old = crate::query::Groups::old_apps();
        let ends: Vec<HashSet<u32>> = parts.iter().map(|p| crate::query::search(t, p, 6, &groups_old, false).iter()
            .filter_map(|x| x["id"].as_str().and_then(|id| t.by_id.get(id).copied())).collect()).collect();
        if parts.is_empty() || ends.iter().any(HashSet::is_empty) {
            return Vec::new();
        }
        for (i, trip) in t.trips.iter().enumerate() {
            let st = &trip.7;
            if let Some(first) = st.iter().position(|s| ends[0].contains(s)) {
                if ends.len() == 1 || st[first + 1..].iter().any(|s| ends[1].contains(s)) {
                    groups.entry((trip.0.clone(), st.clone())).or_default().push(i);
                }
            }
        }
    }
    let mut out: Vec<Value> = groups.into_iter().map(|((_, stops), indexes)| {
        let trip = &t.trips[indexes[0]];
        let (a, b) = (t.names[stops[0] as usize].clone(), t.names[stops[stops.len() - 1] as usize].clone());
        json!({"tripId": format!("{}:{}:{}", trip.0, trip.1, next_day(t, trip, today)), "line": trip.2,
               "headsign": if trip.3.is_empty() { b.clone() } else { trip.3.clone() }, "hidden": t.map().never >= 0 && trip.6 == t.map().never,
               "from": a, "to": b, "stops": stops.len(), "trips": indexes.len(), "operator": trip.4})
    }).collect();
    out.sort_by(|x, y| (-x["trips"].as_i64().unwrap(), x["from"].as_str(), x["to"].as_str()).cmp(&(-y["trips"].as_i64().unwrap(), y["from"].as_str(), y["to"].as_str())));
    out.truncate(60);
    out
}

fn positions_of(t: &Timetable, s: u32) -> Vec<(f64, f64)> {
    let mut out: Vec<(Option<f64>, Option<f64>)> = t.places.get(&s).into_iter().flatten().map(|p| (p.get("lat").and_then(Value::as_f64), p.get("lon").and_then(Value::as_f64))).collect();
    out.extend(t.children.get(&s).into_iter().flatten().map(|(c, _)| (t.lat[*c as usize], t.lon[*c as usize])));
    out.push((t.lat[s as usize], t.lon[s as usize]));
    out.into_iter().filter_map(|(a, b)| Some((a?, b?))).collect()
}

fn traced(t: &Timetable, key: &str) -> Option<Vec<(f64, f64)>> {
    let traces = t.traces();
    let p = traces.segments.get(key)?.as_array().filter(|p| !p.is_empty())?;
    Some(p.iter().map(|q| (q[0].as_f64().unwrap_or(f64::NAN), q[1].as_f64().unwrap_or(f64::NAN))).collect())
}

fn fits_trace(t: &Timetable, a: u32, b: u32, trip: &Trip, k: usize) -> bool {
    let Some(tr) = traced(t, &format!("{}>{}", t.station_ids[a as usize], t.station_ids[b as usize])) else { return false };
    let fits = |s: u32, at: (f64, f64), end: (f64, f64)| {
        let mine = meters(at.0, at.1, end.0, end.1);
        let others: Vec<f64> = positions_of(t, s).into_iter().filter(|p| *p != at).map(|p| meters(p.0, p.1, end.0, end.1)).collect();
        mine <= 60.0 || others.is_empty() || others.iter().cloned().fold(f64::INFINITY, f64::min) + 20.0 > mine
    };
    let (pa, pb) = (crate::live::position_for(t, a, &trip.2, trip, k), crate::live::position_for(t, b, &trip.2, trip, k + 1));
    fits(a, pa, tr[0]) && fits(b, pb, tr[tr.len() - 1])
}

fn trip_shape(t: &Timetable, trip_id: &str) -> Result<Option<Value>, String> {
    let Some(mut trip) = crate::query::trip(t, trip_id)? else { return Ok(None) };
    let key = route_key(t, trip_id)?;
    trip["routeKey"] = json!(key);
    if let Some(own) = own_trip(t, trip_id) {
        trip["timetable"] = json!({"line": own.0, "headsign": own.1, "operator": own.2});
        let edit = |k: &str| t.map().ways.get(k).filter(|w| !w.is_empty()).map_or(json!({}), |w| Value::Object(w.clone()));
        trip["wayEdit"] = key.as_deref().map_or(json!({}), edit);
        trip["lineEdit"] = edit(&format!("l:{}|{}", own.2, own.0));
    }
    trip["ownStops"] = json!(key.as_ref().is_some_and(|k| t.map().routes.contains(k)));
    let (feed, rest) = trip_id.split_once(':').unwrap();
    let (tid, day) = rest.rsplit_once(':').unwrap();
    let index = t.trip_index[&(feed.to_string(), tid.to_string())];
    let day = t.day_number(chrono::NaiveDate::parse_from_str(day, "%Y%m%d").map_err(|e| e.to_string())?);
    let mut runs: Vec<u32> = Vec::new();
    for (_, _, td, _) in t.through(index, day) {
        if !runs.contains(&td) {
            runs.push(td);
        }
    }
    let mut segments = Vec::new();
    for x in runs {
        let tr = &t.trips[x as usize];
        for k in 0..tr.7.len().saturating_sub(1) {
            let (a, b) = (tr.7[k], tr.7[k + 1]);
            let points: Vec<Value> = if t.point(a).is_some() && t.point(b).is_some() {
                crate::live::segment_points(t, a, b, tr, k).into_iter().map(|p| json!([p.0, p.1])).collect()
            } else {
                Vec::new()
            };
            let key = format!("{}>{}", t.station_ids[a as usize], t.station_ids[b as usize]);
            segments.push(json!({"from": t.station_ids[a as usize], "to": t.station_ids[b as usize], "points": points,
                                 "traced": fits_trace(t, a, b, tr, k), "via": t.traces().vias.get(&key).cloned().unwrap_or(json!([]))}));
        }
    }
    trip["segments"] = json!(segments);
    Ok(Some(trip))
}

fn todo(t: &Timetable) -> Value {
    static CACHE: OnceLock<Mutex<Option<(i64, Instant, Value)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let key = t.map().built as i64;
    if let Some((k, at, v)) = cache.lock().unwrap().as_ref() {
        if *k == key && at.elapsed().as_secs() < 600 {
            return v.clone();
        }
    }
    let today = today(t);
    let m = t.map();
    let tr = t.traces();
    let is_traced = |k: &str| tr.db.contains_key(k) || m.rail.contains(k);
    let mut uses: IndexMap<(u32, u32), i64> = IndexMap::new();
    let mut first_trip: HashMap<(i64, u32, u32), usize> = HashMap::new(); // (0 stop | 1 pair, a, b)
    let mut unplaced: IndexMap<u32, i64> = IndexMap::new();
    for (i, trip) in t.trips.iter().enumerate() {
        let st = &trip.7;
        for &a in st {
            if t.lat[a as usize].is_none() {
                *unplaced.entry(a).or_insert(0) += 1;
                first_trip.entry((0, a, 0)).or_insert(i);
            }
        }
        for w in st.windows(2) {
            if t.lat[w[0] as usize].is_none() || t.lat[w[1] as usize].is_none() {
                continue;
            }
            *uses.entry((w[0], w[1])).or_insert(0) += 1;
            first_trip.entry((1, w[0], w[1])).or_insert(i);
        }
    }
    let trip_ref = |i: usize, v: &mut Value| {
        let trip = &t.trips[i];
        v["tripId"] = json!(format!("{}:{}:{}", trip.0, trip.1, next_day(t, trip, today)));
        v["line"] = json!(trip.2);
        v["operator"] = json!(trip.4);
    };
    let id = |s: u32| t.station_ids[s as usize].clone();
    let mut straight: Vec<(i64, (u32, u32))> = uses.iter().filter(|(p, _)| !is_traced(&format!("{}>{}", id(p.0), id(p.1)))).map(|(p, n)| (*n, *p)).collect();
    let straight_count = straight.len();
    straight.sort_by(|a, b| b.cmp(a));
    straight.truncate(150);
    let mut detours: Vec<(f64, u32, u32, i64, i64)> = Vec::new();
    for (seg, points) in &t.traces().db {
        let Some(points) = points.as_array().filter(|p| p.len() >= 2) else { continue };
        let Some((a, b)) = seg.split_once('>') else { continue };
        let (Some(&a), Some(&b)) = (t.by_id.get(a), t.by_id.get(b)) else { continue };
        let (Some(pa), Some(pb)) = (t.point(a), t.point(b)) else { continue };
        let direct = meters(pa.0, pa.1, pb.0, pb.1);
        let length = points.windows(2).fold(0.0, |s, w| s + meters(w[0][0].as_f64().unwrap_or(0.0), w[0][1].as_f64().unwrap_or(0.0), w[1][0].as_f64().unwrap_or(0.0), w[1][1].as_f64().unwrap_or(0.0)));
        if length > 3.0 * direct + 400.0 {
            detours.push((crate::live::round_to(length / direct.max(1.0), 1), a, b, uses.get(&(a, b)).copied().unwrap_or(0), length as i64));
        }
    }
    detours.sort_by_key(|d| -d.3);
    let detour_count = detours.len();
    let mut un: Vec<(u32, i64)> = unplaced.iter().map(|(s, n)| (*s, *n)).collect();
    un.sort_by_key(|u| -u.1);
    let result = json!({
        "unplaced": un.iter().take(100).map(|&(s, n)| { let mut v = json!({"id": id(s), "name": t.names[s as usize], "uses": n}); trip_ref(first_trip[&(0, s, 0)], &mut v); v }).collect::<Vec<_>>(),
        "straight": straight.iter().map(|&(n, (a, b))| { let mut v = json!({"from": id(a), "to": id(b), "fromName": t.names[a as usize], "toName": t.names[b as usize], "uses": n}); trip_ref(first_trip[&(1, a, b)], &mut v); v }).collect::<Vec<_>>(),
        "detours": detours.iter().take(100).map(|&(ratio, a, b, n, length)| {
            let mut v = json!({"from": id(a), "to": id(b), "fromName": t.names[a as usize], "toName": t.names[b as usize], "uses": n, "times": ratio, "meters": length});
            if let Some(&i) = first_trip.get(&(1, a, b)) { trip_ref(i, &mut v); }
            v
        }).collect::<Vec<_>>(),
        "counts": {"unplaced": unplaced.len(), "straight": straight_count, "detours": detour_count},
    });
    *cache.lock().unwrap() = Some((key, Instant::now(), result.clone()));
    result
}

fn bbox(q: &HashMap<String, String>) -> Result<(f64, f64, f64, f64), String> {
    let text = q.get("bbox").cloned().unwrap_or_default();
    let parts: Vec<&str> = text.split(',').collect();
    let mut v = Vec::new();
    for p in &parts {
        v.push(py_float(Some(&json!(p))).map_err(|e| e.unwrap_or_default())?);
    }
    match v.as_slice() {
        [a, b, c, d] => Ok((*a, *b, *c, *d)),
        x if x.len() < 4 => Err(format!("not enough values to unpack (expected 4, got {})", x.len())),
        _ => Err("too many values to unpack (expected 4)".into()),
    }
}

fn bulk() -> &'static Mutex<Map<String, Value>> {
    static B: OnceLock<Mutex<Map<String, Value>>> = OnceLock::new();
    B.get_or_init(|| Mutex::new(json!({"running": false}).as_object().unwrap().clone()))
}

fn own_router() -> bool {
    let url = valhalla_url();
    url != "off" && !url.contains("valhalla1.openstreetmap.de")
}

fn bulk_limit() -> i64 {
    if own_router() { 20_000 } else { 600 }
}

/// GET map/* (not live): (status, answer).
pub fn get(t: &Timetable, route: &str, q: &HashMap<String, String>, tab: &str, gps: Option<&crate::live::Gps>) -> Result<Answer, String> {
    Ok(match route {
        "stations" => (200, json!({"stations": stations_in(t, bbox(q)?)})),
        "lines" => (200, json!({"routes": line_routes(t, q.get("q").map(String::as_str).unwrap_or(""))})),
        "todo" => (200, todo(t)),
        "history" => {
            let conn = crate::admin::open()?;
            let mut rows = crate::admin::rows(&conn, "SELECT id, created_at, username, action, tbl, key, undone_at FROM map_history ORDER BY id DESC LIMIT 200", &[])?;
            for r in rows.iter_mut() {
                let key = crate::model::text_of(&r["key"]);
                let what: Vec<String> = key.split('>').map(|x| t.by_id.get(x).map_or_else(|| x.to_string(), |&s| t.names[s as usize].clone())).collect();
                r.insert("what".into(), json!(what.join(" → ")));
            }
            (200, json!({"history": rows}))
        }
        "bulk" => {
            let ops: BTreeSet<&str> = t.trips.iter().map(|x| x.4.as_str()).filter(|o| !o.is_empty()).collect();
            let mut status = bulk().lock().unwrap().clone();
            status.insert("limit".into(), json!(bulk_limit()));
            (200, json!({"status": status, "operators": ops}))
        }
        "vehicles" => {
            let reported = crate::community::reported_since(now() - 45 * 60)?;
            let mut cache: HashMap<String, Option<Value>> = HashMap::new();
            let mut delay_of = |keys: &[String]| -> Option<Value> {
                for k in keys.iter().filter(|k| reported.contains(*k)) {
                    let d = cache.entry(k.clone()).or_insert_with(|| crate::community::trip_delay(k).ok().flatten()).clone();
                    if d.as_ref().is_some_and(|d| truthy(Some(d))) {
                        return d;
                    }
                }
                None
            };
            let empty = crate::live::gps_from_json(&Value::Null);
            let v = crate::live::vehicles(t, now(), bbox(q)?, &mut delay_of, gps.unwrap_or(&empty), false);
            (200, json!({"vehicles": v, "at": now()}))
        }
        "station" => match t.by_id.get(q.get("id").map(String::as_str).unwrap_or("")) {
            Some(&s) => {
                map_loaded(tab, "station");
                (200, station_detail(t, s))
            }
            None => err(404, "No such stop"),
        },
        "trip" => {
            let id = q.get("id").cloned().unwrap_or_default();
            let shape = if trip_id_ok(&id) { trip_shape(t, &id)? } else { None };
            if q.get("peek").is_none_or(|p| p.is_empty()) {
                map_loaded(tab, "trip");
            }
            shape.map_or_else(|| err(404, "No such trip"), |s| (200, s))
        }
        _ => err(404, "Not found"),
    })
}

// ---- saves

fn platform_fields(p: &Map<String, Value>) -> Value {
    let lines_of = |v: Option<&Value>| -> Vec<String> {
        let items: Vec<String> = match v {
            Some(Value::Array(a)) => a.iter().map(|x| one_line(Some(x), 12)).collect(),
            other => {
                let text = other.filter(|v| truthy(Some(v))).map(crate::build::py_str).unwrap_or_default();
                text.split(|c: char| c == ',' || c.is_whitespace()).map(|x| one_line(Some(&json!(x)), 12)).collect()
            }
        };
        items.into_iter().filter(|x| !x.is_empty()).take(200).collect()
    };
    let mut directions = Vec::new();
    for d in p.get("directions").and_then(Value::as_array).into_iter().flatten().take(20) {
        let empty = Map::new();
        let d = d.as_object().unwrap_or(&empty);
        let lines = lines_of(d.get("lines"));
        let towards: Vec<String> = match d.get("towards") {
            Some(Value::Array(a)) => a.iter().map(|x| one_line(Some(x), 60)).collect(),
            other => other.filter(|v| truthy(Some(v))).map(crate::build::py_str).unwrap_or_default().split(';').map(|x| one_line(Some(&json!(x)), 60)).collect(),
        };
        let towards: Vec<String> = towards.into_iter().filter(|x| !x.is_empty()).take(30).collect();
        if !lines.is_empty() || !towards.is_empty() {
            directions.push(json!({"name": one_line(d.get("name"), 60), "lines": lines, "towards": towards}));
        }
    }
    let lines: Vec<String> = if directions.is_empty() {
        lines_of(p.get("lines"))
    } else {
        let mut seen = Vec::new();
        for d in &directions {
            for x in d["lines"].as_array().unwrap() {
                let x = x.as_str().unwrap().to_string();
                if !seen.contains(&x) {
                    seen.push(x);
                }
            }
        }
        seen
    };
    json!({"label": one_line(p.get("label"), 60), "platform": one_line(p.get("platform"), 12), "lines": lines, "directions": directions})
}

/// Err(Some): Python's ValueError (400), Err(None): any other error (500).
fn clean_place(p: &Value) -> Result<Value, Option<String>> {
    let p = p.as_object().ok_or(None)?;
    let (lat, lon) = (py_float(Some(p.get("lat").ok_or(None)?))?, py_float(Some(p.get("lon").ok_or(None)?))?);
    if !(47.0 < lat && lat < 51.0 && 16.0 < lon && lon < 23.5) {
        return Err(Some("A place is outside Slovakia".into()));
    }
    let mut out = json!({"lat": crate::live::round_to(lat, 6), "lon": crate::live::round_to(lon, 6)});
    if let Value::Object(f) = platform_fields(p) {
        for (k, v) in f {
            out[k] = v;
        }
    }
    Ok(out)
}

fn clean_zone(z: Option<&Value>) -> Result<Value, Option<String>> {
    let Some(z) = z.filter(|z| truthy(Some(z))) else { return Ok(Value::Null) };
    let zo = z.as_object().ok_or(None)?;
    if zo.get("type").and_then(Value::as_str) == Some("circle") {
        let c = clean_place(z)?;
        let r = zo.get("radius").filter(|v| truthy(Some(v))).map_or(Ok(100), |v| match v {
            Value::Number(n) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64)),
            Value::String(s) => s.trim().parse::<i64>().map_err(|_| Some(format!("invalid literal for int() with base 10: '{s}'"))),
            Value::Bool(b) => Ok(*b as i64),
            _ => Err(None),
        })?;
        return Ok(json!({"type": "circle", "lat": c["lat"], "lon": c["lon"], "radius": r.clamp(10, 3000)}));
    }
    let mut points = Vec::new();
    for p in zo.get("points").and_then(Value::as_array).into_iter().flatten().take(300) {
        let a = p.as_array().ok_or(None)?;
        let c = clean_place(&json!({"lat": a.first().ok_or(None)?, "lon": a.get(1).ok_or(None)?}))?;
        points.push(json!([c["lat"], c["lon"]]));
    }
    if points.len() < 3 {
        return Err(Some("A zone needs at least 3 points".into()));
    }
    Ok(json!({"type": "polygon", "points": points}))
}

fn bad(e: Option<String>) -> Answer {
    match e {
        Some(m) => err(400, &m),
        None => err(500, "Server error"),
    }
}

/// What Python is asked to do so its own timetable (pages it still serves) has the edit too.
fn tell_python(apply: &[&str], rebuild: bool) -> Value {
    json!({"path": "/internal/reload", "kind": "map-edits", "apply": apply, "rebuild": rebuild})
}

/// POST map/* (not snap or bulk, which go to the routers): the change, then the timetable swapped in.
/// (status, answer, what was changed for the others on the map, requests for Python).
pub fn post(t: &Timetable, user: &Map<String, Value>, route: &str, data: &Map<String, Value>) -> Result<(Answer, Option<Value>, Vec<Value>), String> {
    let conn = crate::admin::open()?;
    let e = |x: rusqlite::Error| x.to_string();
    let username = crate::model::text_of(user.get("username").unwrap_or(&Value::Null));
    let holder = crate::tt::holder().ok_or("no timetable")?;
    let edit = |f: &dyn Fn(&mut crate::build::Build)| -> Result<Arc<Timetable>, String> {
        holder.edit(|b| f(b))?.map(|(_, t)| t).ok_or_else(|| "Timetable is loading, try again in a minute".to_string())
    };
    let sid_of = |v: Option<&Value>| t.by_id.get(&py_str(v)).copied();
    let undo_route = route.strip_prefix("history/").and_then(|r| r.strip_suffix("/undo")).filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if route == "stop" || route == "stop/reset" {
        let Some(s) = sid_of(data.get("id")) else { return Ok((err(404, "No such stop"), None, vec![])) };
        let sid = t.station_ids[s as usize].clone();
        let old: Option<(Option<f64>, Option<f64>)> = conn.query_row("SELECT orig_lat, orig_lon FROM map_stops WHERE station_id=?1", [&sid], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(e)?;
        let place = if route == "stop/reset" {
            conn.execute("DELETE FROM map_stops WHERE station_id=?1", [&sid]).map_err(e)?;
            old.filter(|o| o.0.is_some())
        } else {
            let (lat, lon) = match (py_float(data.get("lat")), py_float(data.get("lon"))) {
                (Ok(a), Ok(b)) => (a, b),
                (Err(x), _) | (_, Err(x)) => return Ok((bad(x), None, vec![])),
            };
            if !(47.0 < lat && lat < 51.0 && 16.0 < lon && lon < 23.5) {
                return Ok((err(400, "That's outside Slovakia"), None, vec![]));
            }
            let orig = old.unwrap_or((t.lat[s as usize], t.lon[s as usize]));
            conn.execute("INSERT INTO map_stops(station_id, name, lat, lon, orig_lat, orig_lon, updated_by, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)
                          ON CONFLICT(station_id) DO UPDATE SET lat=excluded.lat, lon=excluded.lon, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                         rusqlite::params![sid, t.names[s as usize], lat, lon, orig.0, orig.1, username, now()]).map_err(e)?;
            Some((Some(lat), Some(lon)))
        };
        let t = edit(&|b| if let Some((la, lo)) = place { b.set_position(s as usize, la, lo) })?;
        return Ok(((200, t.station_json(s)), Some(json!({"station": sid})), vec![tell_python(&[], true)]));
    }
    if let Some(n) = undo_route {
        let Some(entry) = crate::admin::rows(&conn, "SELECT * FROM map_history WHERE id=?1", &[&n.parse::<i64>().unwrap_or(-1)])?.into_iter().next() else {
            return Ok((err(404, "No such change"), None, vec![]));
        };
        if truthy(entry.get("undone_at")) {
            return Ok((err(409, "Already undone"), None, vec![]));
        }
        let (tbl, col, key) = (crate::model::text_of(&entry["tbl"]), crate::model::text_of(&entry["key_col"]), crate::model::text_of(&entry["key"]));
        let newer = if MAP_TABLES.iter().any(|(a, c)| *a == tbl && *c == col) { map_row(&conn, &tbl, &col, &key)? } else { None };
        if dumps(&newer) != entry.get("after").and_then(Value::as_str).map(str::to_string) {
            return Ok((err(409, "Changed again since: undo the newer change first"), None, vec![]));
        }
        if let Err(m) = undo_change(&conn, &entry) {
            return Ok((err(400, &m), None, vec![]));
        }
        edit(&|b| {
            b.apply_station_edits();
            b.apply_routes();
        })?;
        let stop = tbl == "map_stops";
        if stop {
            crate::tt::request_rebuild(); // a stop's place is used across the timetable
        }
        let seg = key.contains('>');
        return Ok(((200, json!({"ok": true})), Some(json!({"segment": if seg { json!(key) } else { Value::Null }, "station": if seg { Value::Null } else { json!(key) }})),
                   vec![tell_python(&["stations", "routes"], stop)]));
    }
    if route == "station" {
        let Some(s) = sid_of(data.get("id")) else { return Ok((err(404, "No such stop"), None, vec![])) };
        let sid = t.station_ids[s as usize].clone();
        let row: Option<String> = conn.query_row("SELECT data FROM map_stations WHERE station_id=?1", [&sid], |r| r.get(0)).optional().map_err(e)?;
        let mut current: Map<String, Value> = row.and_then(|d| serde_json::from_str::<Value>(&d).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let own_name = t.map().orig_names.get(&s).cloned().unwrap_or_else(|| t.names[s as usize].clone());
        if data.contains_key("rename") {
            let name = one_line(data.get("rename"), 80);
            current.insert("rename".into(), json!(if name == own_name { String::new() } else { name }));
        }
        if data.contains_key("deleted") {
            current.insert("deleted".into(), json!(truthy(data.get("deleted"))));
        }
        if data.contains_key("places") {
            let given = match &data["places"] {
                v if !truthy(Some(v)) => Vec::new(),
                Value::Array(a) => a.clone(),
                _ => return Ok((err(500, "Server error"), None, vec![])),
            };
            let mut places = Vec::new();
            for p in given {
                match clean_place(&p) {
                    Ok(p) => places.push(p),
                    Err(x) => return Ok((bad(x), None, vec![])),
                }
            }
            places.truncate(100);
            current.insert("places".into(), json!(places));
        }
        if data.contains_key("zone") {
            match clean_zone(data.get("zone")) {
                Ok(z) => current.insert("zone".into(), z),
                Err(x) => return Ok((bad(x), None, vec![])),
            };
        }
        if data.contains_key("central") {
            current.insert("central".into(), json!(truthy(data.get("central"))));
        }
        if !truthy(current.get("central")) {
            conn.execute("DELETE FROM map_children WHERE parent_id=?1", [&sid]).map_err(e)?;
        }
        if !["places", "zone", "central", "rename", "deleted"].iter().any(|k| truthy(current.get(*k))) {
            conn.execute("DELETE FROM map_stations WHERE station_id=?1", [&sid]).map_err(e)?;
        } else {
            conn.execute("INSERT INTO map_stations(station_id, name, data, updated_by, updated_at) VALUES (?1,?2,?3,?4,?5)
                          ON CONFLICT(station_id) DO UPDATE SET data=excluded.data, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                         rusqlite::params![sid, own_name, crate::writes::py_dumps(&Value::Object(current)), username, now()]).map_err(e)?;
        }
        let t = edit(&|b| b.apply_station_edits())?;
        return Ok(((200, station_detail(&t, s)), Some(json!({"station": sid})), vec![tell_python(&["stations"], false)]));
    }
    if route == "child" || route == "child/remove" {
        let Some(child) = sid_of(data.get("child")) else { return Ok((err(404, "No such stop"), None, vec![])) };
        let cid = t.station_ids[child as usize].clone();
        if route == "child/remove" {
            conn.execute("DELETE FROM map_children WHERE child_id=?1", [&cid]).map_err(e)?;
        } else {
            let parent = sid_of(data.get("parent"));
            let Some(parent) = parent.filter(|&p| p != child) else { return Ok((err(400, "Pick another stop as the central one"), None, vec![])) };
            if !t.central.contains(&parent) {
                return Ok((err(400, "Make the station central first"), None, vec![]));
            }
            if t.central.contains(&child) {
                return Ok((err(400, "A central station can't be a sub-station"), None, vec![]));
            }
            conn.execute("INSERT INTO map_children(child_id, name, parent_id, data, updated_by, updated_at) VALUES (?1,?2,?3,?4,?5,?6)
                          ON CONFLICT(child_id) DO UPDATE SET parent_id=excluded.parent_id, data=excluded.data, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                         rusqlite::params![cid, t.names[child as usize], t.station_ids[parent as usize], crate::writes::py_dumps(&platform_fields(data)), username, now()]).map_err(e)?;
        }
        let t = edit(&|b| b.apply_station_edits())?;
        let (station, detail) = match t.parent_of.get(&child) {
            Some((p, _)) => (json!(t.station_ids[*p as usize]), station_detail(&t, *p)),
            None => (json!(data.get("parent").filter(|v| truthy(Some(v))).map(crate::build::py_str).unwrap_or_default()), station_detail(&t, child)),
        };
        return Ok(((200, detail), Some(json!({"station": station, "child": cid})), vec![tell_python(&["stations"], false)]));
    }
    let ends_ok = || data.get("from").and_then(Value::as_str).is_some_and(|x| t.by_id.contains_key(x)) && data.get("to").and_then(Value::as_str).is_some_and(|x| t.by_id.contains_key(x));
    let seg_key = format!("{}>{}", py_str(data.get("from")), py_str(data.get("to")));
    if route == "segment" || route == "segment/reset" {
        if !ends_ok() {
            return Ok((err(404, "No such stop"), None, vec![]));
        }
        if route == "segment/reset" {
            conn.execute("DELETE FROM map_segments WHERE segment=?1", [&seg_key]).map_err(e)?;
        } else {
            let mut points = Vec::new();
            for p in data.get("points").filter(|v| truthy(Some(v))).and_then(Value::as_array).cloned().unwrap_or_default() {
                let a = p.as_array().cloned().unwrap_or_default();
                match (py_float(a.first()), py_float(a.get(1))) {
                    (Ok(x), Ok(y)) => points.push(json!([x, y])),
                    (Err(x), _) | (_, Err(x)) => return Ok((bad(x), None, vec![])),
                }
            }
            points.truncate(2000);
            conn.execute("INSERT INTO map_segments(segment, points, source, updated_by, updated_at) VALUES (?1,?2,?3,?4,?5)
                          ON CONFLICT(segment) DO UPDATE SET points=excluded.points, source=excluded.source, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                         rusqlite::params![seg_key, crate::writes::py_dumps(&json!(points)), "manual", username, now()]).map_err(e)?;
        }
        holder.edit_traces(std::slice::from_ref(&seg_key))?;
        return Ok(((200, json!({"ok": true})), Some(json!({"segment": seg_key})), vec![tell_python(&[], false)]));
    }
    if route == "via" {
        if !ends_ok() {
            return Ok((err(404, "No such stop"), None, vec![]));
        }
        let mut points = Vec::new();
        for p in data.get("points").filter(|v| truthy(Some(v))).and_then(Value::as_array).cloned().unwrap_or_default() {
            let a = p.as_array().cloned().unwrap_or_default();
            match (py_float(a.first()), py_float(a.get(1))) {
                (Ok(x), Ok(y)) => points.push((crate::live::round_to(x, 6), crate::live::round_to(y, 6))),
                _ => return Ok((err(400, "Checkpoints are [lat, lon] pairs"), None, vec![])),
            }
        }
        points.truncate(25);
        if points.iter().any(|p| !(47.0 < p.0 && p.0 < 51.0 && 16.0 < p.1 && p.1 < 23.5)) {
            return Ok((err(400, "A checkpoint is outside Slovakia"), None, vec![]));
        }
        if points.is_empty() {
            conn.execute("DELETE FROM map_vias WHERE segment=?1", [&seg_key]).map_err(e)?;
        } else {
            conn.execute("INSERT INTO map_vias(segment, points, updated_by, updated_at) VALUES (?1,?2,?3,?4)
                          ON CONFLICT(segment) DO UPDATE SET points=excluded.points, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                         rusqlite::params![seg_key, crate::writes::py_dumps(&json!(points.iter().map(|p| json!([p.0, p.1])).collect::<Vec<_>>())), username, now()]).map_err(e)?;
        }
        holder.edit_traces(std::slice::from_ref(&seg_key))?;
        return Ok(((200, json!({"ok": true})), Some(json!({"segment": seg_key})), vec![tell_python(&[], false)]));
    }
    if route == "way" {
        let Some(key) = way_edit_key(t, data) else { return Ok((err(400, "A rider's submitted connection is changed in Submissions, not here"), None, vec![])) };
        let row: Option<String> = conn.query_row("SELECT data FROM map_ways WHERE way_key=?1", [&key], |r| r.get(0)).optional().map_err(e)?;
        let mut current: Map<String, Value> = row.and_then(|d| serde_json::from_str::<Value>(&d).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        for (field, limit) in [("line", 12), ("headsign", 80), ("operator", 80)] {
            if data.contains_key(field) {
                current.insert(field.into(), json!(one_line(data.get(field), limit)));
            }
        }
        if data.contains_key("hidden") {
            current.insert("hidden".into(), json!(truthy(data.get("hidden"))));
        }
        current.retain(|_, v| truthy(Some(v)));
        if current.is_empty() {
            conn.execute("DELETE FROM map_ways WHERE way_key=?1", [&key]).map_err(e)?;
        } else {
            conn.execute("INSERT INTO map_ways(way_key, data, updated_by, updated_at) VALUES (?1,?2,?3,?4)
                          ON CONFLICT(way_key) DO UPDATE SET data=excluded.data, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                         rusqlite::params![key, crate::writes::py_dumps(&Value::Object(current)), username, now()]).map_err(e)?;
        }
        edit(&|b| b.apply_routes())?;
        return Ok(((200, json!({"ok": true})), Some(json!({"trip": py_str(data.get("trip")), "route": key})), vec![tell_python(&["routes"], false)]));
    }
    if route == "route" {
        let trip = data.get("trip").filter(|v| truthy(Some(v))).map(crate::build::py_str).unwrap_or_default();
        let key = match route_key(t, &trip) {
            Ok(Some(k)) => k,
            Ok(None) => return Ok((err(400, "A rider's submitted connection is changed in Submissions, not here"), None, vec![])),
            Err(m) => return Ok((err(400, &m), None, vec![])),
        };
        let stations: Vec<String> = data.get("stations").filter(|v| truthy(Some(v))).and_then(Value::as_array).into_iter().flatten()
            .map(crate::build::py_str).filter(|x| t.by_id.contains_key(x)).take(120).collect();
        if stations.len() < 2 {
            conn.execute("DELETE FROM map_routes WHERE route_key=?1", [&key]).map_err(e)?;
        } else {
            conn.execute("INSERT INTO map_routes(route_key, stations, updated_by, updated_at) VALUES (?1,?2,?3,?4)
                          ON CONFLICT(route_key) DO UPDATE SET stations=excluded.stations, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                         rusqlite::params![key, crate::writes::py_dumps(&json!(stations)), username, now()]).map_err(e)?;
        }
        edit(&|b| b.apply_routes())?;
        return Ok(((200, json!({"ok": true})), Some(json!({"trip": py_str(data.get("trip")), "route": key})), vec![tell_python(&["routes"], false)]));
    }
    Ok((err(404, "Not found"), None, vec![]))
}

// ---- snapping along the roads (snap_segment, snap_one, through_checkpoints, road, u_turns)

fn valhalla_url() -> String {
    std::env::var("HUB_VALHALLA_URL").unwrap_or_else(|_| "https://valhalla1.openstreetmap.de".into())
}

fn osrm_url() -> String {
    std::env::var("HUB_OSRM_URL").unwrap_or_else(|_| "https://router.project-osrm.org".into())
}

fn pause() -> std::time::Duration {
    std::time::Duration::from_millis(if own_router() { 0 } else { 1000 })
}

type P = (f64, f64);
type Way = (Vec<P>, f64);

fn polyline6(text: &str) -> Vec<P> {
    let b = text.as_bytes();
    let (mut out, mut i, mut lat, mut lon) = (Vec::new(), 0, 0i64, 0i64);
    while i < b.len() {
        for which in 0..2 {
            let (mut shift, mut result) = (0, 0i64);
            loop {
                let c = b[i] as i64 - 63;
                i += 1;
                result |= (c & 0x1f) << shift;
                shift += 5;
                if c < 0x20 || i >= b.len() {
                    break;
                }
            }
            let delta = if result & 1 != 0 { !(result >> 1) } else { result >> 1 };
            if which == 0 { lat += delta } else { lon += delta }
        }
        out.push((crate::live::round_to(lat as f64 / 1e6, 6), crate::live::round_to(lon as f64 / 1e6, 6)));
    }
    out
}

async fn http_json(url: &str, body: Option<Value>) -> Option<Value> {
    let c = crate::live::client();
    let r = match body {
        Some(b) => c.post(url).header("Content-Type", "application/json").body(b.to_string()),
        None => c.get(url),
    };
    let r = r.header("User-Agent", "emhub (Plan&Ride)").timeout(std::time::Duration::from_secs(20)).send().await.ok()?;
    if !r.status().is_success() {
        return None;
    }
    r.json().await.ok()
}

async fn valhalla(a: P, b: P, curb: bool, via: &[P]) -> Option<Way> {
    let side = |x: P, t: &str| { let mut v = json!({"lat": x.0, "lon": x.1, "type": t}); if curb && t == "break" { v["preferred_side"] = json!("same"); } v };
    let mut locations = vec![side(a, "break")];
    locations.extend(via.iter().map(|&p| side(p, "through")));
    locations.push(side(b, "break"));
    let body = json!({"locations": locations, "costing": "bus", "directions_type": "none"});
    let trip = http_json(&format!("{}/route", valhalla_url().trim_end_matches('/')), Some(body)).await?;
    let leg = trip["trip"]["legs"].as_array()?.first()?.clone();
    let mut pts = polyline6(leg["shape"].as_str()?);
    if pts.len() >= 2 {
        pts.remove(0);
        pts.pop();
    } else {
        pts.clear();
    }
    Some((pts, leg["summary"]["length"].as_f64().unwrap_or(0.0) * 1000.0))
}

async fn osrm(a: P, b: P, curb: bool, via: &[P]) -> Option<Way> {
    let mut points = vec![a];
    points.extend(via);
    points.push(b);
    let coords: Vec<String> = points.iter().map(|p| format!("{},{}", p.1, p.0)).collect();
    let mut url = format!("{}/route/v1/driving/{}?overview=full&geometries=geojson", osrm_url(), coords.join(";"));
    if curb {
        let mut sides = vec!["curb".to_string()];
        sides.extend(via.iter().map(|_| "unrestricted".to_string()));
        sides.push("curb".into());
        url += &format!("&approaches={}", sides.join(";"));
    }
    let r = http_json(&url, None).await?;
    let route = r["routes"].as_array()?.first()?.clone();
    let mut c: Vec<P> = route["geometry"]["coordinates"].as_array()?.iter().map(|x| (crate::live::round_to(x[1].as_f64().unwrap_or(0.0), 6), crate::live::round_to(x[0].as_f64().unwrap_or(0.0), 6))).collect();
    if c.len() >= 2 {
        c.remove(0);
        c.pop();
    } else {
        c.clear();
    }
    Some((c, route["distance"].as_f64().unwrap_or(0.0)))
}

async fn road(a: P, b: P, curb: bool, via: &[P]) -> Option<Way> {
    if valhalla_url() != "off" {
        if let Some(r) = valhalla(a, b, curb, via).await {
            return Some(r);
        }
        if own_router() {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }
    osrm(a, b, curb, via).await
}

fn u_turns(points: &[P]) -> i64 {
    let window = 20.0;
    let mut run = vec![0.0];
    for w in points.windows(2) {
        run.push(run[run.len() - 1] + meters(w[0].0, w[0].1, w[1].0, w[1].1));
    }
    let heading = |a: P, b: P| ((b.1 - a.1) * a.0.to_radians().cos()).atan2(b.0 - a.0);
    let (mut count, mut i) = (0, 1);
    while i + 1 < points.len() {
        let a = (0..i).filter(|&k| run[i] - run[k] >= window).max().unwrap_or(0);
        let b = (i + 1..points.len()).find(|&k| run[k] - run[i] >= window).unwrap_or(points.len() - 1);
        if run[i] - run[a] >= 8.0 && run[b] - run[i] >= 8.0 {
            let d = heading(points[i], points[b]) - heading(points[a], points[i]) + std::f64::consts::PI;
            let turn = (d.rem_euclid(2.0 * std::f64::consts::PI) - std::f64::consts::PI).abs();
            if turn > 120f64.to_radians() {
                count += 1;
                i = b;
                continue;
            }
        }
        i += 1;
    }
    count
}

async fn through_checkpoints(a: P, b: P, via: &[P]) -> Way {
    let mut chain = vec![a];
    chain.extend(via);
    chain.push(b);
    let (mut points, mut total) = (Vec::new(), 0.0);
    for (i, w) in chain.windows(2).enumerate() {
        let straight = meters(w[0].0, w[0].1, w[1].0, w[1].1);
        let leg = road(w[0], w[1], false, &[]).await.filter(|l| l.1 <= straight * 2.0 + 150.0).unwrap_or((Vec::new(), straight));
        if i > 0 {
            points.push(w[0]);
        }
        points.extend(leg.0);
        total += leg.1;
        tokio::time::sleep(pause()).await;
    }
    (points, total)
}

async fn snap_one(a: P, b: P, via: &[P]) -> Option<Way> {
    if !via.is_empty() {
        return Some(through_checkpoints(a, b, via).await);
    }
    let kerb = road(a, b, true, &[]).await;
    tokio::time::sleep(pause()).await;
    let plain = road(a, b, false, &[]).await;
    let (kerb, plain) = match (kerb, plain) {
        (Some(k), Some(p)) => (k, p),
        (Some(x), None) | (None, Some(x)) => (x.clone(), x),
        (None, None) => return None,
    };
    let cost = |r: &Way| { let mut pts = vec![a]; pts.extend(r.0.iter().cloned()); pts.push(b); r.1 + 300.0 * u_turns(&pts) as f64 };
    let best = if cost(&plain) < cost(&kerb) * 0.9 - 50.0 { plain } else { kerb };
    if best.1 > meters(a.0, a.1, b.0, b.1) * 3.0 + 1000.0 {
        return None;
    }
    Some(best)
}

/// The road between two stops, from a's spot to the spot of b it goes to (both included), or None.
async fn snap_segment(a: P, b: P, other_ends: &[P], via: &[P]) -> Option<Vec<P>> {
    let mut tried = Vec::new();
    for end in std::iter::once(b).chain(other_ends.iter().copied()) {
        if let Some(w) = snap_one(a, end, via).await {
            tried.push((w, end));
        }
    }
    let cost = |(w, end): &(Way, P)| { let mut pts = vec![a]; pts.extend(w.0.iter().cloned()); pts.push(*end); w.1 + 300.0 * u_turns(&pts) as f64 };
    let best = tried.iter().min_by(|x, y| cost(x).partial_cmp(&cost(y)).unwrap_or(std::cmp::Ordering::Equal))?;
    let mut out = vec![a];
    out.extend(best.0 .0.iter().cloned());
    out.push(best.1);
    Some(out)
}

fn free_spots(t: &Timetable, s: u32) -> Vec<P> {
    let spots: Vec<P> = t.places.get(&s).into_iter().flatten().filter(|p| {
        !(truthy(p.get("directions")) || truthy(p.get("lines")))
    }).filter_map(|p| Some((p.get("lat")?.as_f64()?, p.get("lon")?.as_f64()?))).collect();
    if spots.is_empty() || spots.len() > 2 || t.central.contains(&s) {
        return Vec::new();
    }
    let Some(own) = t.point(s) else { return Vec::new() };
    let mut out = spots;
    out.push(own);
    out
}

fn vias(t: &Timetable, key: &str) -> Vec<P> {
    t.traces().vias.get(key).and_then(Value::as_array).into_iter().flatten().filter_map(|p| Some((p.get(0)?.as_f64()?, p.get(1)?.as_f64()?))).collect()
}

fn drawn_by_hand(key: &str) -> bool {
    crate::admin::open().ok().and_then(|c| c.query_row("SELECT 1 FROM map_segments WHERE segment=?1 AND source='manual'", [key], |_| Ok(())).optional().ok()).flatten().is_some()
}

/// POST map/snap: every part of the trip along the roads (or one part: from/to), except parts drawn by hand.
async fn snap(t: Arc<Timetable>, username: String, data: Map<String, Value>) -> Result<(Answer, Option<Value>), String> {
    let id = py_str(data.get("id").filter(|v| truthy(Some(v))).or(Some(&json!(""))));
    let Some(shape) = trip_shape(&t, &id).ok().flatten() else { return Ok((err(404, "No such trip"), None)) };
    let force = truthy(data.get("force"));
    let (mut done, mut failed) = (0, 0);
    let mut parts = Vec::new();
    for seg in shape["segments"].as_array().cloned().unwrap_or_default() {
        let (from, to) = (crate::model::text_of(&seg["from"]), crate::model::text_of(&seg["to"]));
        let key = format!("{from}>{to}");
        if truthy(data.get("from")) && (Some(from.as_str()), Some(to.as_str())) != (data.get("from").and_then(Value::as_str), data.get("to").and_then(Value::as_str)) {
            continue;
        }
        let points = seg["points"].as_array().cloned().unwrap_or_default();
        if points.len() < 2 || (truthy(data.get("keep")) && truthy(seg.get("traced"))) || (drawn_by_hand(&key) && !force) {
            continue;
        }
        if t.map().rail.contains(&key) && !force {
            continue;
        }
        let pt = |v: &Value| (v[0].as_f64().unwrap_or(0.0), v[1].as_f64().unwrap_or(0.0));
        parts.push((key.clone(), pt(&points[0]), pt(&points[points.len() - 1]), free_spots(&t, t.by_id[&to]), vias(&t, &key)));
    }
    // Our own router takes several parts at once (a long trip went part by part, a minute and more); the public one
    // gets them one by one with its pause.
    let at_once = if own_router() { 8 } else { 1 };
    let ways: Vec<Option<Vec<P>>> = {
        use futures::StreamExt;
        futures::stream::iter(parts.clone().into_iter().map(|(_, a, b, ends, via)| async move {
            let way = snap_segment(a, b, &ends, &via).await;
            tokio::time::sleep(pause()).await;
            way
        })).buffered(at_once).collect().await
    };
    let mut keys = Vec::new();
    for ((key, ..), way) in parts.iter().zip(ways) {
        let key = key.clone();
        keys.push(key.clone());
        {
            let _lock = map_lock().lock().unwrap();
            if drawn_by_hand(&key) && !force {
                continue;
            }
            let conn = crate::admin::open()?;
            match way {
                None => {
                    // no sensible way: an earlier snap that went wrong goes too (straight until drawn by hand)
                    conn.execute("DELETE FROM map_segments WHERE segment=?1 AND source='osrm'", [&key]).map_err(|e| e.to_string())?;
                    failed += 1;
                    continue;
                }
                Some(p) => {
                    conn.execute("INSERT INTO map_segments(segment, points, source, updated_by, updated_at) VALUES (?1,?2,?3,?4,?5)
                                  ON CONFLICT(segment) DO UPDATE SET points=excluded.points, source=excluded.source, updated_by=excluded.updated_by, updated_at=excluded.updated_at",
                                 rusqlite::params![key, crate::writes::py_dumps(&json!(p.iter().map(|q| json!([q.0, q.1])).collect::<Vec<_>>())), "osrm", username, now()])
                        .map_err(|e| e.to_string())?;
                    done += 1;
                }
            }
        }
    }
    let t = if done + failed > 0 {
        let h = crate::tt::holder().ok_or("no timetable")?;
        tokio::task::spawn_blocking(move || h.edit_traces(&keys)).await.map_err(|e| e.to_string())??.unwrap_or(t)
    } else {
        t
    };
    let what = (done + failed > 0).then(|| json!({"trip": id, "segment": if truthy(data.get("from")) { json!(format!("{}>{}", py_str(data.get("from")), py_str(data.get("to")))) } else { Value::Null }}));
    Ok(((200, json!({"snapped": done, "failed": failed, "trip": trip_shape(&t, &id).ok().flatten()})), what))
}

/// {(a, b): trips} of an operator's parts still straight (again: the ones the router snapped before) (bulk_parts).
fn bulk_parts(t: &Timetable, operator: &str, again: bool) -> Result<IndexMap<(u32, u32), i64>, String> {
    let routed: HashSet<String> = if again {
        let conn = crate::admin::open()?;
        crate::admin::rows(&conn, "SELECT segment FROM map_segments WHERE source='osrm'", &[])?.into_iter().map(|r| crate::model::text_of(&r["segment"])).collect()
    } else {
        HashSet::new()
    };
    let mut uses = IndexMap::new();
    let (m, tr) = (t.map(), t.traces());
    for trip in t.trips.iter().filter(|x| x.4 == operator) {
        for w in trip.7.windows(2) {
            let key = format!("{}>{}", t.station_ids[w[0] as usize], t.station_ids[w[1] as usize]);
            let traced = tr.db.contains_key(&key) || m.rail.contains(&key);
            if t.point(w[0]).is_some() && t.point(w[1]).is_some() && (if again { routed.contains(&key) } else { !traced }) {
                *uses.entry((w[0], w[1])).or_insert(0) += 1;
            }
        }
    }
    Ok(uses)
}

fn bulk_start(t: Arc<Timetable>, operator: String, username: String, again: bool) -> Result<(), String> {
    let uses = bulk_parts(&t, &operator, again)?;
    let limit = bulk_limit();
    let mut todo: Vec<((u32, u32), i64)> = uses.iter().map(|(k, v)| (*k, *v)).collect();
    todo.sort_by_key(|x| -x.1);
    todo.truncate(limit as usize);
    *bulk().lock().unwrap() = json!({"running": true, "operator": operator, "by": username, "started": now(), "total": todo.len(), "done": 0, "failed": 0,
                                     "remaining": uses.len(), "limit": limit}).as_object().unwrap().clone();
    tokio::spawn(async move {
        let mut since_install = Instant::now();
        let mut keys: Vec<String> = Vec::new();
        for ((a, b), _) in todo {
            if bulk().lock().unwrap().get("running") != Some(&json!(true)) {
                break;
            }
            let key = format!("{}>{}", t.station_ids[a as usize], t.station_ids[b as usize]);
            let way = snap_segment(t.point(a).unwrap(), t.point(b).unwrap(), &free_spots(&t, b), &vias(&t, &key)).await;
            keys.push(key.clone());
            let field = if let Some(p) = way {
                let _lock = map_lock().lock().unwrap();
                let sql = if again {
                    "INSERT INTO map_segments(segment, points, source, updated_by, updated_at) VALUES (?1,?2,?3,?4,?5)
                     ON CONFLICT(segment) DO UPDATE SET points=excluded.points, updated_by=excluded.updated_by, updated_at=excluded.updated_at WHERE map_segments.source='osrm'"
                } else {
                    "INSERT INTO map_segments(segment, points, source, updated_by, updated_at) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(segment) DO NOTHING"
                };
                let _ = crate::admin::open().map(|c| c.execute(sql, rusqlite::params![key, crate::writes::py_dumps(&json!(p.iter().map(|q| json!([q.0, q.1])).collect::<Vec<_>>())), "osrm", format!("{username} (bulk)"), now()]));
                "done"
            } else {
                "failed"
            };
            {
                let mut b = bulk().lock().unwrap();
                let n = b.get(field).and_then(Value::as_i64).unwrap_or(0) + 1;
                b.insert(field.into(), json!(n));
            }
            if since_install.elapsed().as_secs() >= 15 {
                since_install = Instant::now();
                if let Some(h) = crate::tt::holder() {
                    let k = std::mem::take(&mut keys);
                    let _ = tokio::task::spawn_blocking(move || h.edit_traces(&k)).await;
                }
            }
            tokio::time::sleep(pause()).await;
        }
        if let Some(h) = crate::tt::holder() {
            let _ = tokio::task::spawn_blocking(move || h.edit_traces(&keys)).await;
        }
        let mut b = bulk().lock().unwrap();
        let remaining = (b.get("remaining").and_then(Value::as_i64).unwrap_or(0) - b.get("done").and_then(Value::as_i64).unwrap_or(0)).max(0);
        b.insert("running".into(), json!(false));
        b.insert("finished".into(), json!(now()));
        b.insert("remaining".into(), json!(remaining));
    });
    Ok(())
}

// ---- buses that go on as another trip, set by admins (Lines tab: links, links/candidates; hub.link_candidates)

fn link_candidates(t: &Timetable, from: &str, to: &str) -> Result<Vec<Value>, String> {
    let (want_a, want_b) = (crate::text::line_key(from), crate::text::line_key(to));
    if want_a.is_empty() || want_b.is_empty() {
        return Err("Write both lines".into());
    }
    let starts: Vec<u32> = (0..t.trips.len() as u32).filter(|&b| crate::text::line_key(&t.trips[b as usize].2) == want_b).collect();
    let today = today(t);
    let links: HashMap<(String, i64, String, i64), Value> = t.map().links.iter().map(|x| {
        ((py_str(x.get("fromStop")), x.get("arrival").and_then(Value::as_i64).unwrap_or(i64::MIN), py_str(x.get("toStop")), x.get("departure").and_then(Value::as_i64).unwrap_or(i64::MIN)),
         x.get("id").cloned().unwrap_or(Value::Null))
    }).collect();
    let mut rows: IndexMap<(String, i64, String, i64), (Value, BTreeSet<u32>, bool)> = IndexMap::new();
    for (a, ta) in t.trips.iter().enumerate() {
        if crate::text::line_key(&ta.2) != want_a {
            continue;
        }
        for &b in &starts {
            if !t.goes_on(a as u32, b) {
                continue;
            }
            let tb = &t.trips[b as usize];
            let key = (t.station_ids[ta.7[ta.7.len() - 1] as usize].clone(), ta.8[ta.8.len() - 1], t.station_ids[tb.7[0] as usize].clone(), tb.9[0]);
            let row = rows.entry(key.clone()).or_insert_with(|| {
                (json!({"fromLine": ta.2, "fromStop": key.0, "arrival": key.1, "toLine": tb.2, "toStop": key.2, "departure": key.3,
                        "stopName": t.names[ta.7[ta.7.len() - 1] as usize], "toStopName": t.names[tb.7[0] as usize], "comesFrom": t.names[ta.7[0] as usize],
                        "goesTo": if tb.3.is_empty() { t.names[tb.7[tb.7.len() - 1] as usize].clone() } else { tb.3.clone() },
                        "timetable": false, "linkId": links.get(&key).cloned().unwrap_or(Value::Null)}), BTreeSet::new(), false)
            });
            let days = |s: i64| if s >= 0 { t.services[s as usize].clone() } else { Default::default() };
            let (da, db) = (days(ta.6), days(tb.6));
            for n in da.intersection(&db).filter(|&&n| n >= today) {
                row.1.insert(chrono::Datelike::weekday(&(t.first_day + chrono::Duration::days(*n))).num_days_from_monday());
            }
            let m = t.map();
            let ba = m.block_of.get(&(a as u32));
            row.2 |= ba.is_some() && ba == m.block_of.get(&b);
        }
    }
    let mut out: Vec<Value> = rows.into_values().map(|(mut v, days, tt)| {
        v["weekdays"] = json!(days);
        v["timetable"] = json!(tt);
        v
    }).collect();
    out.sort_by_key(|r| (r["arrival"].as_i64(), r["departure"].as_i64()));
    Ok(out.into_iter().filter(|r| !r["weekdays"].as_array().unwrap().is_empty() || truthy(r.get("linkId"))).collect())
}

pub fn links_get(t: &Timetable, route: &str, q: &HashMap<String, String>) -> Answer {
    if route == "links/candidates" {
        return match link_candidates(t, q.get("from").map(String::as_str).unwrap_or(""), q.get("to").map(String::as_str).unwrap_or("")) {
            Ok(p) => (200, json!({"pairs": p})),
            Err(m) => err(400, &m),
        };
    }
    let conn = match crate::admin::open() { Ok(c) => c, Err(m) => return err(500, &m) };
    let mut rows = Vec::new();
    for r in crate::admin::rows(&conn, "SELECT * FROM trip_links ORDER BY id DESC", &[]).unwrap_or_default() {
        let mut d: Map<String, Value> = serde_json::from_str::<Value>(r["data"].as_str().unwrap_or("{}")).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
        for k in ["id", "created_at", "username"] {
            d.insert(k.into(), r[k].clone());
        }
        let found = t.map().manual.get(&py_str(r.get("id"))).is_some_and(|(a, b)| !a.is_empty() && !b.is_empty());
        d.insert("found".into(), json!(found));
        rows.push(Value::Object(d));
    }
    let manual: usize = t.map().manual.values().filter(|(a, b)| !a.is_empty() && !b.is_empty()).map(|(a, b)| a.len() + b.len()).sum();
    let from_timetable = t.blocks.iter().map(Vec::len).sum::<usize>() as i64 - manual as i64;
    (200, json!({"links": rows, "fromTimetable": from_timetable}))
}

pub fn links_post(t: &Timetable, user: &Map<String, Value>, route: &str, data: &Map<String, Value>) -> Result<Answer, String> {
    let conn = crate::admin::open()?;
    if route == "links" {
        let want: IndexMap<&str, Value> = ["fromLine", "fromStop", "arrival", "toLine", "toStop", "departure"].iter().map(|k| (*k, data.get(*k).cloned().unwrap_or(Value::Null))).collect();
        let text = |k: &str| want[k].clone();
        let line = |k: &str| if truthy(Some(&want[k])) { crate::build::py_str(&want[k]) } else { String::new() };
        let pairs = match link_candidates(t, &line("fromLine"), &line("toLine")) { Ok(p) => p, Err(m) => return Ok(err(400, &m)) };
        let num_eq = |a: &Value, b: &Value| a == b || (a.as_f64().is_some() && a.as_f64() == b.as_f64());
        let Some(pair) = pairs.into_iter().find(|r| ["fromStop", "arrival", "toStop", "departure"].iter().all(|k| num_eq(&r[*k], &text(k)))) else {
            return Ok(err(400, "These buses don't meet: the second has to leave the stop where the first ends, within 30 minutes"));
        };
        if truthy(pair.get("linkId")) {
            return Ok(err(409, "Already linked"));
        }
        let mut stored: Map<String, Value> = want.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
        stored.insert("fromLine".into(), pair["fromLine"].clone());
        stored.insert("toLine".into(), pair["toLine"].clone());
        stored.insert("stopName".into(), pair["stopName"].clone());
        conn.execute("INSERT INTO trip_links(created_at, username, data) VALUES (?1,?2,?3)",
                     rusqlite::params![now(), crate::model::text_of(&user["username"]), crate::writes::py_dumps(&Value::Object(stored))]).map_err(|e| e.to_string())?;
    } else {
        let id: i64 = route.split('/').nth(1).and_then(|x| x.parse().ok()).unwrap_or(-1);
        conn.execute("DELETE FROM trip_links WHERE id=?1", [id]).map_err(|e| e.to_string())?;
    }
    crate::tt::holder().ok_or("no timetable")?.edit(|b| b.link())?;
    Ok((200, json!({"ok": true})))
}

pub fn is_link_save(route: &str) -> bool {
    route == "links" || route.strip_prefix("links/").and_then(|r| r.strip_suffix("/delete")).is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

// ---- the server side: sign-in, access, the one-at-a-time lock, history, the live socket

fn plain(status: u16, body: &Value) -> Response {
    crate::admin::json_answer(status, body)
}

/// What a save carries from the request into the blocking work.
struct Ctx {
    user: Map<String, Value>,
    username: String,
    name: String,
    tab: String,
    route: String,
    mine: String,
    ctype: String,
    origin: Option<String>,
    body: Value,
    raw_empty: bool,
    targets: Vec<(String, String, String)>,
}

impl Ctx {
    /// The checks every dashboard save has (hub.admin_api) and the body as Python's json_body reads it.
    fn gate(&self, conn: &Connection) -> Option<Answer> {
        if !self.ctype.contains("application/json") {
            return Some(err(415, "JSON only"));
        }
        if let Some(o) = &self.origin {
            if !crate::admin_writes::origins_pub().contains(&o.trim_end_matches('/').to_string()) {
                return Some(err(403, "Wrong origin"));
            }
        }
        if !crate::admin::allowed(conn, &self.user, false, &self.route, &HashMap::new(), &self.body) {
            let _ = crate::admin_writes::audit(conn, &self.username, &format!("refused: {}", self.route.chars().take(200).collect::<String>()));
            return Some(err(403, "Your account can't do this"));
        }
        if !self.raw_empty && !self.body.is_object() {
            return Some(err(400, "Expected a JSON object"));
        }
        None
    }

    fn conflict(&self) -> Option<Answer> {
        conflict(&self.tab, &self.targets).map(|who| (409, json!({"error": format!("{who} changed this a moment ago. It is shown again as it is now: check it and save again."), "conflict": true})))
    }

    fn before(&self, conn: &Connection) -> Vec<(Option<Map<String, Value>>, (String, String, String))> {
        self.targets.iter().map(|x| (map_row(conn, &x.0, &x.1, &x.2).ok().flatten(), x.clone())).collect()
    }

    /// Saved: the activity log, and each changed row's before and after in the history (signed_post's record).
    fn record(&self, conn: &Connection, before: &[(Option<Map<String, Value>>, (String, String, String))]) {
        let _ = crate::admin_writes::audit(conn, &self.username, &self.route);
        for (old, target) in before {
            let new = map_row(conn, &target.0, &target.1, &target.2).ok().flatten();
            if dumps(&new) != dumps(old) {
                state().lock().unwrap().saved.insert(target.clone(), (Instant::now(), self.tab.clone(), self.name.clone()));
                let _ = conn.execute("INSERT INTO map_history(created_at, username, action, tbl, key_col, key, before, after) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                                     rusqlite::params![now(), self.username, self.mine, target.0, target.1, target.2, dumps(old), dumps(&new)]);
            }
        }
    }

    fn data(&self) -> Map<String, Value> {
        self.body.as_object().cloned().unwrap_or_default()
    }
}

/// GET/POST /admin/api/map/* (not live) and links*.
pub async fn entry(hub: Arc<crate::api::Hub>, route: String, request: axum::extract::Request) -> Response {
    let headers = request.headers().clone();
    let get = request.method() == axum::http::Method::GET;
    let user = match crate::admin::current_user(&headers) {
        Ok(Some(u)) => u,
        Ok(None) => return plain(401, &json!({"error": "Sign in first"})),
        Err(e) => return plain(500, &json!({"error": e})),
    };
    let tab = tab_of(&headers);
    let query = crate::api::parse_query(request.uri().query());
    let raw = if get { Default::default() } else {
        match axum::body::to_bytes(request.into_body(), 1_000_000).await { Ok(b) => b, Err(_) => return plain(413, &json!({"error": "Request too large"})) }
    };
    let Some(t) = hub.timetable.read().unwrap().clone() else { return plain(503, &json!({"error": "Timetable is loading, try again in a minute"})) };
    let name = { let o = crate::model::text_of(user.get("oidc_name").unwrap_or(&Value::Null)); if o.is_empty() { crate::model::text_of(&user["username"]) } else { o } };
    if get {
        let conn = match crate::admin::open() { Ok(c) => c, Err(e) => return plain(500, &json!({"error": e})) };
        if !crate::admin::allowed(&conn, &user, true, &route, &query, &Value::Null) {
            return plain(403, &json!({"error": "Your account can't do this"}));
        }
        if route.starts_with("links") {
            let (s, v) = links_get(&t, &route, &query);
            return plain(s, &v);
        }
        let gps = if route == "map/vehicles" { Some(crate::live::gps().await) } else { None };
        let r = route["map/".len()..].to_string();
        return match tokio::task::spawn_blocking(move || get_answer(&t, &r, &query, &tab, gps.as_deref())).await {
            Ok((s, v)) => plain(s, &v),
            Err(_) => plain(500, &json!({"error": "Server error"})),
        };
    }
    let body: Value = if raw.is_empty() { json!({}) } else { serde_json::from_slice(&raw).unwrap_or(Value::Null) };
    let mine = route.strip_prefix("map/").unwrap_or(&route).to_string();
    let targets = if route.starts_with("map/") { history_targets(&t, &mine, body.as_object().unwrap_or(&Map::new())) } else { Vec::new() };
    let ctx = Ctx {
        username: crate::model::text_of(&user["username"]), user, name: name.clone(), tab: tab.clone(), route: route.clone(), mine: mine.clone(),
        ctype: headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string(),
        origin: headers.get("origin").and_then(|v| v.to_str().ok()).map(str::to_string), body, raw_empty: raw.is_empty(), targets,
    };
    let backend = hub.backend_address().to_string();
    let tell = |what: Option<Value>, follow: Vec<Value>| {
        if let Some(w) = what {
            push(&changed(&name, w), Some(&tab));
        }
        for f in follow {
            let backend = backend.clone();
            tokio::spawn(async move { crate::admin_writes::ask_python(&backend, "/internal/reload", f).await });
        }
    };
    if mine == "snap" || mine == "bulk" {
        // the routers take their time: not under the one-at-a-time lock (only each part's write is)
        let data = ctx.data();
        let routing = mine == "snap" && !truthy(data.get("force"));
        let before = {
            let conn = match crate::admin::open() { Ok(c) => c, Err(e) => return plain(500, &json!({"error": e})) };
            if !routing {
                if let Some((s, v)) = ctx.conflict() {
                    return plain(s, &v);
                }
            }
            if let Some((s, v)) = ctx.gate(&conn) {
                return plain(s, &v);
            }
            ctx.before(&conn)
        };
        let (answer, what) = if mine == "bulk" { bulk_post(&t, &ctx.username, &data) } else {
            match snap(t.clone(), ctx.username.clone(), data).await { Ok(x) => x, Err(m) => (err(500, &m), None) }
        };
        if answer.0 < 400 {
            if let Ok(conn) = crate::admin::open() {
                ctx.record(&conn, &before);
            }
        }
        let follow = if what.is_some() { vec![tell_python(&[], false)] } else { vec![] };
        tell(what, follow);
        return plain(answer.0, &answer.1);
    }
    let result = tokio::task::spawn_blocking(move || -> Result<(Answer, Option<Value>, Vec<Value>), String> {
        let _lock = map_lock().lock().unwrap();
        let conn = crate::admin::open()?;
        if let Some(a) = ctx.conflict() {
            return Ok((a, None, vec![]));
        }
        if let Some(a) = ctx.gate(&conn) {
            return Ok((a, None, vec![]));
        }
        let before = ctx.before(&conn);
        let data = ctx.data();
        let out = if ctx.route.starts_with("links") {
            let a = links_post(&t, &ctx.user, &ctx.route, &data)?;
            let follow = if a.0 < 400 { vec![tell_python(&["link"], false)] } else { vec![] };
            (a, None, follow)
        } else {
            post(&t, &ctx.user, &ctx.mine, &data)?
        };
        if out.0 .0 < 400 {
            ctx.record(&conn, &before);
        }
        Ok(out)
    }).await;
    match result {
        Ok(Ok(((status, body), what, follow))) => {
            tell(what, follow);
            plain(status, &body)
        }
        Ok(Err(m)) => plain(400, &json!({"error": m})),
        Err(_) => plain(500, &json!({"error": "Server error"})),
    }
}

/// POST map/bulk: an operator's straight parts snapped in the background (or "stop").
fn bulk_post(t: &Arc<Timetable>, username: &str, data: &Map<String, Value>) -> (Answer, Option<Value>) {
    if bulk().lock().unwrap().get("running") == Some(&json!(true)) {
        let op = py_str(bulk().lock().unwrap().get("operator"));
        return (err(409, &format!("Already snapping {op}")), None);
    }
    let operator = one_line(data.get("operator"), 120);
    if operator == "stop" {
        bulk().lock().unwrap().insert("running".into(), json!(false));
        return ((200, json!({"ok": true})), None);
    }
    if !t.trips.iter().any(|x| x.4 == operator) {
        return (err(400, "No such operator in the timetable"), None);
    }
    let again = data.get("again") == Some(&json!(true));
    let answer = match bulk_parts(t, &operator, false) {
        Ok(parts) if !again && parts.is_empty() => (200, json!({"ok": true, "total": 0, "snapped": bulk_parts(t, &operator, true).map(|p| p.len()).unwrap_or(0)})),
        Ok(_) => match bulk_start(t.clone(), operator, username.to_string(), again) {
            Ok(()) => (202, json!({"ok": true, "total": bulk().lock().unwrap().get("total").cloned().unwrap_or(json!(0))})),
            Err(m) => err(500, &m),
        },
        Err(m) => err(500, &m),
    };
    (answer, None)
}

fn tab_of(headers: &axum::http::HeaderMap) -> String {
    headers.get("x-map-tab").and_then(|v| v.to_str().ok()).unwrap_or("").to_string()
}

fn changed(by: &str, what: Value) -> Value {
    let mut m = json!({"type": "changed", "by": by});
    if let Value::Object(w) = what {
        for (k, v) in w {
            m[k] = v;
        }
    }
    m
}

fn get_answer(t: &Timetable, route: &str, q: &HashMap<String, String>, tab: &str, gps: Option<&crate::live::Gps>) -> Answer {
    match get(t, route, q, tab, gps) {
        Ok(a) => a,
        Err(m) => err(400, &m),
    }
}

/// GET /admin/api/map/live: the map's WebSocket (who is where, what others saved).
pub async fn socket(request: axum::extract::Request) -> Response {
    let headers = request.headers().clone();
    let user = match crate::admin::current_user(&headers) {
        Ok(Some(u)) => u,
        Ok(None) => return plain(401, &json!({"error": "Sign in first"})),
        Err(e) => return plain(500, &json!({"error": e})),
    };
    let conn = match crate::admin::open() { Ok(c) => c, Err(e) => return plain(500, &json!({"error": e})) };
    let query = crate::api::parse_query(request.uri().query());
    if !crate::admin::allowed(&conn, &user, true, "map/live", &query, &Value::Null) {
        return plain(403, &json!({"error": "Your account can't do this"}));
    }
    let origin = headers.get("origin").and_then(|v| v.to_str().ok()).unwrap_or("").trim_end_matches('/').to_string();
    let upgrade = headers.get("upgrade").and_then(|v| v.to_str().ok()).is_some_and(|v| v.to_lowercase().contains("websocket"));
    if !crate::admin_writes::origins_pub().contains(&origin) || !upgrade || !headers.contains_key("sec-websocket-key") {
        return plain(400, &json!({"error": "Not a WebSocket request from the dashboard"}));
    }
    let name = { let o = crate::model::text_of(user.get("oidc_name").unwrap_or(&Value::Null)); if o.is_empty() { crate::model::text_of(&user["username"]) } else { o } };
    let tab: String = query.get("tab").cloned().unwrap_or_default().chars().take(40).collect();
    let editor = crate::admin::can(&user, "map", "w");
    let user_id = user.get("id").and_then(Value::as_i64).unwrap_or(0);
    use axum::extract::FromRequestParts;
    let (mut parts, _) = request.into_parts();
    match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws.max_message_size(64_000).on_upgrade(move |socket| run_socket(socket, name, tab, editor, user_id)),
        Err(e) => axum::response::IntoResponse::into_response(e),
    }
}

async fn run_socket(mut ws: WebSocket, name: String, tab: String, editor: bool, user: i64) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Option<String>>();
    let me = {
        let mut s = state().lock().unwrap();
        s.next += 1;
        let me = s.next;
        s.people.insert(me, Person { name, tab, station: None, trip: None, user, tx });
        me
    };
    presence();
    let mut waiting_pong = false;
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Some(text)) => if ws.send(Message::Text(text.into())).await.is_err() { break },
                _ => break, // kicked, or gone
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
                    let Ok(m) = serde_json::from_str::<Value>(&text) else { continue };
                    if m.get("type").and_then(Value::as_str) == Some("focus") && editor {
                        let cut = |v: Option<&Value>, n: usize| v.filter(|v| truthy(Some(v))).map(|v| crate::build::py_str(v).chars().take(n).collect::<String>());
                        if let Some(p) = state().lock().unwrap().people.get_mut(&me) {
                            p.station = cut(m.get("station"), 200);
                            p.trip = cut(m.get("trip"), 300);
                        }
                        presence();
                    }
                }
                Ok(Some(Ok(_))) => waiting_pong = false,
            },
        }
    }
    let _ = ws.send(Message::Close(None)).await;
    state().lock().unwrap().people.shift_remove(&me);
    presence();
}

/// For the comparison with Python (emhub mapanswer): one request at a time on the build of the test database.
pub fn answer_line(route: &str, q: &HashMap<String, String>) -> Result<Answer, String> {
    let user: Map<String, Value> = serde_json::from_str::<Value>(q.get("user").map(String::as_str).unwrap_or("{}")).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let tab = q.get("tab").cloned().unwrap_or_default();
    let t = crate::tt::holder().and_then(|h| h.current()).ok_or("no timetable")?;
    if let Some(r) = route.strip_prefix("get:") {
        let query: HashMap<String, String> = serde_json::from_str(q.get("query").map(String::as_str).unwrap_or("{}")).map_err(|e| e.to_string())?;
        if r.starts_with("links") {
            return Ok(links_get(&t, r, &query));
        }
        return Ok(get_answer(&t, &r["map/".len()..], &query, &tab, None));
    }
    let r = route.strip_prefix("post:").ok_or("route")?;
    let data: Map<String, Value> = serde_json::from_str::<Value>(q.get("body").map(String::as_str).unwrap_or("{}")).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
    let mine = r.strip_prefix("map/").unwrap_or(r);
    let targets = if r.starts_with("map/") { history_targets(&t, mine, &data) } else { Vec::new() };
    let conn = crate::admin::open()?;
    let before: Vec<_> = targets.iter().map(|x| (map_row(&conn, &x.0, &x.1, &x.2).ok().flatten(), x.clone())).collect();
    let (answer, what) = if r.starts_with("links") {
        (links_post(&t, &user, r, &data)?, None)
    } else {
        let (a, w, _) = post(&t, &user, mine, &data)?;
        (a, w)
    };
    if answer.0 < 400 {
        let username = crate::model::text_of(&user["username"]);
        for (old, target) in &before {
            let new = map_row(&conn, &target.0, &target.1, &target.2)?;
            if dumps(&new) != dumps(old) {
                conn.execute("INSERT INTO map_history(created_at, username, action, tbl, key_col, key, before, after) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                             rusqlite::params![now(), username, mine, target.0, target.1, target.2, dumps(old), dumps(&new)]).map_err(|e| e.to_string())?;
            }
        }
    }
    Ok((answer.0, json!({"answer": answer.1, "changed": what})))
}
