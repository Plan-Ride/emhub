//! Feeds downloaded, sadzv's city day read, the nightly refresh and the Timetable page (timetable.fetch, download,
//! update, refresher, status, log; sadzv.collect with bridge, bridge_back, extend, fill_stops; hub.record_build).

use chrono::Timelike;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const CITY_FEED: &str = "sad-zvolen-as-city";
const RAIL_SHAPES_URL: &str = "https://github.gtfs.sk/modified-zsr-feed/gtfs.zip";
const FEED_SOURCES: [(&str, &str); 5] = [
    ("zsr", "nkod:ebeeedf1-aca2-451a-bdc0-35d536714888"),
    ("dpb", "https://www.arcgis.com/sharing/rest/content/items/aba12fd2cbac4843bc7406151bc66106/data"),
    ("mhd-pezinok", "https://github.gtfs.sk/azlines/pezinok.zip"),
    ("mhd-malacky", "https://github.gtfs.sk/azlines/malacky.zip"),
    ("mhd-topolcany", "https://github.gtfs.sk/azlines/topolcany.zip"),
];
const SADZV: &str = "https://sadzv.qrbus.me/index/";
const KEEP_DAYS: usize = 21;

fn feed_url() -> String {
    std::env::var("HUB_GTFS_URL").unwrap_or_else(|_| "https://transiq.xhyrom.dev/gtfs/sk/{}.zip".into())
}

/// Our own conversion of the timetables, tried first ("{}": the feed's name); empty: FEED_URL only.
fn cis_url() -> String {
    std::env::var("HUB_CIS_URL").unwrap_or_default()
}

fn now() -> i64 {
    crate::community::now()
}

// ---- the Timetable page's log and the last downloads

#[derive(Default)]
struct State {
    log: VecDeque<(i64, String)>,
    downloads: HashMap<String, (i64, String)>,
    busy: bool,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
}

pub fn log(text: &str) {
    eprintln!("[timetable] {text}");
    let mut s = state().lock().unwrap();
    s.log.push_back((now(), text.to_string()));
    while s.log.len() > 300 {
        s.log.pop_front();
    }
}

fn wake() -> &'static tokio::sync::Notify {
    static N: OnceLock<tokio::sync::Notify> = OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

/// The dashboard's button: download and build now.
pub fn request_update() {
    wake().notify_one();
}

// ---- downloads (timetable.fetch, download, source_url)

enum Fetched {
    Unchanged,
    Updated(usize),
    Http(u16),
}

async fn fetch(url: &str, path: &Path) -> Result<Fetched, String> {
    let source = path.with_extension("src");
    let mut request = crate::live::client().get(url).header("User-Agent", "emhub (Plan&Ride)").timeout(std::time::Duration::from_secs(120));
    if path.exists() && std::fs::read_to_string(&source).ok().as_deref() == Some(url) {
        if let Ok(modified) = std::fs::metadata(path).and_then(|m| m.modified()) {
            request = request.header("If-Modified-Since", httpdate(modified));
        }
    }
    let r = request.send().await.map_err(|e| e.to_string())?;
    if r.status().as_u16() == 304 {
        return Ok(Fetched::Unchanged);
    }
    if !r.status().is_success() {
        return Ok(Fetched::Http(r.status().as_u16()));
    }
    let data = r.bytes().await.map_err(|e| e.to_string())?;
    // the whole zip read once, as testzip does: a broken download never replaces the copy we have
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(&data)).map_err(|e| e.to_string())?;
    for i in 0..zip.len() {
        let mut f = zip.by_index(i).map_err(|e| e.to_string())?;
        std::io::copy(&mut f, &mut std::io::sink()).map_err(|e| format!("Bad CRC-32 for file {}: {e}", f.name()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    std::fs::write(&source, url).map_err(|e| e.to_string())?;
    Ok(Fetched::Updated(data.len()))
}

fn httpdate(t: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(t).format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// Where a published feed comes from now ("nkod:<dataset>": the national catalogue's current file).
async fn source_url(feed: &str) -> Result<String, String> {
    let url = FEED_SOURCES.iter().find(|f| f.0 == feed).map(|f| f.1).unwrap_or("");
    let Some(id) = url.strip_prefix("nkod:") else { return Ok(url.to_string()) };
    let body = json!({"language": "sk", "page": 1, "pageSize": 1, "filters": {"id": [id]}, "requiredFacets": []});
    let r: Value = crate::live::client().post("https://data.slovensko.sk/datasets/search").header("Content-Type", "application/json").header("User-Agent", "emhub")
        .body(body.to_string()).timeout(std::time::Duration::from_secs(60)).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
    r["items"][0]["distributions"].as_array().into_iter().flatten().find_map(|d| d["downloadUrl"].as_str().filter(|u| !u.is_empty()).map(str::to_string))
        .ok_or_else(|| "no download in the catalogue".to_string())
}

async fn download(folder: &Path, feeds: &[String]) -> usize {
    let _ = std::fs::create_dir_all(folder);
    let mut changed = 0;
    if feeds.iter().any(|f| crate::build::RAIL_FEEDS.contains(&f.as_str())) {
        if let Err(e) = fetch(RAIL_SHAPES_URL, &folder.join(format!("{}.zip", crate::build::RAIL_SHAPES))).await {
            log(&format!("railway shapes: {e}"));
        }
    }
    for feed in feeds {
        let path = folder.join(format!("{feed}.zip"));
        let official = FEED_SOURCES.iter().any(|f| f.0 == feed);
        let result: Result<(Fetched, &str), String> = async {
            let (url, origin) = if official {
                (source_url(feed).await?, "official")
            } else if !cis_url().is_empty() {
                (cis_url().replace("{}", feed), "cis")
            } else {
                (feed_url().replace("{}", feed), "transiq")
            };
            let got = fetch(&url, &path).await?;
            if let Fetched::Http(404) = got {
                if !official && origin == "cis" {
                    return Ok((fetch(&feed_url().replace("{}", feed), &path).await?, "transiq"));
                }
            }
            Ok((got, origin))
        }.await;
        let text = match result {
            Ok((Fetched::Unchanged, _)) => "unchanged".to_string(),
            Ok((Fetched::Updated(n), origin)) => {
                changed += 1;
                format!("updated ({} kB, {origin})", n / 1024)
            }
            Ok((Fetched::Http(code), _)) => format!("HTTP {code}"),
            Err(e) => format!("failed: {e}"),
        };
        state().lock().unwrap().downloads.insert(feed.clone(), (now(), text.clone()));
        if text != "unchanged" {
            log(&format!("{feed}: {text}"));
        }
    }
    changed
}

// ---- sadzv's city day (sadzv.collect)

async fn sadzv_call(path: &str, body: Option<Value>) -> Result<Value, String> {
    let c = crate::live::client();
    let r = match body {
        Some(b) => c.post(format!("{SADZV}{path}")).body(b.to_string()),
        None => c.get(format!("{SADZV}{path}")),
    };
    r.header("X-Requested-With", "XMLHttpRequest").header("Content-Type", "application/json; charset=utf-8").header("User-Agent", "emhub (Plan&Ride)")
        .timeout(std::time::Duration::from_secs(20)).send().await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?
        .json().await.map_err(|e| e.to_string())
}

/// (id, name, lat, lon, number, stop id)
type Plat = (i64, String, f64, f64, String, i64);
/// (platform, seconds, stop number)
type Stop3 = (i64, i64, i64);

fn int_of(v: &Value) -> i64 {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).unwrap_or(0)
}

async fn platforms() -> Result<IndexMap<i64, Plat>, String> {
    let root = sadzv_call("getAllPlatforms", None).await?;
    let rows = if root.is_array() { root } else { root["platforms"].clone() };
    let mut out = IndexMap::new();
    for r in rows.as_array().into_iter().flatten().filter_map(Value::as_array) {
        if r.len() < 6 || !crate::model::truthy(r.get(2)) {
            continue;
        }
        let p: Plat = (int_of(&r[0]), crate::build::py_str(&r[1]).trim().to_string(), r[2].as_f64().unwrap_or(0.0) / 1e5, r[3].as_f64().unwrap_or(0.0) / 1e5,
                       if crate::model::truthy(r.get(4)) { crate::build::py_str(&r[4]) } else { String::new() }, if crate::model::truthy(r.get(5)) { int_of(&r[5]) } else { 0 });
        out.insert(p.0, p);
    }
    Ok(out)
}

fn bridge(run: &[Stop3], others: &[&Vec<Stop3>]) -> Vec<Stop3> {
    if run.is_empty() {
        return Vec::new(); // 2026-11-29 03:31: an empty run panicked and stopped the nightly refresh
    }
    let mut out = vec![run[0]];
    for w in run.windows(2) {
        let ((p, tp, op), (q, tq, oq)) = (w[0], w[1]);
        if oq - op > 1 {
            for other in others {
                if other.windows(2).any(|x| x[1].2 - x[0].2 != 1) {
                    continue;
                }
                let ids: Vec<i64> = other.iter().map(|x| x.0).collect();
                let Some(a) = ids.iter().position(|&x| x == p) else { continue };
                let Some(b) = ids.iter().skip(a + 2).position(|&x| x == q).map(|i| i + a + 2) else { continue };
                if (b - a) as i64 == oq - op {
                    let span = { let s = other[b].1 - other[a].1; if s == 0 { 1 } else { s } };
                    for x in &other[a + 1..b] {
                        out.push((x.0, tp + ((x.1 - other[a].1) as f64 * (tq - tp) as f64 / span as f64).round_ties_even() as i64, 0));
                    }
                    break;
                }
            }
        }
        out.push((q, tq, oq));
    }
    out
}

fn bridge_back(run: &[Stop3], others: &[&Vec<Stop3>], stop_of: &HashMap<i64, Plat>) -> Vec<Stop3> {
    let stop = |pid: i64| stop_of.get(&pid).map(|p| p.5);
    let this_side = |pid: i64| -> i64 {
        let Some(here) = stop_of.get(&pid) else { return pid };
        let mut best: Option<(f64, i64)> = None;
        for x in stop_of.values().filter(|x| x.5 == here.5 && x.0 != pid) {
            let d = crate::model::meters(here.2, here.3, x.2, x.3);
            if best.is_none_or(|b| d < b.0) {
                best = Some((d, x.0));
            }
        }
        best.map_or(pid, |b| b.1)
    };
    let consecutive = |r: &[Stop3]| r.windows(2).all(|x| x[1].2 - x[0].2 == 1);
    if run.is_empty() {
        return Vec::new(); // 2026-11-30 03:32: as bridge's, an empty run panicked and stopped the nightly refresh
    }
    let mut out = vec![run[0]];
    for w in run.windows(2) {
        let ((p, tp, op), (q, tq, oq)) = (w[0], w[1]);
        let missing = oq - op - 1;
        if missing > 0 {
            for other in others {
                if other.is_empty() || !consecutive(other) || stop(other[other.len() - 1].0) != stop(run[0].0) {
                    continue;
                }
                let back: Vec<Stop3> = other.iter().rev().copied().collect();
                let stops: Vec<Option<i64>> = back.iter().map(|x| stop(x.0)).collect();
                let Some(i) = stops.iter().position(|s| *s == stop(q)) else { continue };
                let part = if let Some(j) = stops[..i].iter().position(|s| *s == stop(p)) {
                    back[j..=i].to_vec()
                } else if i as i64 >= missing + 1 {
                    back[i - missing as usize - 1..=i].to_vec()
                } else {
                    continue;
                };
                let gaps: Vec<i64> = part.windows(2).map(|x| (x[1].1 - x[0].1).abs()).collect();
                let total = { let s: i64 = gaps.iter().sum(); if s == 0 { 1 } else { s } };
                let mut run_s = 0;
                for (x, g) in part[1..part.len() - 1].iter().zip(&gaps) {
                    run_s += g;
                    out.push((this_side(x.0), tp + (run_s as f64 * (tq - tp) as f64 / total as f64).round_ties_even() as i64, 0));
                }
                break;
            }
        }
        out.push((q, tq, oq));
    }
    out
}

fn reaches(run: &[Stop3], stop_of: &HashMap<i64, Plat>, headsign: &str) -> bool {
    let name = stop_of.get(&run[run.len() - 1].0).map(|p| p.1.as_str()).unwrap_or("");
    !name.is_empty() && crate::text::match_score(&crate::text::fold(name), &crate::text::fold(headsign)).is_some()
}

fn extend(run: &[Stop3], others: &[&Vec<Stop3>], stop_of: &HashMap<i64, Plat>, headsign: &str) -> Vec<Stop3> {
    if reaches(run, stop_of, headsign) {
        return run.to_vec();
    }
    let pids: Vec<i64> = run.iter().map(|x| x.0).collect();
    let last = run[run.len() - 1];
    let mut ranked: Vec<&&Vec<Stop3>> = others.iter().collect();
    ranked.sort_by_key(|o| o.iter().take(run.len()).map(|x| x.0).collect::<Vec<_>>() != pids);
    for other in ranked {
        let ids: Vec<i64> = other.iter().map(|x| x.0).collect();
        if let Some(k) = ids[..ids.len().saturating_sub(1)].iter().position(|&x| x == last.0) {
            if reaches(other, stop_of, headsign) {
                let at = other[k];
                let mut out = run.to_vec();
                out.extend(other[k + 1..].iter().map(|x| (x.0, last.1 + x.1 - at.1, 0)));
                return out;
            }
        }
    }
    run.to_vec()
}

fn fill_stops(stops: &[(i64, i64)], run: Option<&[(i64, i64)]>) -> Vec<(i64, i64)> {
    let Some(run) = run.filter(|r| !r.is_empty()) else { return stops.to_vec() };
    if stops.is_empty() {
        return stops.to_vec();
    }
    let order: Vec<i64> = run.iter().map(|x| x.0).collect();
    let mut at: std::collections::BTreeMap<usize, i64> = Default::default();
    let mut i = 0;
    for &(pid, secs) in stops {
        let Some(k) = order[i..].iter().position(|&x| x == pid) else { return stops.to_vec() };
        i += k;
        at.insert(i, secs);
        i += 1;
    }
    let first = *at.keys().next().unwrap();
    (0..run.len()).map(|k| {
        let r = if at.contains_key(&k) { k } else { at.range(..k).next_back().map(|x| *x.0).unwrap_or(first) };
        (run[k].0, at[&r] + run[k].1 - run[r].1)
    }).collect()
}

/// Each (line id, route)'s longest trip in the newest saved day before `today` (a file name), as a run.
fn earlier_runs(folder: &Path, today: &str) -> HashMap<(String, String), Vec<Stop3>> {
    let mut names: Vec<String> = std::fs::read_dir(folder).into_iter().flatten().filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.starts_with("sadzv-") && n.ends_with(".json") && n.as_str() < today).collect();
    names.sort();
    let Some(data) = names.last().and_then(|n| std::fs::read(folder.join(n)).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return HashMap::new();
    };
    let mut out: HashMap<(String, String), Vec<Stop3>> = HashMap::new();
    for t in data["trips"].as_array().into_iter().flatten() {
        let run: Vec<Stop3> = t["stops"].as_array().into_iter().flatten().enumerate().map(|(i, s)| (int_of(&s[0]), int_of(&s[1]), i as i64 + 1)).collect();
        let key = (crate::build::py_str(&t["lineId"]), crate::build::py_str(&t["route"]));
        if out.get(&key).is_none_or(|r| r.len() < run.len()) {
            out.insert(key, run);
        }
    }
    out
}

/// Today's sadzv timetable as sadzv-YYYYMMDD.json (sadzv.collect): Ok(true) when a new day was saved.
pub async fn collect(folder: &Path) -> Result<bool, String> {
    let day = crate::model::local_date(now());
    let path = folder.join(format!("sadzv-{}.json", day.format("%Y%m%d")));
    if path.exists() {
        return Ok(false);
    }
    let plats = platforms().await?;
    let mut results: Vec<(i64, Option<Vec<Value>>)> = Vec::new();
    // three at a time, as Python's pool did: sadzv refuses some calls when asked too fast
    let ids: Vec<i64> = plats.keys().copied().collect();
    for chunk in ids.chunks(3) {
        let got = futures::future::join_all(chunk.iter().map(|&pid| async move {
            for attempt in 0..3 {
                match sadzv_call("getTripsOnPlatform", Some(json!({"platformIds": [pid], "organizationSystemEntityId": 0}))).await {
                    Ok(v) => return (pid, Some(v["lines"].as_array().cloned().unwrap_or_default())),
                    Err(_) => tokio::time::sleep(std::time::Duration::from_secs(1 + attempt * 2)).await,
                }
            }
            (pid, None)
        })).await;
        results.extend(got);
    }
    let mut trips: IndexMap<String, Map<String, Value>> = IndexMap::new();
    let mut failed = 0;
    for (pid, lines) in results {
        let Some(lines) = lines else { failed += 1; continue };
        for line in lines {
            for route in line["routes"].as_array().into_iter().flatten() {
                for t in route["trips"].as_array().into_iter().flatten() {
                    let wall = chrono::DateTime::from_timestamp(int_of(&t["timeUnix"]), 0).unwrap_or_default().naive_utc();
                    let secs = (wall.date() - day).num_days() * 86400 + (wall.hour() * 3600 + wall.minute() * 60 + wall.second()) as i64;
                    let rn = route.get("routeNumber").cloned().unwrap_or(Value::Null);
                    let key = format!("{}-{}-{}", crate::build::py_str(&line["id"]), crate::build::py_str(&rn), crate::build::py_str(&t["number"]));
                    let text = |v: Option<&Value>| v.filter(|v| crate::model::truthy(Some(v))).map(crate::build::py_str).unwrap_or_default();
                    let trip = trips.entry(key).or_insert_with(|| {
                        let number = text(line.get("numberText")).or_empty(|| text(line.get("number")));
                        json!({"lineId": line["id"], "line": number.trim_end_matches('_'), "route": text(route.get("routeNumber")), "trip": t["number"],
                               "headsign": text(route.get("endName")).trim(), "stops": []}).as_object().unwrap().clone()
                    });
                    trip.get_mut("stops").unwrap().as_array_mut().unwrap().push(json!([pid, secs]));
                }
            }
        }
    }
    if failed > plats.len() / 10 {
        return Err(format!("sadzv: {failed} of {} platforms failed, today's city timetable not saved", plats.len()));
    }
    let count = trips.len();
    if count == 0 {
        return Err("sadzv: no city bus trips on any platform, today's city timetable not saved".into());
    }
    trips.retain(|_, t| t["stops"].as_array().unwrap().iter().map(|s| s[1].as_i64().unwrap_or(0)).min().unwrap_or(0) >= 0);
    if (trips.len() as f64) < count as f64 / 2.0 {
        return Err(format!("sadzv: {} of {count} trips are yesterday's, today's city timetable not saved", count - trips.len()));
    }
    for t in trips.values_mut() {
        t.get_mut("stops").unwrap().as_array_mut().unwrap().sort_by_key(|s| s[1].as_i64().unwrap_or(0));
    }
    // each route's whole run asked once: every trip of it gets the stops sadzv's platforms left out back
    let mut routes: IndexMap<(String, String), Vec<String>> = IndexMap::new();
    for (k, t) in &trips {
        routes.entry((crate::build::py_str(&t["lineId"]), crate::build::py_str(&t["route"]))).or_default().push(k.clone());
    }
    let mut runs: IndexMap<(String, String), Option<Vec<Stop3>>> = IndexMap::new();
    let keys: Vec<(String, String)> = routes.keys().cloned().collect();
    for chunk in keys.chunks(3) {
        let got = futures::future::join_all(chunk.iter().map(|key| {
            let group = &routes[key];
            let t = group.iter().map(|k| &trips[k]).fold(None::<&Map<String, Value>>, |b, x| match b {
                Some(b) if b["stops"].as_array().unwrap().len() >= x["stops"].as_array().unwrap().len() => Some(b),
                _ => Some(x),
            }).unwrap().clone();
            async move {
                let route = crate::build::py_str(&t["route"]);
                let rn = if !route.is_empty() && route.bytes().all(|b| b.is_ascii_digit()) { json!(route.parse::<i64>().unwrap_or(0)) } else { json!(route) };
                let body = json!({"lineId": t["lineId"], "lineNumber": t["line"], "tripNumber": t["trip"], "routeNumber": rn, "organizationSystemEntityId": 0});
                for attempt in 0..3 {
                    if let Ok(v) = sadzv_call("getPlatformsDataWithHistory", Some(body.clone())).await {
                        let mut ps: Vec<Value> = v["platforms"].as_array().cloned().unwrap_or_default();
                        ps.sort_by_key(|x| int_of(x.get("stopOrder").unwrap_or(&json!(0))));
                        let run: Vec<Stop3> = ps.iter().filter(|x| crate::model::truthy(x.get("platformId")) && crate::model::truthy(x.get("departureTime")))
                            .map(|x| (int_of(&x["platformId"]), int_of(&x["departureTime"]), int_of(x.get("stopOrder").unwrap_or(&json!(0))))).collect();
                        // a route sadzv answers without stops (29 and 30 Nov) is one without a stop list, like an unanswered one:
                        // as an empty run every step after this panicked on its first or last stop
                        return (!run.is_empty()).then_some(run);
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1 + attempt * 2)).await;
                }
                None
            }
        })).await;
        for (key, run) in chunk.iter().zip(got) {
            runs.insert(key.clone(), run);
        }
    }
    // 3 Dec: sadzv answered most routes with no stops, every trip kept only the 2-3 platforms it was listed on:
    // a route without a run takes its whole run from the last day that has one
    let earlier = earlier_runs(folder, &day.format("sadzv-%Y%m%d.json").to_string());
    let mut reused = 0;
    for (key, run) in runs.iter_mut() {
        if run.is_none() {
            *run = earlier.get(key).cloned();
            reused += usize::from(run.is_some());
        }
    }
    let fetched = runs.clone();
    let stop_of: HashMap<i64, Plat> = plats.values().map(|p| (p.0, p.clone())).collect();
    let mut bridged = IndexMap::new();
    for (key, run) in &runs {
        let others: Vec<&Vec<Stop3>> = runs.iter().filter(|(k, r)| k.0 == key.0 && r.is_some()).map(|(_, r)| r.as_ref().unwrap()).collect();
        bridged.insert(key.clone(), run.as_ref().map(|r| bridge(r, &others)));
    }
    let runs = bridged;
    let mut back = IndexMap::new();
    for (key, run) in &runs {
        let others: Vec<&Vec<Stop3>> = fetched.iter().filter(|(k, r)| k.0 == key.0 && k.1 != key.1 && r.is_some()).map(|(_, r)| r.as_ref().unwrap()).collect();
        back.insert(key.clone(), run.as_ref().map(|r| bridge_back(r, &others, &stop_of)));
    }
    let mut runs = back;
    let keys: Vec<(String, String)> = runs.keys().cloned().collect();
    for key in keys {
        let Some(run) = runs[&key].clone() else { continue };
        let others: Vec<Vec<Stop3>> = runs.iter().filter(|(k, r)| k.0 == key.0 && k.1 != key.1 && r.is_some()).map(|(_, r)| r.clone().unwrap()).collect();
        let others: Vec<&Vec<Stop3>> = others.iter().collect();
        let headsign = crate::build::py_str(&trips[&routes[&key][0]]["headsign"]);
        runs.insert(key.clone(), Some(extend(&run, &others, &stop_of, &headsign)));
    }
    for (key, group) in &routes {
        let run: Option<Vec<(i64, i64)>> = runs[key].as_ref().filter(|r| !r.is_empty()).map(|r| r.iter().map(|x| (x.0, x.1)).collect());
        for k in group {
            let stops: Vec<(i64, i64)> = trips[k]["stops"].as_array().unwrap().iter().map(|s| (int_of(&s[0]), int_of(&s[1]))).collect();
            let filled = fill_stops(&stops, run.as_deref());
            trips.get_mut(k).unwrap().insert("stops".into(), json!(filled.iter().map(|s| json!([s.0, s.1])).collect::<Vec<_>>()));
        }
    }
    let kept: Vec<Value> = trips.values().filter(|t| t["stops"].as_array().unwrap().len() >= 2).map(|t| Value::Object(t.clone())).collect();
    let lines: HashSet<String> = kept.iter().map(|t| crate::build::py_str(&t["lineId"])).collect();
    let n = kept.len();
    let data = json!({"date": day.format("%Y-%m-%d").to_string(), "trips": kept,
                      "platforms": plats.values().map(|p| (p.0.to_string(), json!([p.1, p.2, p.3, p.4, p.5]))).collect::<Map<String, Value>>()});
    std::fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, crate::admin_writes::py_dumps_utf8(&data)).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    let mut days: Vec<PathBuf> = std::fs::read_dir(folder).map_err(|e| e.to_string())?.filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("sadzv-") && n.ends_with(".json"))).collect();
    days.sort();
    for old in days.iter().take(days.len().saturating_sub(KEEP_DAYS)) {
        let _ = std::fs::remove_file(old);
    }
    log(&format!("sadzv: {n} city bus trips of {} lines from {} platforms{}{}", lines.len(), plats.len() - failed,
                 if failed > 0 { format!(" ({failed} failed)") } else { String::new() },
                 if reused > 0 { format!(", {reused} routes' stops from an earlier day") } else { String::new() }));
    Ok(true)
}

trait OrEmpty {
    fn or_empty(self, f: impl FnOnce() -> String) -> String;
}

impl OrEmpty for String {
    fn or_empty(self, f: impl FnOnce() -> String) -> String {
        if self.is_empty() { f() } else { self }
    }
}

// ---- after each build (hub.record_build): each feed's trips today, what changed, a mail when a feed broke

fn summary(t: &crate::model::Timetable) -> Value {
    let mut lines: IndexMap<String, i64> = IndexMap::new();
    for trip in &t.trips {
        *lines.entry(format!("{}|{}", trip.4, trip.2)).or_insert(0) += 1;
    }
    let stops: Map<String, Value> = t.station_ids.iter().zip(&t.names).map(|(i, n)| (i.clone(), json!(n))).collect();
    json!({"lines": lines, "stops": stops})
}

fn changes(old: &Value, new: &Value) -> Value {
    let keys = |v: &Value| -> HashSet<String> { v.as_object().map(|m| m.keys().cloned().collect()).unwrap_or_default() };
    let (ol, nl) = (&old["lines"], &new["lines"]);
    let both: Vec<String> = keys(ol).intersection(&keys(nl)).cloned().collect();
    let mut changed: Vec<Value> = both.iter().filter_map(|k| {
        let (a, b) = (ol[k].as_i64().unwrap_or(0), nl[k].as_i64().unwrap_or(0));
        ((b - a).abs() as f64 >= 5f64.max(0.3 * a as f64)).then(|| json!({"line": k, "before": a, "after": b}))
    }).collect();
    changed.sort_by_key(|x| -(x["after"].as_i64().unwrap() - x["before"].as_i64().unwrap()).abs());
    changed.truncate(200);
    let sorted = |mut v: Vec<String>, n: usize| { v.sort(); v.truncate(n); v };
    let names = |side: &Value, ks: Vec<String>| ks.iter().map(|k| crate::model::text_of(&side["stops"][k])).collect::<Vec<_>>();
    let (os, ns) = (keys(&old["stops"]), keys(&new["stops"]));
    json!({"newLines": sorted(keys(nl).difference(&keys(ol)).cloned().collect(), usize::MAX), "goneLines": sorted(keys(ol).difference(&keys(nl)).cloned().collect(), usize::MAX),
           "changedLines": changed,
           "newStops": sorted(names(new, ns.difference(&os).cloned().collect()), 500), "goneStops": sorted(names(old, os.difference(&ns).cloned().collect()), 500)})
}

/// 2.14: what looks wrong in the data today, for the admins' mail (each a line; none: nothing).
fn data_check(t: &crate::model::Timetable, feeds: &IndexMap<String, Option<i64>>, downloads: &HashMap<String, (i64, String)>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some((_, r)) = downloads.get("osm-posts").filter(|d| d.1.starts_with("not read")) {
        out.push(format!("OpenStreetMap stop posts: {r} (last week's list stays in use)"));
    }
    let folder = crate::build::gtfs_dir();
    for feed in feeds.keys() {
        let age = std::fs::metadata(folder.join(format!("{feed}.zip"))).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).map(|a| a.as_secs() / 86400);
        if let Some(days) = age.filter(|&d| d >= 45) {
            out.push(format!("{feed}: the timetable file hasn't changed for {days} days (is the source still updated?)"));
        }
    }
    // a road trace that starts or ends far from its stop: the stop or the trace is in the wrong place
    let traces = t.traces();
    let mut far: Vec<(f64, String)> = Vec::new();
    for (key, e) in &traces.ends {
        let Some((a, b)) = key.split_once('>') else { continue };
        for (sid, p) in [(a, e[0]), (b, e[1])] {
            let Some(&s) = t.by_id.get(sid) else { continue };
            let Some((la, lo)) = t.point(s) else { continue };
            let d = crate::model::meters(la, lo, p[0], p[1]);
            if d > 300.0 {
                far.push((d, format!("{} ({key}): {} m", t.names[s as usize], d.round())));
            }
        }
    }
    far.sort_by(|x, y| y.0.total_cmp(&x.0));
    if !far.is_empty() {
        out.push(format!("{} road traces start or end over 300 m from their stop, the worst: {}", far.len(),
                         far.iter().take(5).map(|f| f.1.as_str()).collect::<Vec<_>>().join("; ")));
    }
    let mut used: HashSet<u32> = HashSet::new();
    for trip in &t.trips {
        used.extend(trip.7.iter().copied());
    }
    let mut lost: Vec<&str> = used.iter().filter(|&&s| t.point(s).is_none()).map(|&s| t.names[s as usize].as_str()).collect();
    lost.sort();
    if !lost.is_empty() {
        out.push(format!("{} stops buses use have no position: {}", lost.len(), lost.iter().take(10).copied().collect::<Vec<_>>().join(", ")));
    }
    out
}

pub fn record_build(t: &crate::model::Timetable, feeds: &IndexMap<String, Option<i64>>) -> Result<(), String> {
    let conn = crate::admin::open()?;
    let e = |x: rusqlite::Error| x.to_string();
    let day = crate::model::local_date(now()).format("%Y-%m-%d").to_string();
    let mut alerts = Vec::new();
    let downloads = state().lock().unwrap().downloads.clone();
    for (feed, trips) in feeds {
        let result = downloads.get(feed).map(|d| d.1.clone()).unwrap_or_default();
        let failed = trips.is_none() || result.starts_with("not read");
        let prev: Option<i64> = conn.query_row("SELECT trips FROM feed_history WHERE feed=?1 AND day<?2 AND trips IS NOT NULL ORDER BY day DESC LIMIT 1", [feed, &day], |r| r.get(0))
            .ok();
        let n = trips.unwrap_or(0);
        let dropped = !failed && prev.is_some_and(|p| p >= 20 && (n as f64) < 0.7 * p as f64);
        let alerted: Option<i64> = conn.query_row("SELECT alerted FROM feed_history WHERE day=?1 AND feed=?2", [&day, feed], |r| r.get(0)).ok();
        conn.execute("INSERT INTO feed_history(day, feed, trips, result) VALUES (?1,?2,?3,?4) ON CONFLICT(day, feed) DO UPDATE SET trips=excluded.trips, result=excluded.result",
                     rusqlite::params![day, feed, if failed { None } else { Some(n) }, result.chars().take(200).collect::<String>()]).map_err(e)?;
        if (failed || dropped) && !alerted.is_some_and(|a| a != 0) {
            alerts.push(format!("{feed}: {}", if result.starts_with("not read") { format!("could not be read ({result})") } else if failed { "could not be read".into() } else { format!("{n} trips, was {}", prev.unwrap_or(0)) }));
            conn.execute("UPDATE feed_history SET alerted=1 WHERE day=?1 AND feed=?2", [&day, feed]).map_err(e)?;
        }
    }
    // 2.14: the day's data check, once a day (the first build after 05:00)
    let checked: Option<String> = conn.query_row("SELECT value FROM settings WHERE key='data_check_day'", [], |r| r.get(0)).ok();
    if bratislava().hour() >= 5 && checked.as_deref() != Some(day.as_str()) {
        alerts.extend(data_check(t, feeds, &downloads));
        conn.execute("INSERT INTO settings(key, value) VALUES ('data_check_day', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [&day]).map_err(e)?;
    }
    let now_summary = summary(t);
    let last: Option<String> = conn.query_row("SELECT data FROM build_snapshots ORDER BY built DESC LIMIT 1", [], |r| r.get(0)).ok();
    let ch = last.and_then(|l| serde_json::from_str::<Value>(&l).ok()).map_or(json!({}), |old| changes(&old, &now_summary));
    conn.execute("INSERT OR REPLACE INTO build_snapshots(built, data, changes) VALUES (?1,?2,?3)",
                 rusqlite::params![t.built as i64, crate::writes::py_dumps(&now_summary), crate::writes::py_dumps(&ch)]).map_err(e)?;
    conn.execute("DELETE FROM build_snapshots WHERE built NOT IN (SELECT built FROM build_snapshots ORDER BY built DESC LIMIT 15)", []).map_err(e)?;
    let today = crate::model::local_date(now());
    conn.execute("DELETE FROM feed_history WHERE day < ?1", [(today - chrono::Duration::days(90)).format("%Y-%m-%d").to_string()]).map_err(e)?;
    conn.execute("DELETE FROM search_stats WHERE day < ?1", [(today - chrono::Duration::days(90)).format("%Y-%m-%d").to_string()]).map_err(e)?;
    if !alerts.is_empty() {
        let to = crate::mail::staff_mail(&conn, "timetable")?;
        let items: String = alerts.iter().map(|a| format!("<li>{}</li>", crate::mail::esc(a))).collect();
        let public = std::env::var("HUB_PUBLIC_URL").unwrap_or_else(|_| "http://localhost:8080".into()).trim_end_matches('/').to_string();
        let body = format!("<p>The timetable needs a look after today's update:</p><ul>{items}</ul><p><a href=\"{public}/dashboard#timetable\">Open the timetable in emHUB</a></p>");
        crate::mail::queue_mail(&to, "emHUB: the timetable needs a look", &body, None, "");
    }
    Ok(())
}

// ---- OpenStreetMap's bus stop posts (build::add_osm_posts)

const OVERPASS: [&str; 2] = ["https://overpass-api.de/api/interpreter", "https://overpass.private.coffee/api/interpreter"];
const POSTS_QUERY: &str = "[out:json][timeout:300];area[\"ISO3166-1\"=\"SK\"][admin_level=2]->.sk;(node[\"highway\"=\"bus_stop\"](area.sk);node[\"public_transport\"=\"platform\"][\"bus\"=\"yes\"](area.sk);node[\"public_transport\"=\"platform\"][\"trolleybus\"=\"yes\"](area.sk););out;";

/// osm-posts.json, asked again once a week (Overpass is often busy: a failure keeps last week's).
async fn osm_posts(folder: &Path) -> Result<bool, String> {
    let path = folder.join("osm-posts.json");
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok());
    if age.is_some_and(|a| a.as_secs() < 7 * 86400) {
        return Ok(false);
    }
    let mut last = String::new();
    for attempt in 0..4u64 {
        let url = OVERPASS[attempt as usize % OVERPASS.len()];
        let got = crate::live::client().post(url).form(&[("data", POSTS_QUERY)]).header("User-Agent", "emhub (Plan&Ride)")
            .timeout(std::time::Duration::from_secs(360)).send().await.and_then(|r| r.error_for_status());
        match got {
            Ok(r) => match r.json::<Value>().await {
                Ok(v) => {
                    let posts: Vec<Value> = v["elements"].as_array().into_iter().flatten().filter_map(|n| {
                        let tags = &n["tags"];
                        let text = |k: &str| tags.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string();
                        let number = [text("local_ref"), text("ref")].into_iter().find(|r| !r.is_empty() && r.len() <= 6).unwrap_or_default();
                        Some(json!([n["lat"].as_f64()?, n["lon"].as_f64()?, text("name"), number]))
                    }).collect();
                    if posts.len() < 5000 {
                        return Err(format!("only {} posts came, keeping the old list", posts.len()));
                    }
                    let tmp = path.with_extension("tmp");
                    std::fs::write(&tmp, serde_json::to_string(&posts).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
                    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
                    log(&format!("OpenStreetMap: {} bus stop posts", posts.len()));
                    return Ok(true);
                }
                Err(e) => last = e.to_string(),
            },
            Err(e) => last = e.to_string(),
        }
        tokio::time::sleep(std::time::Duration::from_secs(30 * (attempt + 1))).await;
    }
    Err(last)
}

// ---- the refresh (timetable.update, refresher)

async fn update(fetch_feeds: bool) {
    {
        let mut s = state().lock().unwrap();
        if s.busy {
            return;
        }
        s.busy = true;
    }
    let folder = crate::build::gtfs_dir();
    let feeds = crate::admin::open().map(|c| crate::build::feed_list(&c)).unwrap_or_default();
    if fetch_feeds {
        log(&format!("checking {} feeds for updates", feeds.len()));
        download(&folder, &feeds).await;
    }
    // just after midnight sadzv still lists yesterday's trips: a restart then mustn't call the day broken (29 Nov)
    let early = bratislava().hour() < 3;
    // in its own task: a panic in one odd trip costs that day's read (logged), not the nightly refresher (29, 30 Nov)
    let read = if early {
        Ok(false)
    } else {
        let f = folder.clone();
        tokio::spawn(async move { collect(&f).await }).await.unwrap_or_else(|e| Err(format!("crashed: {e}")))
    };
    match read {
        Ok(true) => {
            state().lock().unwrap().downloads.insert(CITY_FEED.into(), (now(), "read".into()));
        }
        Ok(false) => {}
        Err(e) => {
            log(&format!("city buses not read: {e}"));
            state().lock().unwrap().downloads.insert(CITY_FEED.into(), (now(), format!("not read: {e}")));
        }
    }
    if fetch_feeds {
        match osm_posts(&folder).await {
            Ok(true) => { state().lock().unwrap().downloads.insert("osm-posts".into(), (now(), "read".into())); }
            Ok(false) => {}
            Err(e) => {
                log(&format!("OpenStreetMap posts not read: {e}"));
                state().lock().unwrap().downloads.insert("osm-posts".into(), (now(), format!("not read: {e}")));
            }
        }
    }
    if let Some(h) = crate::tt::holder() {
        if let Err(e) = tokio::task::spawn_blocking(move || h.rebuild()).await.map_err(|e| e.to_string()).and_then(|r| r) {
            log(&format!("update failed, keeping the previous timetable: {e}"));
        }
    }
    state().lock().unwrap().busy = false;
}

/// At the start (fetching what's missing), every night at 04:30 and when asked.
pub async fn refresher() {
    let folder = crate::build::gtfs_dir();
    let feeds = crate::admin::open().map(|c| crate::build::feed_list(&c)).unwrap_or_default();
    let missing = feeds.iter().any(|f| !folder.join(format!("{f}.zip")).exists() || !folder.join(format!("{f}.src")).exists());
    if missing {
        update(true).await;
    }
    loop {
        // 04:30 in Bratislava (the server's clock is UTC)
        let now = bratislava().naive_local();
        let mut wake_at = now.date().and_hms_opt(4, 30, 0).unwrap();
        if wake_at <= now {
            wake_at += chrono::Duration::days(1);
        }
        let wait = (wake_at - now).to_std().unwrap_or_default();
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = wake().notified() => {}
        }
        update(true).await;
    }
}

/// GET timetable/status (timetable.status, with the feed list and where feeds come from).
pub fn status(conn: &rusqlite::Connection, t: Option<&crate::model::Timetable>) -> Value {
    let folder = crate::build::gtfs_dir();
    let feeds = crate::build::feed_list(conn);
    let counts = crate::tt::holder().and_then(|h| h.with_build(|b| b.feeds.clone())).unwrap_or_default();
    let trips_of = |f: &str| counts.get(f).map_or(Value::Null, |n| n.map_or(json!("failed"), |n| json!(n)));
    let s = state().lock().unwrap();
    let mut files = Map::new();
    for feed in &feeds {
        let meta = std::fs::metadata(folder.join(format!("{feed}.zip"))).ok();
        let mut v = json!({"size": meta.as_ref().map(|m| m.len()), "modified": meta.as_ref().and_then(|m| m.modified().ok()).map(epoch), "trips": if t.is_some() { trips_of(feed) } else { Value::Null }});
        if let Some((at, result)) = s.downloads.get(feed) {
            v["at"] = json!(at);
            v["result"] = json!(result);
        }
        files.insert(feed.clone(), v);
    }
    let mut days: Vec<PathBuf> = std::fs::read_dir(&folder).into_iter().flatten().filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("sadzv-") && n.ends_with(".json"))).collect();
    days.sort();
    if let Some(latest) = days.last() {
        let meta = std::fs::metadata(latest).ok();
        let modified = meta.as_ref().and_then(|m| m.modified().ok()).map(epoch);
        let stem = latest.file_stem().and_then(|x| x.to_str()).unwrap_or("").get(6..).unwrap_or("").to_string();
        let mut result = format!("{} days read from sadzv, latest {stem}", days.len());
        let mut at = json!(modified);
        if let Some((when, r)) = s.downloads.get(CITY_FEED).filter(|d| d.1.starts_with("not read")) {
            result = format!("{r}; {result}");
            at = json!(when);
        }
        files.insert(CITY_FEED.into(), json!({"size": meta.map(|m| m.len()), "modified": modified, "trips": if t.is_some() { trips_of(CITY_FEED) } else { Value::Null }, "result": result, "at": at}));
    }
    let source: Vec<String> = [cis_url(), feed_url()].into_iter().filter(|u| !u.is_empty()).collect();
    json!({"ready": t.is_some(), "busy": s.busy, "builtAt": t.map(|t| t.built as i64), "trips": t.map_or(0, |t| t.trips.len()), "stations": t.map_or(0, |t| t.names.len()),
           "feeds": files, "log": s.log.iter().rev().map(|(at, text)| json!({"at": at, "text": text})).collect::<Vec<_>>(),
           "feedList": crate::admin_views::full_setting(conn, "gtfs_feeds"), "source": source.join(" then ")})
}

pub fn bratislava() -> chrono::DateTime<chrono_tz::Tz> {
    chrono::Utc::now().with_timezone(&chrono_tz::Europe::Bratislava)
}

fn epoch(t: std::time::SystemTime) -> i64 {
    t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// POST timetable/feeds: the feed list saved, then downloaded and built.
pub fn save_feeds(conn: &rusqlite::Connection, user: &str, data: &Map<String, Value>) -> Result<(u16, Value), String> {
    let text = data.get("feeds").map(crate::build::py_str).unwrap_or_default();
    let names: Vec<&str> = text.split(|c: char| c == ',' || c.is_whitespace()).map(str::trim).filter(|f| !f.is_empty()).collect();
    if names.is_empty() || !names.iter().all(|f| f.len() <= 60 && f.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')) {
        return Ok((400, json!({"error": "Feed names are lowercase letters, digits, - and _"})));
    }
    let mut unique: Vec<&str> = Vec::new();
    for n in &names {
        if !unique.contains(n) {
            unique.push(n);
        }
    }
    conn.execute("INSERT INTO settings(key, value) VALUES ('gtfs_feeds', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [unique.join(",")]).map_err(|e| e.to_string())?;
    log(&format!("{user} changed the feed list: {}", names.join(", ")));
    request_update();
    Ok((200, json!({"ok": true})))
}

/// The build's own log lines (Build.note) also on the Timetable page.
pub fn log_build(lines: &[String], t: &crate::model::Timetable, feeds: usize, failed: &[String], secs: f64) {
    for l in lines {
        log(l);
    }
    log(&format!("loaded {} trips, {} stations from {feeds} feeds in {secs:.0} s{}", t.trips.len(), t.names.len(),
                 if failed.is_empty() { String::new() } else { format!("; failed: {}", failed.join(", ")) }));
}

#[cfg(test)]
mod earlier_run_tests {
    #[test]
    fn a_route_without_stops_takes_the_last_days_run() {
        let dir = std::env::temp_dir().join(format!("emhub-runs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let day = |stops: &str| format!(r#"{{"trips":[{{"lineId":910009193,"route":"6008","stops":{stops}}}]}}"#);
        std::fs::write(dir.join("sadzv-20261201.json"), day("[[1,0],[2,60]]")).unwrap();
        std::fs::write(dir.join("sadzv-20261202.json"), day("[[1,0],[2,60],[3,120]]")).unwrap();
        std::fs::write(dir.join("sadzv-20261203.json"), day("[[1,0]]")).unwrap();
        let runs = super::earlier_runs(&dir, "sadzv-20261203.json");
        let run = &runs[&("910009193".to_string(), "6008".to_string())];
        assert_eq!(run.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(), [(1, 0), (2, 60), (3, 120)]);
        // today's trip listed on two platforms gets the whole run, shifted to its own times
        let filled = super::fill_stops(&[(2, 1000), (3, 1060)], Some(&run.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>()));
        assert_eq!(filled, [(1, 940), (2, 1000), (3, 1060)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
