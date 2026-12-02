//! The timetable built from the GTFS feeds, sadzv's city days, DPMBB's trips and the dashboard's edits, as
//! timetable.Timetable.__init__ builds it (and hub.load_map_edits, timetable.build_rail_traces). The result is the same
//! Snapshot Python writes; Python's dict and set orders are kept where the result depends on them (IndexMap).
//! Build keeps what the map editor changes without a rebuild (apply_routes, apply_station_edits, link).

use crate::model::{meters, Snapshot, Trip};
use crate::text::{fold, line_key, match_score};
use chrono::{Datelike, Duration, NaiveDate};
use indexmap::IndexMap;
use rusqlite::Connection;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

pub const DAYS_BACK: i64 = 2;
pub const DAYS_AHEAD: i64 = 120;
const SAME_NAME_M: f64 = 1500.0;
const WALK_M: f64 = 500.0;
const WALK_SPEED: f64 = 1.2 / 1.3;
pub const CITY_FEED: &str = "sad-zvolen-as-city";
pub const DPMBB_FEED: &str = "dpmbb";
const CITY_REUSE_DAYS: i64 = 14;
pub const RAIL_FEEDS: [&str; 1] = ["zsr"];
pub const RAIL_SHAPES: &str = "zsr-shapes";
const FEED_TOWN: [(&str, &str); 4] = [("dpb", "Bratislava"), ("mhd-pezinok", "Pezinok"), ("mhd-malacky", "Malacky"), ("mhd-topolcany", "Topoľčany")];

pub type Key = (String, String);

fn never() -> Key {
    ("deleted".into(), String::new())
}

#[derive(Clone, Debug)]
pub struct BTrip {
    pub feed: String,
    pub id: String,
    pub line: String,
    pub headsign: String,
    pub operator: String,
    pub mode: String,
    pub service: Key,
    pub st: Vec<usize>,
    pub arr: Vec<i64>,
    pub dep: Vec<i64>,
    pub plat: Vec<String>,
}

/// A city bus: (sadzv line id, route, trip number, line, sadzv platform ids), as Python's tuple.
#[derive(Clone, Debug)]
pub struct City {
    pub line_id: Value,
    pub route: Value,
    pub trip: Value,
    pub line: Value,
    pub pids: Vec<String>,
}

/// One stop of a trip while its stops are set again (_own_stops): (station, seconds, platform[, arrival]).
#[derive(Clone, Debug)]
struct Row {
    s: usize,
    secs: i64,
    plat: String,
    arr: Option<i64>,
}

/// str(x) as Python prints a JSON value.
pub fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".into(),
        Value::Bool(b) => (if *b { "True" } else { "False" }).into(),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.to_string(),
            (None, Some(f)) => crate::writes::py_dumps(&json!(f)),
            _ => n.to_string(),
        },
        other => crate::writes::py_dumps(other),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    crate::model::truthy(v)
}

fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn strip(s: &str) -> &str {
    s.trim_matches(py_space)
}

/// "Banská Bystrica,,Magurská otoč." -> "Banská Bystrica, Magurská otoč." (timetable.clean_name)
pub fn clean_name(name: &str) -> String {
    name.split(',').filter(|p| !strip(p).is_empty()).map(|p| p.split(py_space).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join(", ")
}

fn mode_of(route_type: &str) -> Result<String, String> {
    let t: i64 = if route_type.is_empty() { 3 } else { strip(route_type).parse().map_err(|_| format!("route_type {route_type:?}"))? };
    Ok(match t {
        0 => "tram",
        2 => "rail",
        3 => "bus",
        11 => "trolleybus",
        200 => "coach",
        100..=199 => "rail",
        201..=299 => "coach",
        _ => "bus",
    }
    .into())
}

fn seconds(text: &str) -> Result<i64, String> {
    let p: Vec<&str> = text.split(':').collect();
    let [h, m, s] = p.as_slice() else { return Err(format!("time {text:?}")) };
    let n = |x: &str| strip(x).parse::<i64>().map_err(|_| format!("time {text:?}"));
    Ok(n(h)? * 3600 + n(m)? * 60 + n(s)?)
}

fn rail_words() -> &'static Vec<(fancy_regex::Regex, &'static str)> {
    static W: std::sync::OnceLock<Vec<(fancy_regex::Regex, &'static str)>> = std::sync::OnceLock::new();
    W.get_or_init(|| {
        [(r"\bosob\.\s*st\.?", "osobná stanica"), (r"\bhl\.\s*st\.?", "hlavná stanica"), (r"\bnákl\.\s*st\.?", "nákladná stanica"),
         (r"\bzast\.?$", "zastávka"), (r"\bn\.\s*(?=\w)", "nad "), (r"\bp\.\s*(?=\w)", "pod ")]
            .into_iter()
            .map(|(p, w)| (fancy_regex::Regex::new(p).unwrap(), w))
            .collect()
    })
}

/// "Žiar n.Hronom" and "Žiar nad Hronom" are one town (timetable.town_key).
pub fn town_key(town: &str) -> String {
    let mut t = town.to_string();
    for (re, words) in &rail_words()[4..] {
        t = re.replace_all(&t, *words).into_owned();
    }
    fold(&t).join(" ")
}

fn rail_name(name: &str, towns: &HashMap<String, String>) -> String {
    let mut full = strip(name).to_string();
    for (re, words) in rail_words() {
        full = re.replace_all(&full, *words).into_owned();
    }
    let parts: Vec<&str> = full.split(|c: char| py_space(c) || c == ',' || c == '-').filter(|p| !p.is_empty()).collect();
    for k in (1..=parts.len()).rev() {
        if let Some(town) = towns.get(&town_key(&parts[..k].join(" "))) {
            let rest = parts[k..].join(" ");
            return format!("{town}, {}", if rest.is_empty() { "železničná stanica" } else { &rest });
        }
    }
    full
}

fn with_town(name: &str, town: &str, known: &IndexMap<String, Vec<(f64, f64)>>, at: Option<(f64, f64)>) -> String {
    let first = strip(name.split(',').next().unwrap_or(""));
    let near = at.is_some_and(|(lat, lon)| known.get(first).is_some_and(|ps| ps.iter().any(|&(a, b)| meters(lat, lon, a, b) < 15_000.0)));
    if first == town || near { name.to_string() } else { format!("{town}, {name}") }
}

/// Python's float("..."): what a GTFS coordinate may be written as.
fn py_float(text: &str) -> Result<f64, String> {
    let t = strip(text).replace('_', "");
    match t.to_lowercase().as_str() {
        "nan" | "+nan" | "-nan" => Ok(f64::NAN),
        "inf" | "+inf" | "infinity" | "+infinity" => Ok(f64::INFINITY),
        "-inf" | "-infinity" => Ok(f64::NEG_INFINITY),
        x if x.contains(['i', 'n']) => Err(format!("float {text:?}")),
        _ => t.parse().map_err(|_| format!("float {text:?}")),
    }
}

fn round_even(x: f64) -> i64 {
    x.round_ties_even() as i64
}

// ---- the dashboard's edits (hub.load_map_edits)

#[derive(Default, Clone)]
pub struct StopEdit {
    pub name: String,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub orig_lat: Option<f64>,
    pub orig_lon: Option<f64>,
}

#[derive(Default, Clone)]
pub struct Edits {
    pub stops: IndexMap<String, StopEdit>,
    pub segments: IndexMap<String, Value>,
    pub stations: IndexMap<String, Map<String, Value>>,
    pub children: IndexMap<String, Map<String, Value>>,
    pub routes: IndexMap<String, Value>,
    pub ways: IndexMap<String, Map<String, Value>>,
    pub vias: IndexMap<String, Value>,
    pub extra_stations: Vec<Map<String, Value>>,
    pub extra_trips: Vec<Map<String, Value>>,
    pub links: Vec<Map<String, Value>>,
}

fn object(text: &str) -> Map<String, Value> {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

impl Edits {
    /// The road traces and their checkpoints only (a snap or a drawn trace changes nothing else).
    pub fn load_traces(conn: &Connection) -> Result<(IndexMap<String, Value>, IndexMap<String, Value>), String> {
        let json_of = |v: &Value| serde_json::from_str::<Value>(v.as_str().unwrap_or("null")).unwrap_or(Value::Null);
        let read = |sql: &str| -> Result<IndexMap<String, Value>, String> {
            Ok(crate::admin::rows(conn, sql, &[])?.iter().map(|r| (crate::model::text_of(&r["segment"]), json_of(&r["points"]))).collect())
        };
        Ok((read("SELECT segment, points FROM map_segments")?, read("SELECT segment, points FROM map_vias")?))
    }

    pub fn load(conn: &Connection) -> Result<Edits, String> {
        let mut ed = Edits::default();
        let rows = |sql: &str| crate::admin::rows(conn, sql, &[]);
        let f = |v: &Value| v.as_f64();
        for r in rows("SELECT * FROM map_stops")? {
            let (lat, lon) = (f(&r["lat"]), f(&r["lon"]));
            ed.stops.insert(crate::model::text_of(&r["station_id"]), StopEdit {
                name: crate::model::text_of(&r["name"]), lat, lon,
                orig_lat: if r["orig_lat"].is_null() { lat } else { f(&r["orig_lat"]) },
                orig_lon: if r["orig_lon"].is_null() { lon } else { f(&r["orig_lon"]) },
            });
        }
        let json_of = |v: &Value| serde_json::from_str::<Value>(v.as_str().unwrap_or("null")).unwrap_or(Value::Null);
        (ed.segments, ed.vias) = Edits::load_traces(conn)?;
        for r in rows("SELECT * FROM map_stations")? {
            let mut d = object(r["data"].as_str().unwrap_or("{}"));
            d.insert("name".into(), r["name"].clone());
            ed.stations.insert(crate::model::text_of(&r["station_id"]), d);
        }
        for r in rows("SELECT * FROM map_children")? {
            let mut d = object(r["data"].as_str().unwrap_or("{}"));
            d.insert("name".into(), r["name"].clone());
            d.insert("parent".into(), r["parent_id"].clone());
            ed.children.insert(crate::model::text_of(&r["child_id"]), d);
        }
        for r in rows("SELECT * FROM map_routes")? {
            ed.routes.insert(crate::model::text_of(&r["route_key"]), json_of(&r["stations"]));
        }
        for r in rows("SELECT * FROM map_ways")? {
            ed.ways.insert(crate::model::text_of(&r["way_key"]), object(r["data"].as_str().unwrap_or("{}")));
        }
        for r in rows("SELECT id, kind, data FROM submissions WHERE status='approved' AND kind IN ('stop', 'trip') ORDER BY id")? {
            let mut d = object(r["data"].as_str().unwrap_or("{}"));
            let id = r["id"].as_i64().unwrap_or(0);
            if r["kind"] == "stop" {
                d.insert("id".into(), json!(format!("submitted-{id}")));
                ed.extra_stations.push(d);
            } else {
                d.insert("id".into(), json!(id));
                ed.extra_trips.push(d);
            }
        }
        for r in rows("SELECT id, data FROM admin_lines ORDER BY id")? {
            let id = r["id"].as_i64().unwrap_or(0);
            let d = object(r["data"].as_str().unwrap_or("{}"));
            // hub.line_trips: one trip per departure from the first stop, the others at their minutes after it
            for (k, start) in d.get("departures").and_then(Value::as_array).cloned().unwrap_or_default().iter().enumerate() {
                let start = start.as_i64().unwrap_or(0);
                let stops: Vec<Value> = d.get("stops").and_then(Value::as_array).into_iter().flatten()
                    .map(|p| json!([p[0], start + p[1].as_i64().unwrap_or(0) * 60])).collect();
                let mut x = Map::new();
                for (key, v) in [("id", json!(format!("L{id}-{k}"))), ("tripId", json!(format!("line-{id}-{k}"))), ("line", d.get("line").cloned().unwrap_or(Value::Null)),
                                 ("headsign", d.get("headsign").cloned().unwrap_or(json!(""))), ("operator", d.get("operator").cloned().unwrap_or(json!(""))),
                                 ("weekdays", d.get("weekdays").cloned().unwrap_or(Value::Null)), ("validFrom", d.get("validFrom").cloned().unwrap_or(Value::Null)),
                                 ("validTo", d.get("validTo").cloned().unwrap_or(Value::Null)), ("stops", json!(stops))] {
                    x.insert(key.into(), v);
                }
                ed.extra_trips.push(x);
            }
        }
        for r in rows("SELECT id, data FROM trip_links ORDER BY id")? {
            let mut d = object(r["data"].as_str().unwrap_or("{}"));
            d.insert("id".into(), r["id"].clone());
            ed.links.push(d);
        }
        Ok(ed)
    }
}

// ---- reading a GTFS zip

struct Table {
    cols: HashMap<String, usize>,
    rows: Vec<csv::StringRecord>,
}

impl Table {
    /// r.get(name): None when the column or the value is missing
    fn get<'a>(&self, r: &'a csv::StringRecord, name: &str) -> Option<&'a str> {
        self.cols.get(name).and_then(|&i| r.get(i))
    }
    /// r[name]: an error when the feed hasn't the column (Python's KeyError) or the row is short (None)
    fn req<'a>(&self, r: &'a csv::StringRecord, name: &str) -> Result<&'a str, String> {
        self.get(r, name).ok_or_else(|| format!("no {name}"))
    }
}

fn read_table(zip: &mut zip::ZipArchive<std::fs::File>, name: &str) -> Result<Option<Table>, String> {
    let Ok(mut file) = zip.by_name(name) else { return Ok(None) };
    let mut text = String::new();
    std::io::Read::read_to_string(&mut file, &mut text).map_err(|e| format!("{name}: {e}"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).replace("\r\n", "\n").replace('\r', "\n");
    let mut reader = csv::ReaderBuilder::new().flexible(true).has_headers(true).from_reader(text.as_bytes());
    let cols = reader.headers().map_err(|e| format!("{name}: {e}"))?.iter().enumerate().map(|(i, h)| (h.to_string(), i)).collect();
    let mut rows = Vec::new();
    for r in reader.records() {
        let r = r.map_err(|e| format!("{name}: {e}"))?;
        if r.is_empty() || (r.len() == 1 && r[0].is_empty()) {
            continue;
        }
        rows.push(r);
    }
    Ok(Some(Table { cols, rows }))
}

type RawTrip = (String, String, String, String, String, String, Key, Vec<(i64, String, i64, i64)>);
type Stop = (String, Option<f64>, Option<f64>, String);

// ---- the build

#[derive(Default, Clone)]
pub struct Build {
    pub built: f64,
    pub first_day: NaiveDate,
    pub station_ids: Vec<String>,
    pub names: Vec<String>,
    pub lat: Vec<Option<f64>>,
    pub lon: Vec<Option<f64>>,
    pub words: Vec<Vec<String>>,
    pub weight: Vec<i64>,
    pub by_id: HashMap<String, usize>,
    pub trips: Vec<BTrip>,
    pub trip_index: HashMap<Key, usize>,
    pub services: IndexMap<Key, BTreeSet<i64>>,
    /// feed -> trips read, or None: "failed"
    pub feeds: IndexMap<String, Option<i64>>,
    pub city: HashMap<usize, City>,
    pub city_platforms: IndexMap<String, Value>,
    city_rows: IndexMap<usize, Vec<Row>>,
    platforms_of: HashMap<usize, Vec<String>>,
    city_station_of: IndexMap<String, usize>,
    pub base_trips: IndexMap<usize, BTrip>,
    pub uncut: IndexMap<usize, (BTrip, Option<City>)>,
    feed_blocks: IndexMap<Key, Key>,
    pub deleted: HashSet<usize>,
    orig_names: IndexMap<usize, String>,
    pub places: HashMap<usize, Value>,
    pub zones: HashMap<usize, Value>,
    pub central: HashSet<usize>,
    pub children: IndexMap<usize, Vec<(usize, Value)>>,
    pub parent_of: HashMap<usize, (usize, Value)>,
    pub blocks: Vec<Vec<usize>>,
    pub block_of: HashMap<usize, usize>,
    /// link id -> (trips it ends, trips it goes on as)
    pub manual: IndexMap<String, (Vec<usize>, Vec<usize>)>,
    pub foot: Vec<Vec<(u32, i64)>>,
    way_keys: Option<Vec<Option<String>>>,
    trains_only: HashSet<usize>,
    /// OpenStreetMap's bus stop posts (lat, lon, name, platform number), from osm-posts.json (downloads::osm_posts).
    osm_posts: std::sync::Arc<Vec<Post>>,
    osm_noted: bool,
    pub edits: Edits,
    pub log: Vec<String>,
}

impl Build {
    fn add_station(&mut self, sid: String, name: String, lat: Option<f64>, lon: Option<f64>) -> usize {
        self.station_ids.push(sid.clone());
        self.words.push(fold(&name));
        self.names.push(name);
        self.lat.push(lat);
        self.lon.push(lon);
        self.weight.push(0);
        self.by_id.insert(sid, self.names.len() - 1);
        self.names.len() - 1
    }

    fn point(&self, s: usize) -> Option<(f64, f64)> {
        Some((self.lat[s]?, self.lon[s]?))
    }

    /// feeds: (name, zip) in the feed list's order; city: sadzv's days; dpmbb: dpmbb.json.
    pub fn new(feeds: &[(String, std::path::PathBuf)], today: NaiveDate, city: Vec<Value>, dpmbb: Option<Value>, edits: Edits) -> Build {
        let mut b = Build { built: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()), first_day: today - Duration::days(DAYS_BACK), edits, ..Default::default() };
        b.osm_posts = std::sync::Arc::new(load_posts(&gtfs_dir().join("osm-posts.json")));
        let mut stops: IndexMap<Key, Stop> = IndexMap::new();
        let mut raw: Vec<RawTrip> = Vec::new();
        for (feed, path) in feeds {
            if let Err(e) = b.read_feed(feed, path, &mut stops, &mut raw) {
                b.note(&format!("{feed}: could not read the feed ({e})"));
                b.feeds.insert(feed.clone(), None);
            }
        }
        let station_of = b.stations(&stops);
        for (feed, trip_id, line, headsign, operator, mode, service, mut rows) in raw {
            rows.sort();
            let ids: Vec<Option<usize>> = rows.iter().map(|r| station_of.get(&(feed.clone(), r.1.clone())).copied()).collect();
            let keep: Vec<usize> = (0..ids.len()).filter(|&k| ids[k].is_some()).collect();
            if keep.len() < 2 {
                continue;
            }
            b.trip_index.insert((feed.clone(), trip_id.clone()), b.trips.len());
            let plat = keep.iter().map(|&k| stops[&(feed.clone(), rows[k].1.clone())].3.clone()).collect();
            b.trips.push(BTrip {
                st: keep.iter().map(|&k| ids[k].unwrap()).collect(), arr: keep.iter().map(|&k| rows[k].2).collect(), dep: keep.iter().map(|&k| rows[k].3).collect(),
                plat, feed, id: trip_id, line, headsign, operator, mode, service,
            });
            for s in ids.into_iter().flatten() {
                b.weight[s] += 1;
            }
        }
        b.apply_stop_edits();
        if let Err(e) = b.add_city(city) {
            b.note(&format!("city buses: could not add them ({e})"));
        }
        if let Err(e) = b.add_dpmbb(dpmbb) {
            b.note(&format!("DPMBB: could not add its trips ({e})"));
        }
        b.add_extra();
        b.apply_routes();
        b.apply_stop_edits();
        b.apply_station_edits();
        b.footpaths();
        b.link();
        b
    }

    pub fn note(&mut self, text: &str) {
        self.log.push(text.to_string());
    }

    fn read_feed(&mut self, feed: &str, path: &std::path::Path, stops: &mut IndexMap<Key, Stop>, raw: &mut Vec<RawTrip>) -> Result<(), String> {
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        let last = self.first_day + Duration::days(DAYS_BACK + DAYS_AHEAD);
        let date = |s: &str| NaiveDate::parse_from_str(s, "%Y%m%d").map_err(|e| format!("date {s:?}: {e}"));
        const WEEKDAYS: [&str; 7] = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
        if let Some(t) = read_table(&mut zip, "calendar.txt")? {
            for r in &t.rows {
                let start = date(t.req(r, "start_date")?)?.max(self.first_day);
                let end = date(t.req(r, "end_date")?)?.min(last);
                let key = (feed.to_string(), t.req(r, "service_id")?.to_string());
                let mut on = Vec::new();
                let mut d = start;
                while d <= end {
                    if t.req(r, WEEKDAYS[d.weekday().num_days_from_monday() as usize])? == "1" {
                        on.push((d - self.first_day).num_days());
                    }
                    d += Duration::days(1);
                }
                self.services.entry(key).or_default().extend(on);
            }
        }
        if let Some(t) = read_table(&mut zip, "calendar_dates.txt")? {
            for r in &t.rows {
                let d = date(t.req(r, "date")?)?;
                if !(self.first_day <= d && d <= last) {
                    continue;
                }
                let days = self.services.entry((feed.to_string(), t.req(r, "service_id")?.to_string())).or_default();
                let n = (d - self.first_day).num_days();
                if t.req(r, "exception_type")? == "1" { days.insert(n); } else { days.remove(&n); }
            }
        }
        let town = FEED_TOWN.iter().find(|f| f.0 == feed).map(|f| f.1);
        let rail = RAIL_FEEDS.contains(&feed);
        let mut known: IndexMap<String, Vec<(f64, f64)>> = IndexMap::new();
        if town.is_some() || rail {
            for (name, la, lo, _) in stops.values() {
                let places = known.entry(strip(name.split(',').next().unwrap_or("")).to_string()).or_default();
                if let (Some(a), Some(b)) = (la, lo) {
                    if places.len() < 20 {
                        places.push((*a, *b));
                    }
                }
            }
        }
        let rail_towns: Option<HashMap<String, String>> = rail.then(|| known.keys().map(|k| (town_key(k), k.clone())).collect());
        if let Some(t) = read_table(&mut zip, "stops.txt")? {
            for r in &t.rows {
                if !matches!(t.get(r, "location_type"), None | Some("") | Some("0")) {
                    continue;
                }
                // float(r[k] or 0): a short row's None is 0 too, a feed without the column fails
                let num = |k: &str| -> Result<f64, String> {
                    if !t.cols.contains_key(k) { return Err(format!("no {k}")) }
                    match t.get(r, k) { None | Some("") => Ok(0.0), Some(v) => py_float(v) }
                };
                let (lat, lon) = (num("stop_lat")?, num("stop_lon")?);
                let ok = (47.0 < lat && lat < 51.0 && 16.0 < lon && lon < 23.5) || (35.0 < lat && lat < 60.0 && 5.0 < lon && lon < 30.0);
                let name = clean_name(t.req(r, "stop_name")?);
                let name = match (&rail_towns, town) {
                    (Some(towns), _) => rail_name(&name, towns),
                    (None, Some(town)) => with_town(&name, town, &known, ok.then_some((lat, lon))),
                    _ => name,
                };
                stops.insert((feed.to_string(), t.req(r, "stop_id")?.to_string()),
                             (name, ok.then_some(lat), ok.then_some(lon), strip(t.get(r, "platform_code").unwrap_or("")).to_string()));
            }
        }
        let mut agencies: IndexMap<String, String> = IndexMap::new();
        if let Some(t) = read_table(&mut zip, "agency.txt")? {
            for r in &t.rows {
                agencies.insert(t.get(r, "agency_id").unwrap_or("").to_string(), strip(t.req(r, "agency_name")?).to_string());
            }
        }
        let first_agency = agencies.values().next().cloned().unwrap_or_default();
        let mut routes: HashMap<String, (String, String, String)> = HashMap::new();
        if let Some(t) = read_table(&mut zip, "routes.txt")? {
            for r in &t.rows {
                let short = strip(t.req(r, "route_short_name")?);
                let line = if short.is_empty() { strip(t.req(r, "route_long_name")?) } else { short };
                let operator = agencies.get(t.get(r, "agency_id").unwrap_or("")).cloned().unwrap_or_else(|| first_agency.clone());
                routes.insert(t.req(r, "route_id")?.to_string(), (line.to_string(), operator, mode_of(t.req(r, "route_type")?)?));
            }
        }
        let mut trips: IndexMap<String, (String, String, String, String, Key, Vec<(i64, String, i64, i64)>)> = IndexMap::new();
        if let Some(t) = read_table(&mut zip, "trips.txt")? {
            for r in &t.rows {
                let service = t.req(r, "service_id")?;
                let key = (feed.to_string(), service.to_string());
                if service.is_empty() || !self.services.get(&key).is_some_and(|d| !d.is_empty()) {
                    continue;
                }
                let (line, operator, mode) = routes.get(t.req(r, "route_id")?).cloned().unwrap_or_else(|| (String::new(), String::new(), "bus".into()));
                let trip_id = t.req(r, "trip_id")?.to_string();
                trips.insert(trip_id.clone(), (line, clean_name(t.get(r, "trip_headsign").unwrap_or("")), operator, mode, key, Vec::new()));
                if let Some(block) = t.get(r, "block_id").filter(|b| !b.is_empty()) {
                    self.feed_blocks.insert((feed.to_string(), trip_id), (feed.to_string(), block.to_string()));
                }
            }
        }
        if let Some(t) = read_table(&mut zip, "stop_times.txt")? {
            for r in &t.rows {
                let Some(trip) = trips.get_mut(t.req(r, "trip_id")?) else { continue };
                if t.get(r, "pickup_type") == Some("1") && t.get(r, "drop_off_type") == Some("1") {
                    continue;
                }
                let (a, d) = (t.req(r, "arrival_time")?, t.req(r, "departure_time")?);
                let (arr, dep) = (if a.is_empty() { d } else { a }, if d.is_empty() { a } else { d });
                if !arr.is_empty() && !dep.is_empty() {
                    let seq: i64 = strip(t.req(r, "stop_sequence")?).parse().map_err(|_| "stop_sequence".to_string())?;
                    trip.5.push((seq, t.req(r, "stop_id")?.to_string(), seconds(arr)?, seconds(dep)?));
                }
            }
        }
        let n = trips.len() as i64;
        for (trip_id, (line, headsign, operator, mode, service, st)) in trips {
            raw.push((feed.to_string(), trip_id, line, headsign, operator, mode, service, st));
        }
        self.feeds.insert(feed.to_string(), Some(n));
        Ok(())
    }

    fn stations(&mut self, stops: &IndexMap<Key, Stop>) -> HashMap<Key, usize> {
        let mut by_name: IndexMap<&str, Vec<(&Key, Option<f64>, Option<f64>)>> = IndexMap::new();
        for (key, (name, lat, lon, _)) in stops {
            by_name.entry(name.as_str()).or_default().push((key, *lat, *lon));
        }
        let mut station_of = HashMap::new();
        for (name, mut members) in by_name {
            members.sort_by_key(|m| m.1.is_none());
            // [anchor lat, lon, keys, coords]
            let mut clusters: Vec<(Option<f64>, Option<f64>, Vec<&Key>, Vec<(f64, f64)>)> = Vec::new();
            for (key, lat, lon) in members {
                let home = if clusters.is_empty() {
                    None
                } else {
                    clusters.iter().position(|c| match (lat, lon, c.0, c.1) {
                        (None, ..) => true,
                        (Some(la), Some(lo), Some(a), Some(b)) => meters(a, b, la, lo) <= SAME_NAME_M,
                        _ => false, // a cluster without a place only comes after every placed stop
                    })
                };
                let i = home.unwrap_or_else(|| {
                    clusters.push((lat, lon, Vec::new(), Vec::new()));
                    clusters.len() - 1
                });
                clusters[i].2.push(key);
                if let (Some(a), Some(b)) = (lat, lon) {
                    clusters[i].3.push((a, b));
                }
            }
            let base = fold(name).join(" ");
            let count = clusters.len();
            clusters.sort_by_key(|c| std::cmp::Reverse(c.2.len()));
            for (n, (_, _, keys, coords)) in clusters.into_iter().enumerate() {
                let mut sid = if n == 0 { base.clone() } else { format!("{base}~{n}") };
                let mut extra = count;
                while self.by_id.contains_key(&sid) {
                    sid = format!("{base}~{extra}");
                    extra += 1;
                }
                let avg = |f: fn(&(f64, f64)) -> f64| (!coords.is_empty()).then(|| coords.iter().map(f).fold(0.0, |a, x| a + x) / coords.len() as f64);
                let index = self.add_station(sid, name.to_string(), avg(|c| c.0), avg(|c| c.1));
                for key in keys {
                    station_of.insert(key.clone(), index);
                }
            }
        }
        station_of
    }

    pub fn apply_stop_edits(&mut self) -> usize {
        let mut placed = 0;
        let edits: Vec<(String, StopEdit)> = self.edits.stops.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (sid, e) in edits {
            let s = self.by_id.get(&sid).copied().or_else(|| {
                (0..self.names.len()).find(|&i| self.names[i] == e.name && self.point(i).is_some_and(|(a, b)| match (e.orig_lat, e.orig_lon) {
                    (Some(x), Some(y)) => meters(a, b, x, y) <= 500.0,
                    _ => false,
                }))
            });
            if let Some(s) = s {
                self.lat[s] = e.lat;
                self.lon[s] = e.lon;
                placed += 1;
            }
        }
        placed
    }

    pub fn station_groups(&self) -> Vec<BTreeSet<&'static str>> {
        let mut groups = vec![BTreeSet::new(); self.names.len()];
        for t in &self.trips {
            let g = trip_group(t);
            for &s in &t.st {
                groups[s].insert(g);
            }
        }
        groups
    }

    fn city_station(&mut self, name: &str, lat: f64, lon: f64) -> usize {
        let words = fold(name);
        let named = |b: &Build, s: usize| -> bool {
            let n = &b.names[s];
            let own = if let Some((_, rest)) = n.split_once(',') { fold(rest) } else { b.words[s].clone() };
            !own.is_empty() && !words.is_empty() && (match_score(&own, &words).is_some() || match_score(&words, &own).is_some())
        };
        let mut near: Vec<(f64, usize)> = Vec::new();
        for s in 0..self.names.len() {
            let Some((a, b)) = self.point(s) else { continue };
            if (a - lat).abs() > 0.05 || (b - lon).abs() > 0.07 || self.trains_only.contains(&s) {
                continue;
            }
            near.push((meters(lat, lon, a, b), s));
        }
        near.sort_by(|x, y| x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal));
        for &(d, s) in &near {
            if (d <= 120.0 && named(self, s)) || d <= 25.0 {
                return s;
            }
        }
        let town = near.iter().find(|(d, s)| self.names[*s].contains(',') && *d < 5000.0).map(|(_, s)| strip(self.names[*s].split(',').next().unwrap()).to_string());
        if let Some(town) = &town {
            let prefix = format!("{town},");
            let fits: Vec<usize> = (0..self.names.len()).filter(|&s| self.lat[s].is_none() && self.names[s].starts_with(&prefix) && named(self, s)).collect();
            if let Some(&s) = fits.iter().min_by_key(|&&s| {
                let rest = fold(self.names[s].split_once(',').unwrap().1).len() as i64;
                ((rest - words.len() as i64).abs(), self.names[s].chars().count())
            }) {
                self.lat[s] = Some(lat);
                self.lon[s] = Some(lon);
                return s;
            }
        }
        let display = match &town {
            Some(town) if fold(name).iter().take(fold(town).len()).cloned().collect::<Vec<_>>() != fold(town) => clean_name(&format!("{town}, {name}")),
            _ => clean_name(name),
        };
        let base = fold(&display).join(" ");
        let (mut sid, mut n) = (base.clone(), 1);
        while self.by_id.contains_key(&sid) {
            sid = format!("{base}~{n}");
            n += 1;
        }
        self.add_station(sid, display, Some(lat), Some(lon))
    }

    fn add_city(&mut self, collections: Vec<Value>) -> Result<(), String> {
        let mut collections: Vec<Value> = collections.into_iter().filter(|c| truthy(c.get("trips"))).collect();
        if collections.is_empty() {
            return Ok(());
        }
        collections.sort_by(|a, b| crate::model::text_of(&a["date"]).cmp(&crate::model::text_of(&b["date"])));
        let kind = |d: NaiveDate| d.weekday().num_days_from_monday().max(4);
        let read: Vec<NaiveDate> = collections.iter().map(|c| NaiveDate::parse_from_str(c["date"].as_str().unwrap_or(""), "%Y-%m-%d").map_err(|e| e.to_string())).collect::<Result<_, _>>()?;
        let mut used: HashMap<NaiveDate, BTreeSet<i64>> = HashMap::new();
        for n in 0..=DAYS_BACK + DAYS_AHEAD {
            let d = self.first_day + Duration::days(n);
            let pick = if read.contains(&d) { Some(d) } else { read.iter().rev().find(|&&r| r < d && kind(r) == kind(d) && (d - r).num_days() <= CITY_REUSE_DAYS).copied() };
            if let Some(p) = pick {
                used.entry(p).or_default().insert(n);
            }
        }
        for c in &collections {
            for (k, v) in c["platforms"].as_object().ok_or("platforms")? {
                self.city_platforms.insert(k.clone(), v.clone());
            }
        }
        // stop id (as Python keys it: the value with its type) -> [(platform id, name, lat, lon)]
        let mut stops: IndexMap<String, Vec<(String, String, f64, f64)>> = IndexMap::new();
        for (pid, p) in &self.city_platforms {
            let f = |i: usize| p[i].as_f64().ok_or_else(|| format!("platform {pid}"));
            stops.entry(crate::writes::py_dumps(&p[4])).or_default().push((pid.clone(), crate::model::text_of(&p[0]), f(1)?, f(2)?));
        }
        let groups = self.station_groups();
        self.trains_only = (0..self.names.len()).filter(|&s| groups[s].len() == 1 && groups[s].contains("rail")).collect();
        let mut station_of: IndexMap<String, usize> = IndexMap::new();
        let mut platforms_of: HashMap<usize, Vec<String>> = HashMap::new();
        for members in stops.values() {
            // ponytail: a tie between names goes to the first seen (Python takes whichever its set has first)
            let mut best: Option<(&String, usize)> = None;
            for m in members {
                let n = members.iter().filter(|x| x.1 == m.1).count();
                if best.is_none_or(|b| n > b.1) {
                    best = Some((&m.1, n));
                }
            }
            let name = best.unwrap().0.clone();
            let lat = members.iter().fold(0.0, |a, m| a + m.2) / members.len() as f64;
            let lon = members.iter().fold(0.0, |a, m| a + m.3) / members.len() as f64;
            let s = self.city_station(&name, lat, lon);
            for m in members {
                station_of.insert(m.0.clone(), s);
                platforms_of.entry(s).or_default().push(m.0.clone());
            }
        }
        let mut count = 0;
        for (c, day) in collections.iter().zip(&read) {
            let date = crate::model::text_of(&c["date"]);
            let service = ("sadzv".to_string(), date.clone());
            let days = used.get(day).cloned().unwrap_or_default();
            let empty = days.is_empty();
            self.services.insert(service.clone(), days);
            if empty {
                continue;
            }
            for t in c["trips"].as_array().ok_or("trips")? {
                let rows: Vec<Row> = t["stops"].as_array().ok_or("stops")?.iter().filter_map(|p| {
                    let pid = py_str(&p[0]);
                    station_of.get(&pid).map(|&s| Row { s, secs: p[1].as_i64().unwrap_or(0), plat: pid, arr: None })
                }).collect();
                if rows.len() < 2 {
                    continue;
                }
                let index = self.trips.len();
                let trip_id = format!("{}-{}-{}-{}", date.replace('-', ""), py_str(&t["lineId"]), py_str(&t["route"]), py_str(&t["trip"]));
                self.trip_index.insert((CITY_FEED.into(), trip_id.clone()), index);
                self.city.insert(index, City { line_id: t["lineId"].clone(), route: t["route"].clone(), trip: t["trip"].clone(), line: t["line"].clone(), pids: rows.iter().map(|r| r.plat.clone()).collect() });
                let first_lat = self.lat[rows[0].s];
                self.trips.push(BTrip {
                    feed: CITY_FEED.into(), id: trip_id, line: py_str(&t["line"]), headsign: clean_name(t["headsign"].as_str().unwrap_or("")),
                    operator: (if first_lat.is_some_and(|l| l > 48.66) { "MHD Banská Bystrica" } else { "MHD Zvolen" }).into(), mode: "bus".into(), service: service.clone(),
                    st: rows.iter().map(|r| r.s).collect(), arr: rows.iter().map(|r| r.secs).collect(), dep: rows.iter().map(|r| r.secs).collect(),
                    plat: rows.iter().map(|r| self.platform_number(&r.plat)).collect(),
                });
                for r in &rows {
                    self.weight[r.s] += 1;
                }
                self.city_rows.insert(index, rows);
                count += 1;
            }
        }
        self.feeds.insert(CITY_FEED.into(), Some(count));
        self.platforms_of = platforms_of;
        self.city_station_of = station_of;
        self.apply_routes();
        Ok(())
    }

    fn platform_number(&self, pid: &str) -> String {
        self.city_platforms.get(pid).map_or_else(String::new, |p| py_str(&p[3]))
    }

    fn add_dpmbb(&mut self, data: Option<Value>) -> Result<(), String> {
        let Some(data) = data.filter(|d| truthy(Some(d))) else { return Ok(()) };
        let bb = |b: &Build, s: usize| b.point(s).is_some_and(|(a, o)| 48.66 < a && a < 48.80 && 19.0 < o && o < 19.3);
        let key = |name: &str| fold(name).concat();
        let mut by_name: HashMap<String, Option<usize>> = HashMap::new();
        for (pid, &s) in &self.city_station_of {
            if bb(self, s) {
                by_name.entry(key(&crate::model::text_of(&self.city_platforms[pid][0]))).or_insert(Some(s));
            }
        }
        let town: Vec<usize> = (0..self.names.len()).filter(|&s| self.names[s].starts_with("Banská Bystrica,") && bb(self, s)).collect();
        let mut station = |b: &Build, name: &str| -> Option<usize> {
            if let Some(s) = by_name.get(&key(name)) {
                return *s;
            }
            let words = fold(name);
            let fits: Vec<usize> = town.iter().copied().filter(|&s| {
                let rest = fold(b.names[s].split_once(',').unwrap().1);
                rest.len() >= 2 && match_score(&rest, &words).is_some()
            }).collect();
            let s = fits.iter().copied().min_by_key(|&s| b.names[s].chars().count());
            by_name.insert(key(name), s);
            s
        };
        let mut have: HashSet<(String, usize, i64, i64)> = HashSet::new();
        for t in &self.trips {
            if t.feed == CITY_FEED {
                for &n in self.services.get(&t.service).into_iter().flatten() {
                    for (&s, &secs) in t.st.iter().zip(&t.dep) {
                        have.insert((t.line.clone(), s, secs.rem_euclid(86400), n));
                    }
                }
            }
        }
        let (mut added, mut same) = (0, 0);
        let mut missing: BTreeSet<String> = BTreeSet::new();
        let operator = data.get("operator").map(py_str).unwrap_or_else(|| "DPMBB".into());
        for x in data.get("trips").and_then(Value::as_array).cloned().unwrap_or_default() {
            let mut rows: Vec<(usize, i64)> = Vec::new();
            for p in x["stops"].as_array().ok_or("stops")? {
                let name = crate::model::text_of(&p[0]);
                match station(self, &name) {
                    None => {
                        missing.insert(name);
                    }
                    Some(s) if rows.last().is_none_or(|r| r.0 != s) => rows.push((s, p[1].as_i64().unwrap_or(0))),
                    _ => {}
                }
            }
            if rows.len() < 2 {
                continue;
            }
            let start = x.get("validFrom").filter(|v| truthy(Some(v))).map(py_str).unwrap_or_else(|| "0000-00-00".into());
            let enough = 2.max(rows.len() / 2);
            let line = py_str(&x["line"]);
            let days: Vec<i64> = x["days"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
            let runs: BTreeSet<i64> = (0..=DAYS_BACK + DAYS_AHEAD).filter(|&n| {
                let d = self.first_day + Duration::days(n);
                days.contains(&(d.weekday().num_days_from_monday() as i64)) && d.format("%Y-%m-%d").to_string() >= start
                    && rows.iter().filter(|&&(s, secs)| have.contains(&(line.clone(), s, secs.rem_euclid(86400), n))).count() < enough
            }).collect();
            if runs.is_empty() {
                same += 1;
                continue;
            }
            let trip_id = format!("{line}-{}", py_str(&x["trip"]));
            let service = (DPMBB_FEED.to_string(), trip_id.clone());
            self.services.insert(service.clone(), runs);
            self.trip_index.insert((DPMBB_FEED.into(), trip_id.clone()), self.trips.len());
            let times: Vec<i64> = rows.iter().map(|r| r.1).collect();
            self.trips.push(BTrip {
                feed: DPMBB_FEED.into(), id: trip_id, line, headsign: self.names[rows[rows.len() - 1].0].clone(), operator: operator.clone(), mode: "trolleybus".into(),
                service, st: rows.iter().map(|r| r.0).collect(), arr: times.clone(), dep: times, plat: vec![String::new(); rows.len()],
            });
            for r in &rows {
                self.weight[r.0] += 1;
            }
            added += 1;
        }
        self.feeds.insert(DPMBB_FEED.into(), Some(added));
        let missing = if missing.is_empty() { String::new() } else { format!("; stops not found: {}", missing.into_iter().collect::<Vec<_>>().join(", ")) };
        self.note(&format!("DPMBB: {added} trips added, {same} already in sadzv{missing}"));
        Ok(())
    }

    fn add_extra(&mut self) {
        for st in self.edits.extra_stations.clone() {
            let id = py_str(&st["id"]);
            if self.by_id.contains_key(&id) {
                continue;
            }
            self.add_station(id, crate::model::text_of(st.get("name").unwrap_or(&Value::Null)), st.get("lat").and_then(Value::as_f64), st.get("lon").and_then(Value::as_f64));
        }
        for x in self.edits.extra_trips.clone() {
            let stops: Vec<(Option<usize>, i64)> = x.get("stops").and_then(Value::as_array).into_iter().flatten()
                .map(|p| (p[0].as_str().and_then(|sid| self.by_id.get(sid).copied()), p[1].as_i64().or_else(|| p[1].as_f64().map(|f| f as i64)).unwrap_or(0))).collect();
            let id = py_str(x.get("id").unwrap_or(&Value::Null));
            if stops.len() < 2 || stops.iter().any(|s| s.0.is_none()) {
                self.note(&format!("submission {id}: a stop of it is no longer in the timetable, left out"));
                continue;
            }
            let service = ("extra".to_string(), id.clone());
            let text = |k: &str, or: &str| x.get(k).filter(|v| truthy(Some(v))).map(py_str).unwrap_or_else(|| or.to_string());
            let (start, end) = (text("validFrom", "0000-00-00"), text("validTo", "9999-99-99"));
            let weekdays: Vec<f64> = x.get("weekdays").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_f64).collect();
            let days = (0..=DAYS_BACK + DAYS_AHEAD).filter(|&n| {
                let d = self.first_day + Duration::days(n);
                let iso = d.format("%Y-%m-%d").to_string();
                weekdays.contains(&(d.weekday().num_days_from_monday() as f64)) && start <= iso && iso <= end
            }).collect();
            self.services.insert(service.clone(), days);
            let trip_id = text("tripId", &format!("submission-{id}"));
            self.trip_index.insert(("extra".into(), trip_id.clone()), self.trips.len());
            let st: Vec<usize> = stops.iter().map(|s| s.0.unwrap()).collect();
            let times: Vec<i64> = stops.iter().map(|s| s.1).collect();
            let headsign = text("headsign", &self.names[st[st.len() - 1]].clone());
            self.trips.push(BTrip {
                feed: "extra".into(), id: trip_id, line: py_str(x.get("line").unwrap_or(&Value::Null)), headsign, operator: text("operator", ""), mode: "bus".into(), service,
                plat: vec![String::new(); st.len()], arr: times.clone(), dep: times, st: st.clone(),
            });
            for s in st {
                self.weight[s] += 1;
            }
        }
    }

    pub fn way_key(&self, t: &BTrip) -> String {
        use sha1::Digest;
        let mut parts = vec![t.feed.as_str(), t.line.as_str()];
        parts.extend(t.st.iter().map(|&s| self.station_ids[s].as_str()));
        format!("g:{}", &format!("{:x}", sha1::Sha1::digest(parts.join("|").as_bytes()))[..16])
    }

    fn way_keys(&mut self) -> Vec<Option<String>> {
        if self.way_keys.as_ref().is_none_or(|k| k.len() != self.trips.len()) {
            let keys = (0..self.trips.len()).map(|i| {
                let trip = &self.trips[i];
                if trip.feed == "extra" {
                    None
                } else if let Some(c) = self.city.get(&i) {
                    Some(format!("{}-{}", py_str(&c.line_id), py_str(&c.route)))
                } else {
                    Some(self.way_key(self.base_trips.get(&i).unwrap_or(trip)))
                }
            }).collect();
            self.way_keys = Some(keys);
        }
        self.way_keys.clone().unwrap()
    }

    /// The ways' stops set in the map editor (timetable.apply_routes).
    pub fn apply_routes(&mut self) {
        let routes = self.edits.routes.clone();
        self.uncut_all();
        let city_rows: Vec<(usize, Vec<Row>)> = self.city_rows.iter().map(|(k, v)| (*k, v.clone())).collect();
        for (index, rows) in city_rows {
            let city = self.city[&index].clone();
            let own = routes.get(&format!("{}-{}", py_str(&city.line_id), py_str(&city.route))).filter(|o| truthy(Some(o)));
            let new = match own {
                Some(own) => self.own_stops(&rows, own, true).unwrap_or(rows),
                None => rows,
            };
            let t = &mut self.trips[index];
            t.st = new.iter().map(|r| r.s).collect();
            t.arr = new.iter().map(|r| r.secs).collect();
            t.dep = t.arr.clone();
            let plat: Vec<String> = new.iter().map(|r| self.platform_number(&r.plat)).collect();
            self.trips[index].plat = plat;
            self.city.get_mut(&index).unwrap().pids = new.iter().map(|r| r.plat.clone()).collect();
        }
        for (index, base) in std::mem::take(&mut self.base_trips) {
            self.trips[index] = base;
        }
        let ways: HashSet<&String> = routes.keys().filter(|k| k.starts_with("g:")).collect();
        if !ways.is_empty() {
            for (index, key) in self.way_keys().into_iter().enumerate() {
                let Some(key) = key.filter(|k| ways.contains(k)) else { continue };
                let trip = self.trips[index].clone();
                let rows: Vec<Row> = (0..trip.st.len()).map(|k| Row { s: trip.st[k], secs: trip.dep[k], plat: trip.plat[k].clone(), arr: Some(trip.arr[k]) }).collect();
                let Some(new) = self.own_stops(&rows, &routes[&key], false) else { continue };
                self.base_trips.insert(index, trip.clone());
                let t = &mut self.trips[index];
                t.st = new.iter().map(|r| r.s).collect();
                t.arr = new.iter().map(|r| r.arr.unwrap_or(r.secs)).collect();
                t.dep = new.iter().map(|r| r.secs).collect();
                t.plat = new.iter().map(|r| r.plat.clone()).collect();
            }
        }
        self.cut();
    }

    fn uncut_all(&mut self) {
        for (index, (trip, city)) in std::mem::take(&mut self.uncut) {
            self.trips[index] = trip;
            if let Some(c) = city {
                self.city.insert(index, c);
            }
        }
    }

    /// Stops deleted and ways renamed or hidden in the map editor (timetable._cut).
    fn cut(&mut self) {
        self.uncut_all();
        self.services.insert(never(), BTreeSet::new());
        let ways = self.edits.ways.clone();
        if self.deleted.is_empty() && ways.is_empty() {
            return;
        }
        let keys = if ways.is_empty() { Vec::new() } else { self.way_keys() };
        for index in 0..self.trips.len() {
            let trip = self.trips[index].clone();
            let mut e: Map<String, Value> = Map::new();
            if !ways.is_empty() {
                let rows = [ways.get(&format!("l:{}|{}", trip.operator, trip.line)), keys[index].as_ref().and_then(|k| ways.get(k))];
                for row in rows.into_iter().flatten() {
                    for (k, v) in row {
                        if truthy(Some(v)) {
                            e.insert(k.clone(), v.clone());
                        }
                    }
                }
            }
            if e.is_empty() && trip.st.iter().all(|s| !self.deleted.contains(s)) {
                continue;
            }
            let keep: Vec<usize> = (0..trip.st.len()).filter(|&k| !self.deleted.contains(&trip.st[k])).collect();
            let city = self.city.get(&index).cloned();
            self.uncut.insert(index, (trip.clone(), city.clone()));
            let mut trip = trip;
            if !e.is_empty() {
                let pick = |k: &str, or: &str| e.get(k).map(py_str).unwrap_or_else(|| or.to_string());
                trip.line = pick("line", &trip.line);
                trip.headsign = pick("headsign", &trip.headsign);
                trip.operator = pick("operator", &trip.operator);
                if truthy(e.get("hidden")) {
                    trip.service = never();
                }
                self.trips[index] = trip.clone();
            }
            if keep.len() == trip.st.len() {
                continue;
            }
            if keep.len() < 2 {
                self.trips[index].service = never();
                continue;
            }
            let t = &mut self.trips[index];
            t.st = keep.iter().map(|&k| trip.st[k]).collect();
            t.arr = keep.iter().map(|&k| trip.arr[k]).collect();
            t.dep = keep.iter().map(|&k| trip.dep[k]).collect();
            t.plat = keep.iter().map(|&k| trip.plat[k].clone()).collect();
            if let Some(mut c) = city {
                c.pids = keep.iter().map(|&k| c.pids[k].clone()).collect();
                self.city.insert(index, c);
            }
        }
    }

    /// A way's stops as set in the map editor, timed from the trip's own (timetable._own_stops); None: unchanged.
    fn own_stops(&self, rows: &[Row], own: &Value, city: bool) -> Option<Vec<Row>> {
        let own_platform: HashMap<usize, String> = rows.iter().map(|r| (r.s, r.plat.clone())).collect();
        let platform = |s: usize, near: &str| -> String {
            if let Some(p) = own_platform.get(&s) {
                return p.clone();
            }
            if !city {
                return String::new();
            }
            self.platforms_of.get(&s).and_then(|p| p.first()).cloned().unwrap_or_else(|| near.to_string())
        };
        let want: Vec<usize> = own.as_array().into_iter().flatten().filter_map(|x| x.as_str().and_then(|x| self.by_id.get(x).copied())).collect();
        let mine: Vec<usize> = rows.iter().map(|r| r.s).collect();
        let at: HashMap<usize, usize> = mine.iter().enumerate().map(|(n, &s)| (s, n)).collect();
        let mut pairs: Vec<(usize, usize)> = want.iter().enumerate().filter_map(|(i, s)| at.get(s).map(|&j| (i, j))).collect();
        if at.len() != mine.len() || pairs.windows(2).any(|w| w[0].1 >= w[1].1) {
            let (n, m) = (want.len(), mine.len());
            let mut run = vec![vec![0usize; m + 1]; n + 1];
            for i in (0..n).rev() {
                for j in (0..m).rev() {
                    run[i][j] = if want[i] == mine[j] { run[i + 1][j + 1] + 1 } else { run[i + 1][j].max(run[i][j + 1]) };
                }
            }
            pairs.clear();
            let (mut i, mut j) = (0, 0);
            while i < n && j < m {
                if want[i] == mine[j] {
                    pairs.push((i, j));
                    i += 1;
                    j += 1;
                } else if run[i + 1][j] >= run[i][j + 1] {
                    i += 1;
                } else {
                    j += 1;
                }
            }
        }
        if pairs.len() < 2 {
            return None;
        }
        let known: HashMap<usize, Row> = pairs.iter().map(|&(i, j)| (i, rows[j].clone())).collect();
        let (first, last) = (pairs[0].0, pairs[pairs.len() - 1].0);
        let mut out: Vec<Row> = Vec::new();
        let mut i = first;
        let leg = |x: usize, y: usize, none: f64| match (self.point(x), self.point(y)) {
            (Some(p), Some(q)) => meters(p.0, p.1, q.0, q.1),
            _ => none,
        };
        while i <= last {
            if let Some(r) = known.get(&i) {
                out.push(r.clone());
                i += 1;
                continue;
            }
            let j = (i..=last).find(|j| known.contains_key(j)).unwrap();
            let (a, b) = (out[out.len() - 1].clone(), known[&j].clone());
            let mut chain = vec![a.s];
            chain.extend(&want[i..j]);
            chain.push(b.s);
            let legs: Vec<f64> = chain.windows(2).map(|w| leg(w[0], w[1], 1.0)).collect();
            let sum = legs.iter().fold(0.0, |x, y| x + y);
            let total = if sum == 0.0 { 1.0 } else { sum };
            let mut run_m = 0.0;
            for (&s, &l) in want[i..j].iter().zip(&legs) {
                run_m += l;
                out.push(Row { s, secs: a.secs + round_even((b.secs - a.secs) as f64 * run_m / total), plat: platform(s, &a.plat), arr: None });
            }
            i = j;
        }
        let span = out.windows(2).fold(0.0, |x, w| x + leg(w[0].s, w[1].s, 400.0));
        let (o0, on) = (out[0].secs, out[out.len() - 1].secs);
        let speed = if on > o0 && span != 0.0 { span / (on - o0) as f64 } else { 5.5 };
        for &s in &want[last + 1..] {
            let p = out[out.len() - 1].clone();
            out.push(Row { s, secs: p.secs + round_even(leg(p.s, s, 400.0) / speed), plat: platform(s, &p.plat), arr: None });
        }
        for &s in want[..first].iter().rev() {
            let p = out[0].clone();
            out.insert(0, Row { s, secs: p.secs - round_even(leg(s, p.s, 400.0) / speed), plat: platform(s, &p.plat), arr: None });
        }
        Some(out)
    }

    fn edited(&self, sid: &str, name: Option<&Value>) -> Option<usize> {
        if let Some(&s) = self.by_id.get(sid) {
            return Some(s);
        }
        let name = name.and_then(Value::as_str)?;
        let same: Vec<usize> = (0..self.names.len()).filter(|&i| self.names[i] == name).take(2).collect();
        (same.len() == 1).then(|| same[0])
    }

    /// Stations set up in the dashboard: renamed, deleted, places, zones, central ones and their sub-stations.
    pub fn apply_station_edits(&mut self) {
        self.places.clear();
        self.zones.clear();
        self.central.clear();
        self.children.clear();
        self.parent_of.clear();
        for (s, name) in std::mem::take(&mut self.orig_names) {
            self.words[s] = fold(&name);
            self.names[s] = name;
        }
        let was = std::mem::take(&mut self.deleted);
        for (sid, e) in self.edits.stations.clone() {
            let Some(s) = self.edited(&sid, e.get("name")) else { continue };
            if let Some(rename) = e.get("rename").filter(|v| truthy(Some(v))) {
                let rename = py_str(rename);
                self.orig_names.insert(s, self.names[s].clone());
                self.words[s] = fold(&rename);
                self.names[s] = rename;
            }
            if truthy(e.get("deleted")) {
                self.deleted.insert(s);
            }
            if truthy(e.get("places")) {
                self.places.insert(s, e["places"].clone());
            }
            if truthy(e.get("zone")) {
                self.zones.insert(s, e["zone"].clone());
            }
            if truthy(e.get("central")) {
                self.central.insert(s);
            }
        }
        for (sid, e) in self.edits.children.clone() {
            let child = self.edited(&sid, e.get("name"));
            let parent = e.get("parent").and_then(Value::as_str).and_then(|p| self.by_id.get(p).copied());
            let (Some(child), Some(parent)) = (child, parent) else { continue };
            if child == parent {
                continue;
            }
            let or = |k: &str, d: Value| e.get(k).filter(|v| truthy(Some(v))).cloned().unwrap_or(d);
            let info = json!({"label": or("label", json!("")), "platform": or("platform", json!("")), "lines": or("lines", json!([])), "directions": or("directions", json!([]))});
            self.children.entry(parent).or_default().push((child, info.clone()));
            self.parent_of.insert(child, (parent, info));
        }
        if self.deleted != was {
            self.cut();
        }
        self.add_osm_posts();
        self.add_station_platforms();
    }

    /// 2.15.0: the platform each trip leaves from at a bus station, from the operator's per-platform departure lists
    /// (gtfs/station-platforms.json: {"stations": {"Zvolen, AS": {"060101/13": "13", ...}}}; key = line/trip number of
    /// the CIS trip id L<line>-<date>-<dir>-<trip>).
    fn add_station_platforms(&mut self) {
        let Ok(text) = std::fs::read_to_string(gtfs_dir().join("station-platforms.json")) else { return };
        let Ok(d) = serde_json::from_str::<Value>(&text) else {
            self.note("station-platforms.json: not read");
            return;
        };
        let Some(stations) = d["stations"].as_object() else { return };
        for (name, table) in stations {
            let Some(table) = table.as_object() else { continue };
            let mut set = 0;
            for t in &mut self.trips {
                let Some((line, rest)) = t.id.strip_prefix('L').and_then(|r| r.split_once('-')) else { continue };
                let Some(p) = rest.rsplit('-').next().and_then(|n| table.get(&format!("{line}/{n}"))).and_then(Value::as_str) else { continue };
                // the trip leaves from there: not where it ends
                for k in 0..t.st.len().saturating_sub(1) {
                    if self.names[t.st[k]] == *name {
                        t.plat[k] = p.to_string();
                        set += 1;
                    }
                }
            }
            self.log.push(format!("{name}: {set} departures given their platform from the operator's list ({} listed)", table.len()));
        }
    }

    /**
     * OpenStreetMap's stop posts as a station's places, where the dashboard has none: each at its real spot with its
     * number. A bus then stops at the one its road trace ends at, or the one on its side of the road (query::platform_for);
     * the dashboard's snapping ends traces at them too. Stations an admin set up (places, sub-stations), central ones and
     * bus stations (more than 4 posts) are left alone.
     */
    fn add_osm_posts(&mut self) {
        if self.osm_posts.is_empty() {
            return;
        }
        let cell = |lat: f64, lon: f64| ((lat * 100.0).floor() as i32, (lon * 100.0).floor() as i32);
        let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for s in 0..self.names.len() {
            if let (Some(la), Some(lo)) = (self.lat[s], self.lon[s]) {
                grid.entry(cell(la, lo)).or_default().push(s);
            }
        }
        let mut found: HashMap<usize, Vec<&Post>> = HashMap::new();
        for p in self.osm_posts.iter() {
            let (ci, cj) = cell(p.0, p.1);
            // every station of that stop: the same stop is a station per feed (regional, city, ...)
            for di in -1..=1 {
                for dj in -1..=1 {
                    for &s in grid.get(&(ci + di, cj + dj)).into_iter().flatten() {
                        let d = meters(p.0, p.1, self.lat[s].unwrap(), self.lon[s].unwrap());
                        if if p.2.is_empty() { d <= 25.0 } else { d <= 200.0 && same_stop(&p.2, &self.names[s]) } {
                            found.entry(s).or_default().push(p);
                        }
                    }
                }
            }
        }
        let mut added = 0;
        let mut station_notes = Vec::new();
        for (s, posts) in found {
            if self.children.contains_key(&s) || self.parent_of.contains_key(&s) || self.deleted.contains(&s) {
                continue;
            }
            let mut kept: Vec<&Post> = Vec::new();
            for p in posts {
                if !kept.iter().any(|k| meters(k.0, k.1, p.0, p.1) < 5.0) {
                    kept.push(p);
                }
            }
            let numbered: Vec<&Post> = kept.iter().copied().filter(|p| !p.3.is_empty()).collect();
            // 2.14.1: a bus station (numbered platforms in OpenStreetMap). Positions and numbers only: which bus leaves from
            // which platform no source says, so it is wired in the dashboard (lines, directions, a trace ended at a bay).
            let bus_station = kept.len() > 4 && kept.len() <= 40 && numbered.len() * 10 >= kept.len() * 6;
            if let Some(own) = self.places.get_mut(&s) {
                // drawn in the dashboard: its spots without a number take the platform's within 12 m, where they stay
                if bus_station {
                    let (named, lone, undrawn) = number_spots(own, &numbered);
                    station_notes.push(format!("{}: {named} spots numbered from OpenStreetMap; spots with no platform there: {lone}; platforms not drawn: {undrawn}",
                                               self.names[s]));
                }
                continue;
            }
            if bus_station {
                // "osm-station": shown and wired like an admin's places; road_side doesn't guess a side for them
                self.places.insert(s, json!(numbered.iter().map(|p| json!({"lat": p.0, "lon": p.1, "label": "", "platform": p.3, "lines": [], "directions": [], "source": "osm-station"})).collect::<Vec<_>>()));
                station_notes.push(format!("{}: {} platforms from OpenStreetMap, not wired yet", self.names[s], numbered.len()));
                continue;
            }
            if kept.len() > 4 || self.central.contains(&s) {
                continue;
            }
            self.places.insert(s, json!(kept.iter().map(|p| json!({"lat": p.0, "lon": p.1, "label": "", "platform": p.3, "lines": [], "directions": [], "source": "osm"})).collect::<Vec<_>>()));
            added += 1;
        }
        if !self.osm_noted {
            station_notes.sort();
            for n in &station_notes {
                self.note(n);
            }
        }
        if !self.osm_noted {
            self.osm_noted = true;
            self.note(&format!("OpenStreetMap: {} bus stop posts, on {added} stations", self.osm_posts.len()));
        }
    }

    fn footpaths(&mut self) {
        let mut grid: IndexMap<(i64, i64), Vec<usize>> = IndexMap::new();
        for s in 0..self.names.len() {
            if let Some((lat, lon)) = self.point(s) {
                grid.entry(((lat * 200.0).trunc() as i64, (lon * 130.0).trunc() as i64)).or_default().push(s);
            }
        }
        self.foot = vec![Vec::new(); self.names.len()];
        for (&(gy, gx), members) in &grid {
            let near: Vec<usize> = [-1, 0, 1].iter().flat_map(|dy| [-1, 0, 1].iter().map(move |dx| (gy + dy, gx + dx))).flat_map(|c| grid.get(&c).into_iter().flatten().copied()).collect();
            for &s in members {
                let (a, b) = self.point(s).unwrap();
                for &t in &near {
                    if t != s {
                        let (c, d) = self.point(t).unwrap();
                        let m = meters(a, b, c, d);
                        if m <= WALK_M {
                            self.foot[s].push((t as u32, (m / WALK_SPEED).trunc() as i64 + 60));
                        }
                    }
                }
            }
        }
    }

    /// Trips one bus runs one after another: GTFS blocks and the links admins set (timetable.link).
    pub fn link(&mut self) {
        let mut groups: IndexMap<&Key, Vec<usize>> = IndexMap::new();
        for (key, block) in &self.feed_blocks {
            if let Some(&t) = self.trip_index.get(key) {
                groups.entry(block).or_default().push(t);
            }
        }
        let mut blocks: Vec<Vec<usize>> = groups.into_values().filter(|g| g.len() > 1).collect();
        self.block_of = blocks.iter().enumerate().flat_map(|(i, g)| g.iter().map(move |&t| (t, i))).collect();
        self.manual.clear();
        if !self.edits.links.is_empty() {
            let mut ends: HashMap<(String, String, i64), Vec<usize>> = HashMap::new();
            let mut starts: HashMap<(String, String, i64), Vec<usize>> = HashMap::new();
            for (t, trip) in self.trips.iter().enumerate() {
                ends.entry((line_key(&trip.line), self.station_ids[trip.st[trip.st.len() - 1]].clone(), trip.arr[trip.arr.len() - 1])).or_default().push(t);
                starts.entry((line_key(&trip.line), self.station_ids[trip.st[0]].clone(), trip.dep[0])).or_default().push(t);
            }
            let text = |v: Option<&Value>| v.filter(|v| truthy(Some(v))).map(py_str).unwrap_or_default();
            for x in &self.edits.links {
                let num = |k: &str| x.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().filter(|f| f.fract() == 0.0).map(|f| f as i64))).unwrap_or(i64::MIN);
                let a = ends.get(&(line_key(&text(x.get("fromLine"))), text(x.get("fromStop")), num("arrival"))).cloned().unwrap_or_default();
                let b = starts.get(&(line_key(&text(x.get("toLine"))), text(x.get("toStop")), num("departure"))).cloned().unwrap_or_default();
                if !a.is_empty() && !b.is_empty() {
                    blocks.push(a.iter().chain(&b).copied().collect());
                }
                self.manual.insert(py_str(x.get("id").unwrap_or(&Value::Null)), (a, b));
            }
        }
        self.blocks = blocks;
    }

    /// Each station's words for search (timetable.search_words).
    fn search_words(&self, groups: &[BTreeSet<&'static str>]) -> Vec<Vec<String>> {
        let cell = |lat: f64, lon: f64| ((lat * 60.0).trunc() as i64, (lon * 40.0).trunc() as i64);
        let mut towns: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
        for s in 0..self.names.len() {
            if let (true, Some((a, b))) = (self.names[s].contains(','), self.point(s)) {
                towns.entry(cell(a, b)).or_default().push(s);
            }
        }
        let mut words = self.words.clone();
        for s in 0..self.names.len() {
            let Some((a, b)) = self.point(s).filter(|_| !self.names[s].contains(',')) else { continue };
            let (y, x) = cell(a, b);
            let mut best: Option<(f64, usize)> = None;
            for dy in [-1, 0, 1] {
                for dx in [-1, 0, 1] {
                    for &o in towns.get(&(y + dy, x + dx)).into_iter().flatten() {
                        let (c, d) = self.point(o).unwrap();
                        let cand = (meters(a, b, c, d), o);
                        if best.is_none_or(|b| cand.partial_cmp(&b) == Some(std::cmp::Ordering::Less)) {
                            best = Some(cand);
                        }
                    }
                }
            }
            if let Some((d, o)) = best {
                if d <= 1500.0 {
                    let town = fold(self.names[o].split(',').next().unwrap());
                    if words[s].iter().take(town.len()).cloned().collect::<Vec<_>>() != town {
                        let mut w = town;
                        w.extend(words[s].clone());
                        words[s] = w;
                    }
                }
            }
        }
        for s in 0..words.len() {
            if groups[s].len() == 1 && groups[s].contains("rail") {
                words[s].push("vlak".into());
            }
        }
        words
    }

    /// Towns with more than one station and their main stations (timetable.towns).
    fn towns(&self, groups: &[BTreeSet<&'static str>]) -> Vec<(String, String, Vec<u32>)> {
        let mut members: IndexMap<String, (String, Vec<usize>)> = IndexMap::new();
        for (s, name) in self.names.iter().enumerate() {
            if name.contains(',') && !self.deleted.contains(&s) && !groups[s].is_empty() {
                let town = strip(name.split(',').next().unwrap()).to_string();
                let entry = members.entry(town_key(&town)).or_insert_with(|| (town.clone(), Vec::new()));
                if town.chars().count() > entry.0.chars().count() {
                    entry.0 = town;
                }
                entry.1.push(s);
            }
        }
        let main = |stations: &[usize], group: &str, preferred: &[&[&str]]| -> Option<usize> {
            let mut best: Option<((bool, i64), usize)> = None;
            for &s in stations.iter().filter(|&&s| groups[s].contains(group)) {
                let head: Vec<String> = fold(self.names[s].split_once(',').unwrap().1).into_iter().take(2).collect();
                let k = (preferred.iter().any(|p| p.len() == head.len() && p.iter().zip(&head).all(|(a, b)| a == b)), self.weight[s]);
                if best.is_none_or(|b| k > b.0) {
                    best = Some((k, s));
                }
            }
            best.map(|b| b.1)
        };
        let mut out = Vec::new();
        for (key, (town, stations)) in members {
            if stations.len() < 2 {
                continue;
            }
            let bus = main(&stations, "bus", &[&["as"], &["aut", "st"], &["autobusova", "stanica"]]);
            let rail = main(&stations, "rail", &[&["hlavna", "stanica"], &["osobna", "stanica"], &["zeleznicna", "stanica"]]);
            let mut picked: Vec<u32> = [bus, rail].into_iter().flatten().map(|s| s as u32).collect();
            if picked.is_empty() {
                let mut best = stations[0];
                for &s in &stations {
                    if self.weight[s] > self.weight[best] {
                        best = s;
                    }
                }
                picked.push(best as u32);
            }
            out.push((key, town, picked));
        }
        out
    }

    /// The snapshot Python's timetable.snapshot() writes, with the railway traces and the extras (fares, zones).
    /// The road traces: the database's, then the railway's under them.
    pub fn trace_segments(&self, rail_traces: &HashMap<String, Value>) -> HashMap<String, Value> {
        let mut segments = HashMap::new();
        for key in self.edits.segments.keys().chain(rail_traces.keys()) {
            let points = self.edits.segments.get(key).or_else(|| rail_traces.get(key));
            if let Some(p) = points.filter(|p| truthy(Some(p))) {
                segments.insert(key.clone(), p.clone());
            }
        }
        segments
    }

    pub fn snapshot(&self, generation: i64, rail_traces: &HashMap<String, Value>, fares: Value, fare_zones: Value) -> Snapshot {
        let groups = self.station_groups();
        let mut service_index: HashMap<&Key, i64> = HashMap::new();
        let mut services = Vec::new();
        for (key, days) in &self.services {
            service_index.insert(key, services.len() as i64);
            services.push(days.iter().copied().collect::<Vec<i64>>());
        }
        let trips = self.trips.iter().map(|t| Trip(t.feed.clone(), t.id.clone(), t.line.clone(), t.headsign.clone(), t.operator.clone(), t.mode.clone(),
                                                   *service_index.get(&t.service).unwrap_or(&-1), t.st.iter().map(|&s| s as u32).collect(), t.arr.clone(), t.dep.clone(), t.plat.clone())).collect();
        let segments = self.trace_segments(rail_traces);
        let u = |v: &[usize]| v.iter().map(|&s| s as u32).collect::<Vec<u32>>();
        let mut deleted: Vec<u32> = self.deleted.iter().map(|&s| s as u32).collect();
        deleted.sort();
        let mut central: Vec<u32> = self.central.iter().map(|&s| s as u32).collect();
        central.sort();
        Snapshot {
            version: 1, built: self.built, generation, first_day: self.first_day.format("%Y-%m-%d").to_string(),
            station_ids: self.station_ids.clone(), names: self.names.clone(), lat: self.lat.clone(), lon: self.lon.clone(), weight: self.weight.clone(),
            words: self.search_words(&groups), groups: groups.iter().map(|g| g.iter().map(|x| x.to_string()).collect()).collect(), deleted,
            towns: self.towns(&groups), trips, services, blocks: self.blocks.iter().map(|b| u(b)).collect(),
            places: self.places.iter().map(|(s, v)| (s.to_string(), v.as_array().cloned().unwrap_or_default())).collect(),
            zones: self.zones.iter().map(|(s, v)| (s.to_string(), v.clone())).collect(), central,
            children: self.children.iter().map(|(s, v)| (s.to_string(), v.iter().map(|(c, i)| (*c as u32, i.clone())).collect())).collect(),
            parent_of: self.parent_of.iter().map(|(s, (p, i))| (s.to_string(), (*p as u32, i.clone()))).collect(),
            segments,
            city: self.city.iter().map(|(i, c)| (i.to_string(), (c.line_id.as_i64().unwrap_or(0), c.route.clone(), c.trip.as_i64().unwrap_or(0), py_str(&c.line), c.pids.clone()))).collect(),
            city_platforms: self.city_platforms.iter().map(|(k, v)| (k.clone(), v.as_array().cloned().unwrap_or_default())).collect(),
            foot: self.foot.clone(), fares, fare_zones,
        }
    }
}

/// What the map editor reads besides the timetable (timetable.Timetable's own fields and edits).
#[derive(Default)]
pub struct MapInfo {
    pub orig_names: HashMap<u32, String>,
    pub moved: HashSet<String>,
    pub ways: IndexMap<String, Map<String, Value>>,
    pub routes: HashSet<String>,
    /// the railway's traces (the database's and the checkpoints are in model::Traces: swapped without a rebuild)
    pub rail: HashSet<String>,
    /// each trip's way (route_key): None for riders' submitted trips
    pub route_keys: Vec<Option<String>>,
    /// trips as the timetable has them (line, headsign, operator), where the editor changed them
    pub own: HashMap<u32, (String, String, String)>,
    /// the service index of hidden and emptied trips (NEVER), -1 when none
    pub never: i64,
    pub block_of: HashMap<u32, usize>,
    pub links: Vec<Map<String, Value>>,
    pub manual: IndexMap<String, (Vec<u32>, Vec<u32>)>,
    pub built: f64,
}

impl Build {
    pub fn map_info(&self, rail: &HashMap<String, Value>) -> MapInfo {
        let route_keys = (0..self.trips.len()).map(|i| {
            let trip = &self.trips[i];
            if trip.feed == "extra" {
                return None;
            }
            if let Some(c) = self.city.get(&i) {
                return Some(format!("{}-{}", py_str(&c.line_id), py_str(&c.route)));
            }
            Some(self.way_key(self.own_of(i)))
        }).collect();
        let own = self.base_trips.keys().chain(self.uncut.keys()).map(|&i| {
            let o = self.own_of(i);
            (i as u32, (o.line.clone(), o.headsign.clone(), o.operator.clone()))
        }).collect();
        MapInfo {
            orig_names: self.orig_names.iter().map(|(s, n)| (*s as u32, n.clone())).collect(),
            moved: self.edits.stops.keys().cloned().collect(),
            ways: self.edits.ways.clone(),
            routes: self.edits.routes.keys().cloned().collect(),
            rail: rail.keys().cloned().collect(),
            route_keys,
            own,
            never: self.services.get_index_of(&never()).map_or(-1, |i| i as i64),
            block_of: self.block_of.iter().map(|(t, b)| (*t as u32, *b)).collect(),
            links: self.edits.links.clone(),
            manual: self.manual.iter().map(|(k, (a, b))| (k.clone(), (a.iter().map(|&x| x as u32).collect(), b.iter().map(|&x| x as u32).collect()))).collect(),
            built: self.built,
        }
    }

    /// The trip as the timetable has it, before the editor's stops, names and hiding (own_trip).
    pub fn own_of(&self, i: usize) -> &BTrip {
        self.base_trips.get(&i).or_else(|| self.uncut.get(&i).map(|u| &u.0)).unwrap_or(&self.trips[i])
    }

    /// The map's edits read again from the database (hub.load_map_edits).
    /// These segments' traces and checkpoints read again from the database, in its order (rowid).
    pub fn reload_traces(&mut self, conn: &Connection, keys: &[String]) -> Result<(), String> {
        let json_of = |v: &Value| serde_json::from_str::<Value>(v.as_str().unwrap_or("null")).unwrap_or(Value::Null);
        for (table, into) in [("map_segments", &mut self.edits.segments), ("map_vias", &mut self.edits.vias)] {
            for key in keys {
                let row = crate::admin::rows(conn, &format!("SELECT points FROM {table} WHERE segment=?1"), &[key as &dyn rusqlite::ToSql])?;
                match row.first() {
                    Some(r) => { into.insert(key.clone(), json_of(&r["points"])); }
                    None => { into.shift_remove(key); }
                }
            }
        }
        Ok(())
    }

    pub fn reload_edits(&mut self, conn: &Connection) -> Result<(), String> {
        self.edits = Edits::load(conn)?;
        Ok(())
    }

    pub fn set_position(&mut self, s: usize, lat: Option<f64>, lon: Option<f64>) {
        self.lat[s] = lat;
        self.lon[s] = lon;
    }
}

pub fn trip_group(t: &BTrip) -> &'static str {
    if t.mode == "rail" {
        "rail"
    } else if crate::model::CITY_FEEDS.contains(&t.feed.as_str()) || t.mode == "tram" || t.mode == "trolleybus" {
        "city"
    } else {
        "bus"
    }
}

// ---- railway traces (timetable.rail_shapes, build_rail_traces)

pub fn rail_shapes(path: &std::path::Path) -> Result<HashMap<String, Vec<(f64, f64)>>, String> {
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let mut shape_of: IndexMap<String, String> = IndexMap::new();
    let trips = read_table(&mut zip, "trips.txt")?.ok_or("trips.txt")?;
    for r in &trips.rows {
        if let Some(sid) = trips.get(r, "shape_id").filter(|s| !s.is_empty()) {
            shape_of.entry(strip(trips.get(r, "trip_short_name").unwrap_or("")).to_string()).or_insert_with(|| sid.to_string());
        }
    }
    let mut points: HashMap<String, Vec<(i64, f64, f64)>> = HashMap::new();
    let shapes = read_table(&mut zip, "shapes.txt")?.ok_or("shapes.txt")?;
    for r in &shapes.rows {
        let seq: i64 = strip(shapes.req(r, "shape_pt_sequence")?).parse().map_err(|_| "shape_pt_sequence")?;
        points.entry(shapes.req(r, "shape_id")?.to_string()).or_default().push((seq, py_float(shapes.req(r, "shape_pt_lat")?)?, py_float(shapes.req(r, "shape_pt_lon")?)?));
    }
    let shapes: HashMap<String, Vec<(f64, f64)>> = points.into_iter().map(|(k, mut p)| {
        p.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        (k, p.into_iter().map(|x| (x.1, x.2)).collect())
    }).collect();
    Ok(shape_of.into_iter().filter_map(|(train, sid)| shapes.get(&sid).map(|s| (train, s.clone()))).collect())
}

pub fn build_rail_traces(b: &Build, shapes: &HashMap<String, Vec<(f64, f64)>>) -> HashMap<String, Value> {
    let mut traces: HashMap<String, Value> = HashMap::new();
    for trip in &b.trips {
        if !RAIL_FEEDS.contains(&trip.feed.as_str()) {
            continue;
        }
        let keys: Vec<String> = trip.st.windows(2).map(|w| format!("{}>{}", b.station_ids[w[0]], b.station_ids[w[1]])).collect();
        let Some(shape) = shapes.get(&trip.line).filter(|s| !s.is_empty()) else { continue };
        if keys.iter().all(|k| traces.contains_key(k)) {
            continue;
        }
        let scale = shape[0].0.to_radians().cos();
        let (mut at, mut prev): (usize, Option<usize>) = (0, None);
        for (k, &s) in trip.st.iter().enumerate() {
            let Some((la, lo)) = b.point(s) else {
                prev = None;
                continue;
            };
            let (mut best, mut place) = (f64::INFINITY, None);
            for (i, p) in shape.iter().enumerate().skip(at) {
                let d = (p.0 - la).powi(2) + ((p.1 - lo) * scale).powi(2);
                if d < best {
                    best = d;
                    place = Some(i);
                }
            }
            let Some(w) = place.filter(|_| best.sqrt() * 111_000.0 <= 400.0) else {
                prev = None;
                continue;
            };
            if let Some(p) = prev {
                if w > p && !traces.contains_key(&keys[k - 1]) {
                    traces.insert(keys[k - 1].clone(), json!(shape[p..=w].iter().map(|q| [q.0, q.1]).collect::<Vec<_>>()));
                }
            }
            prev = Some(w);
            at = w;
        }
    }
    traces
}

// ---- the whole load (timetable.load): feeds, city days, DPMBB, edits, railway traces

/// An OpenStreetMap bus stop post: (lat, lon, name, platform number).
pub type Post = (f64, f64, String, String);

/// osm-posts.json: [[lat, lon, name, ref], ...]; none when missing or unreadable.
fn load_posts(path: &std::path::Path) -> Vec<Post> {
    let Ok(text) = std::fs::read_to_string(path) else { return Vec::new() };
    let Ok(Value::Array(rows)) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    rows.iter().filter_map(|r| Some((r[0].as_f64()?, r[1].as_f64()?, r[2].as_str().unwrap_or("").to_string(), r[3].as_str().unwrap_or("").to_string()))).collect()
}

/// A post's name and a station's name say the same stop: every word of the station's own part (after the town) starts a
/// word of the post's name or the other way round ("Nám.SNP" and "Námestie SNP"; "AS" and "Autobusová stanica").
/// 2.14.1: a bus station's spots drawn in the dashboard without a number take the number of the OpenStreetMap platform
/// within 12 m (nearest pairs first, each number once; spots keep their own position). Returns (numbered now, spots with
/// no platform near, platforms with no spot near).
pub fn number_spots(places: &mut Value, posts: &[&Post]) -> (usize, usize, usize) {
    let Some(spots) = places.as_array_mut() else { return (0, 0, 0) };
    let at = |p: &Value| Some((p.get("lat")?.as_f64()?, p.get("lon")?.as_f64()?));
    let has = |p: &Value| p.get("platform").and_then(Value::as_str).is_some_and(|x| !x.trim().is_empty());
    let mut used: HashSet<String> = spots.iter().filter(|p| has(p)).filter_map(|p| p["platform"].as_str().map(|x| x.trim().to_string())).collect();
    let mut pairs: Vec<(f64, usize, usize)> = Vec::new();
    for (i, spot) in spots.iter().enumerate() {
        let Some((la, lo)) = at(spot).filter(|_| !has(spot)) else { continue };
        for (j, post) in posts.iter().enumerate() {
            let d = meters(la, lo, post.0, post.1);
            if d <= 12.0 {
                pairs.push((d, i, j));
            }
        }
    }
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut done, mut taken): (HashSet<usize>, HashSet<usize>) = (HashSet::new(), HashSet::new());
    for (_, i, j) in pairs {
        if done.contains(&i) || taken.contains(&j) || used.contains(&posts[j].3) {
            continue;
        }
        spots[i]["platform"] = json!(posts[j].3);
        spots[i]["platformFrom"] = json!("osm");
        used.insert(posts[j].3.clone());
        done.insert(i);
        taken.insert(j);
    }
    let lone = spots.iter().filter(|p| !has(p)).count();
    let undrawn = posts.iter().filter(|p| !spots.iter().any(|s| at(s).is_some_and(|(la, lo)| meters(la, lo, p.0, p.1) <= 12.0))).count();
    (done.len(), lone, undrawn)
}

pub fn same_stop(post: &str, station: &str) -> bool {
    let own = station.split_once(',').map_or(station, |(_, rest)| rest);
    let (a, b) = (fold(own), fold(post));
    if a.is_empty() {
        return fold(station).iter().all(|w| b.contains(w));
    }
    let initials: String = b.iter().filter_map(|w| w.chars().next()).collect();
    a.iter().all(|w| b.iter().any(|x| x.starts_with(w.as_str()) || w.starts_with(x.as_str())) || initials.contains(w.as_str()))
}

pub fn gtfs_dir() -> std::path::PathBuf {
    std::env::var("HUB_GTFS_DIR").map(Into::into).unwrap_or_else(|_| std::path::Path::new(&crate::community::db_path()).with_file_name("gtfs"))
}

pub fn feed_list(conn: &Connection) -> Vec<String> {
    crate::admin_views::full_setting(conn, "gtfs_feeds").split(',').map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect()
}

/// The fare table (hub.fare_table: the saved one, or the price lists) and IDS BBSK's zones (hub.fare_zones).
pub fn fare_extras(conn: &Connection) -> (Value, Value) {
    let saved = crate::admin_views::full_setting(conn, "fares");
    let fares = crate::admin_writes::fares_load(&saved);
    let home = std::env::var("HUB_HOME").unwrap_or_else(|_| "/opt/emhub".into());
    let read = |name: &str| std::fs::read_to_string(format!("{home}/{name}")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).unwrap_or(Value::Null);
    let mut zones = read("ids_bbsk_zones.json");
    if let Value::Object(m) = &mut zones {
        m.insert("official".into(), read("ids_bbsk_stops.json"));
    }
    (fares, zones)
}

pub struct Loaded {
    pub build: Build,
    pub rail_traces: HashMap<String, Value>,
}

/// Reads everything and builds (timetable.load), at `today`.
pub fn load(conn: &Connection, today: NaiveDate) -> Result<Loaded, String> {
    let folder = gtfs_dir();
    let feeds: Vec<(String, std::path::PathBuf)> = feed_list(conn).into_iter().map(|f| { let p = folder.join(format!("{f}.zip")); (f, p) }).filter(|(_, p)| p.exists()).collect();
    let mut days: Vec<std::path::PathBuf> = std::fs::read_dir(&folder).map_err(|e| e.to_string())?.filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("sadzv-") && n.ends_with(".json"))).collect();
    days.sort();
    let mut city = Vec::new();
    for p in days {
        match std::fs::read_to_string(&p).map_err(|e| e.to_string()).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string())) {
            Ok(v) => city.push(v),
            Err(e) => eprintln!("[timetable] {}: {e}", p.display()),
        }
    }
    let dpmbb = std::fs::read_to_string(folder.join(format!("{DPMBB_FEED}.json"))).ok().and_then(|t| serde_json::from_str(&t).ok());
    let edits = Edits::load(conn)?;
    let mut build = Build::new(&feeds, today, city, dpmbb, edits);
    let shapes = folder.join(format!("{RAIL_SHAPES}.zip"));
    let mut rail_traces = HashMap::new();
    if feeds.iter().any(|(f, _)| RAIL_FEEDS.contains(&f.as_str())) && shapes.exists() {
        match rail_shapes(&shapes) {
            Ok(s) => rail_traces = build_rail_traces(&build, &s),
            Err(e) => build.note(&format!("railway shapes not read: {e}")),
        }
    }
    Ok(Loaded { build, rail_traces })
}

/// The timetable for the server, built now from the database (HUB_DB) and HUB_GTFS_DIR.
pub fn timetable(generation: i64) -> Result<crate::model::Timetable, String> {
    let conn = crate::admin::open()?;
    let loaded = load(&conn, crate::model::local_date(crate::community::now()))?;
    let (fares, zones) = fare_extras(&conn);
    crate::model::Timetable::from_snapshot(loaded.build.snapshot(generation, &loaded.rail_traces, fares, zones))
}

/// emhub build <out.json>: builds from HUB_TEST_DB / HUB_DB and HUB_GTFS_DIR and writes the snapshot (for comparing).
pub fn command(out: &str) -> Result<(), String> {
    let started = std::time::Instant::now();
    let conn = crate::admin::open()?;
    let today = crate::model::local_date(crate::community::now());
    let loaded = load(&conn, today)?;
    let (fares, zones) = fare_extras(&conn);
    let snap = loaded.build.snapshot(0, &loaded.rail_traces, fares, zones);
    eprintln!("[timetable] built {} trips, {} stations in {:.1} s", snap.trips.len(), snap.names.len(), started.elapsed().as_secs_f64());
    let file = std::fs::File::create(out).map_err(|e| e.to_string())?;
    serde_json::to_writer(std::io::BufWriter::new(file), &snap).map_err(|e| e.to_string())
}

#[cfg(test)]
mod osm_tests {
    use super::same_stop;

    #[test]
    fn a_post_matches_its_stop_by_name() {
        assert!(same_stop("Zvolen, Námestie SNP", "Zvolen, Nám.SNP"));
        assert!(same_stop("Námestie SNP", "Zvolen, Nám.SNP"));
        assert!(same_stop("Autobusová stanica", "Zvolen, AS"));
        assert!(same_stop("Zlatý Potok, konečná", "Zvolen, Zlatý Potok konečná"));
        assert!(!same_stop("Poľana", "Zvolen, Nám.SNP"));
        assert!(!same_stop("Štefánikova", "Zvolen, ul.Kozáčeka Centrum"));
    }

    #[test]
    fn spots_take_the_nearest_platform_number_once() {
        let posts: Vec<super::Post> = vec![(48.0, 19.0, "AS".into(), "1".into()), (48.0001, 19.0, "AS".into(), "2".into()), (48.01, 19.0, "AS".into(), "3".into())];
        let refs: Vec<&super::Post> = posts.iter().collect();
        let mut places = serde_json::json!([{"lat": 48.00002, "lon": 19.0}, {"lat": 48.00009, "lon": 19.0}, {"lat": 48.00003, "lon": 19.0, "platform": "2"}, {"lat": 47.0, "lon": 19.0}]);
        assert_eq!(super::number_spots(&mut places, &refs), (1, 2, 1));
        assert_eq!(places[0]["platform"], "1");
        assert!(places[1].get("platform").is_none()); // 2 is the admin's already
    }
}
