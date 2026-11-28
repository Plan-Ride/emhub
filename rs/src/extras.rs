//! The rest of the apps' timetable calls (hub.py: weather_at, drive_seconds, the offline packs offline_region):
//! weather from Open-Meteo, driving times from OSRM (both cached as Python caches them), and each region's timetable
//! for phones to keep, from the snapshot.

use crate::model::Timetable;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const REGIONS: [(&str, &str, [f64; 4]); 8] = [
    ("ba", "Bratislavský kraj", [47.95, 16.83, 48.40, 17.40]),
    ("tt", "Trnavský kraj", [47.75, 17.10, 48.80, 17.95]),
    ("tn", "Trenčiansky kraj", [48.45, 17.55, 49.30, 18.75]),
    ("nr", "Nitriansky kraj", [47.73, 17.75, 48.60, 18.95]),
    ("za", "Žilinský kraj", [48.85, 18.25, 49.62, 19.95]),
    ("bb", "Banskobystrický kraj", [47.95, 18.70, 49.00, 20.35]),
    ("po", "Prešovský kraj", [48.75, 20.15, 49.62, 22.57]),
    ("ke", "Košický kraj", [48.35, 20.10, 49.05, 22.25]),
];
const OFFLINE_DAYS: i64 = 21;

type Cache<K> = Mutex<HashMap<K, (Instant, Option<Value>)>>;

fn weather_cache() -> &'static Cache<String> {
    static C: OnceLock<Cache<String>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn drive_cache() -> &'static Cache<String> {
    static C: OnceLock<Cache<String>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn round_to(x: f64, n: usize) -> f64 {
    crate::live::round_to(x, n)
}

/// Rain in the next 3 hours around a place (hub.weather_at), cached 30 min per ~10 km; None: no answer.
pub async fn weather(lat: f64, lon: f64) -> Option<Value> {
    let (la, lo) = (round_to(lat, 1), round_to(lon, 1));
    let key = format!("{la}|{lo}");
    if let Some((until, v)) = weather_cache().lock().unwrap().get(&key) {
        if *until > Instant::now() && v.is_some() {
            return v.clone();
        }
    }
    let url = format!("https://api.open-meteo.com/v1/forecast?latitude={la}&longitude={lo}&hourly=precipitation,precipitation_probability&forecast_hours=3&timezone=Europe%2FBratislava");
    let data: Value = crate::live::client().get(url).header("Accept", "application/json").timeout(Duration::from_secs(10)).send().await.ok()?.error_for_status().ok()?.json().await.ok()?;
    let hourly = data.get("hourly").cloned().unwrap_or(json!({}));
    let num = |x: &Value| x.as_f64().unwrap_or(0.0);
    let rain = round_to(hourly.get("precipitation").and_then(Value::as_array).map_or(0.0, |a| a.iter().map(num).sum()), 1);
    let chances: Vec<&Value> = hourly.get("precipitation_probability").and_then(Value::as_array).map(|a| a.iter().collect()).unwrap_or_default();
    // max([x or 0 ...] or [0]): ints stay ints
    let chance = chances.iter().map(|x| if x.is_null() { json!(0) } else { (*x).clone() }).max_by(|a, b| num(a).partial_cmp(&num(b)).unwrap()).unwrap_or(json!(0));
    let result = json!({"rainMm": rain, "chance": chance, "rainy": rain >= 0.5 || num(&chance) >= 70.0});
    let mut c = weather_cache().lock().unwrap();
    if c.len() > 2000 {
        c.clear();
    }
    c.insert(key, (Instant::now() + Duration::from_secs(1800), Some(result.clone())));
    Some(result)
}

/// Seconds by car along the roads (hub.drive_seconds, OSRM), cached 10 min; Ok(None): no route; Err: no answer.
pub async fn drive(a: (f64, f64), b: (f64, f64)) -> Result<Option<i64>, ()> {
    let key = format!("{}|{}|{}|{}", a.0, a.1, b.0, b.1);
    if let Some((until, v)) = drive_cache().lock().unwrap().get(&key) {
        if *until > Instant::now() {
            return Ok(v.as_ref().and_then(Value::as_i64));
        }
    }
    let base = std::env::var("HUB_OSRM_URL").unwrap_or_else(|_| "https://router.project-osrm.org".into());
    let url = format!("{base}/route/v1/driving/{},{};{},{}?overview=false", a.1, a.0, b.1, b.0);
    let data: Value = async { crate::live::client().get(url).header("Accept", "application/json").timeout(Duration::from_secs(10)).send().await.ok()?.error_for_status().ok()?.json().await.ok() }
        .await
        .ok_or(())?;
    let seconds = data.get("routes").and_then(Value::as_array).and_then(|r| r.first()).and_then(|r| r["duration"].as_f64()).map(|d| d.round_ties_even() as i64);
    let mut c = drive_cache().lock().unwrap();
    if c.len() > 5000 {
        c.clear();
    }
    c.insert(key, (Instant::now() + Duration::from_secs(600), seconds.map(|s| json!(s))));
    Ok(seconds)
}

fn offline_cache() -> &'static Mutex<HashMap<(String, i64, bool), Arc<Value>>> {
    static C: OnceLock<Mutex<HashMap<(String, i64, bool), Arc<Value>>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// A region's timetable for phones to keep, the next 21 days (hub.offline_region), cached per build.
pub fn offline_region(t: &Timetable, rid: &str, rail: bool) -> Option<Arc<Value>> {
    let (_, _, [south, west, north, east]) = REGIONS.iter().find(|r| r.0 == rid)?;
    let key = (rid.to_string(), t.built as i64, rail);
    if let Some(v) = offline_cache().lock().unwrap().get(&key) {
        return Some(v.clone());
    }
    let inside: Vec<u32> = (0..t.names.len() as u32).filter(|&s| t.point(s).is_some_and(|(la, lo)| *south <= la && la <= *north && *west <= lo && lo <= *east)).collect();
    let index: HashMap<u32, usize> = inside.iter().enumerate().map(|(i, &s)| (s, i)).collect();
    let today_date = crate::model::local_date(crate::community::now());
    let today = t.day_number(today_date);
    let (mut trips, mut modes) = (Vec::new(), Vec::new());
    let mut packed: HashMap<u32, usize> = HashMap::new();
    let mut whole: std::collections::HashSet<u32> = Default::default();
    for (i, trip) in t.trips.iter().enumerate() {
        if !rail && trip.group() == "rail" {
            continue;
        }
        let kept: Vec<usize> = (0..trip.7.len()).filter(|&k| index.contains_key(&trip.7[k])).collect();
        if kept.len() < 2 {
            continue;
        }
        let days: Vec<i64> = (0..OFFLINE_DAYS).filter(|d| t.runs(trip, today + d)).collect();
        if days.is_empty() {
            continue;
        }
        packed.insert(i as u32, trips.len());
        if kept[0] == 0 && kept[kept.len() - 1] == trip.7.len() - 1 {
            whole.insert(i as u32);
        }
        let headsign = if trip.3.is_empty() { t.names[*trip.7.last().unwrap() as usize].clone() } else { trip.3.clone() };
        trips.push(json!([trip.2, headsign, trip.4, kept.iter().map(|&k| index[&trip.7[k]]).collect::<Vec<_>>(), kept.iter().map(|&k| trip.9[k]).collect::<Vec<_>>(), days]));
        modes.push(trip.group());
    }
    let mut order: Vec<(usize, usize)> = Vec::new();
    let mut continues: HashMap<(usize, usize), Vec<i64>> = HashMap::new();
    for d in 0..OFFLINE_DAYS {
        for &(a, b) in &t.continuations(today + d).pairs {
            if whole.contains(&a) && whole.contains(&b) {
                let k = (packed[&a], packed[&b]);
                if !continues.contains_key(&k) {
                    order.push(k);
                }
                continues.entry(k).or_default().push(d);
            }
        }
    }
    let stations: Vec<Value> = inside.iter().map(|&s| {
        let (la, lo) = t.point(s).unwrap();
        json!([t.station_ids[s as usize], t.names[s as usize], round_to(la, 5), round_to(lo, 5)])
    }).collect();
    let mut out = json!({"region": rid, "version": t.built as i64, "from": today_date.format("%Y-%m-%d").to_string(), "stations": stations, "trips": trips,
                         "continues": order.iter().map(|k| json!([k.0, k.1, continues[k]])).collect::<Vec<_>>()});
    if rail {
        out["modes"] = json!(modes);
    }
    let out = Arc::new(out);
    let mut c = offline_cache().lock().unwrap();
    if c.len() > 20 {
        c.clear();
    }
    c.insert(key, out.clone());
    Some(out)
}
