//! The open day's demo phones (hub.py: demo_saved, demo_write, demo_facts, demo_for, demo_record, demo_push, demo_qr_scan,
//! GET/POST demo, POST demo/apk, /api/v1/demo/apk, the phones' socket /api/v1/demo/live) and the open day page with its
//! questionnaire (survey_answer, survey_summary).

use axum::extract::ws::{Message, WebSocket};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const MODES: [&str; 3] = ["tour", "hold", "off"];
const OWN: [&str; 5] = ["mode", "hold", "message", "kiosk", "locked"];
const LIKED: [&str; 6] = ["live", "planner", "follow", "watch", "tickets", "map"];
const DOWNLOAD: [&str; 4] = ["have", "yes", "maybe", "no"];
const TRAVEL: [&str; 4] = ["daily", "weekly", "sometimes", "rarely"];

fn now() -> i64 {
    crate::community::now()
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn truthy(v: Option<&Value>) -> bool {
    crate::model::truthy(v)
}

fn clean(v: Option<&Value>, n: usize) -> String {
    crate::admin_writes::clean_pub(v, n)
}

fn folder() -> std::path::PathBuf {
    std::path::Path::new(&crate::community::db_path()).parent().map(|p| p.to_path_buf()).unwrap_or_default()
}

fn today() -> String {
    crate::downloads::bratislava().format("%Y-%m-%d").to_string()
}

// ---- demo.json

fn file_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(Default::default)
}

pub fn saved() -> Map<String, Value> {
    let mut s: Map<String, Value> = std::fs::read_to_string(folder().join("demo.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned()).unwrap_or_default();
    for (k, v) in [("epoch", json!(0)), ("mode", json!("tour")), ("hold", json!("")), ("idleSeconds", json!(60)), ("resetAt", json!(0)),
                   ("message", json!({"text": "", "style": "slide"})), ("steps", json!([])), ("kiosk", json!(false)), ("locked", json!(false)),
                   ("lockAt", json!(0)), ("pin", json!("")), ("apk", json!({})), ("devices", json!({})), ("visits", json!({})), ("stats", json!({}))] {
        s.entry(k).or_insert(v);
    }
    s
}

/// Read, change and save demo.json in one go (demo_write).
fn write(change: impl FnOnce(&mut Map<String, Value>)) -> Map<String, Value> {
    let _l = file_lock().lock().unwrap();
    let mut s = saved();
    if !truthy(s.get("pin")) {
        let mut b = [0u8; 4];
        getrandom::getrandom(&mut b).expect("random");
        s.insert("pin".into(), json!(format!("{:06}", u32::from_le_bytes(b) % 1_000_000)));
    }
    change(&mut s);
    for key in ["visits", "stats"] {
        if let Some(m) = s.get_mut(key).and_then(Value::as_object_mut) {
            let mut days: Vec<String> = m.keys().cloned().collect();
            days.sort();
            for old in days.iter().take(days.len().saturating_sub(30)) {
                m.remove(old);
            }
        }
    }
    let path = folder().join("demo.json");
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, crate::admin_writes::py_dumps_utf8(&Value::Object(s.clone()))).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    s
}

// ---- the phones now (in memory, as Python had them)

#[derive(Default)]
struct Phones {
    devices: IndexMap<String, Map<String, Value>>,
    sockets: HashMap<String, (u64, tokio::sync::mpsc::UnboundedSender<String>)>,
    visits: HashMap<String, i64>,
    screens: HashMap<String, String>,
    next: u64,
    facts: Option<(std::time::Instant, Value)>,
}

fn phones() -> &'static Mutex<Phones> {
    static P: OnceLock<Mutex<Phones>> = OnceLock::new();
    P.get_or_init(Default::default)
}

fn facts() -> Value {
    if let Some((at, f)) = &phones().lock().unwrap().facts {
        if at.elapsed().as_secs() <= 60 {
            return f.clone();
        }
    }
    let t = crate::tt::holder().and_then(|h| h.current());
    let searches: i64 = crate::admin::open().ok().and_then(|c| c.query_row("SELECT SUM(n) FROM search_stats WHERE kind='route' AND day=?1", [today()], |r| r.get::<_, Option<i64>>(0)).ok().flatten()).unwrap_or(0);
    let f = json!({"operators": t.as_ref().map_or(0, |t| t.trips.iter().map(|x| x.4.as_str()).collect::<std::collections::HashSet<_>>().len()),
                   "stops": t.as_ref().map_or(0, |t| t.names.len()), "searchesToday": searches});
    phones().lock().unwrap().facts = Some((std::time::Instant::now(), f.clone()));
    f
}

/// What one phone does: its own choices where it has them, else everyone's (demo_for).
fn demo_for(s: &Map<String, Value>, device: &str) -> Map<String, Value> {
    let empty = Map::new();
    let own = s["devices"].get(device).and_then(Value::as_object).unwrap_or(&empty);
    let message = if own.get("message").is_some_and(|m| truthy(m.get("text"))) { own["message"].clone() } else { s["message"].clone() };
    let pick = |k: &str| own.get(k).unwrap_or(&s[k]).clone();
    let int = |v: Option<&Value>| v.and_then(Value::as_i64).unwrap_or(0);
    let pin = crate::model::text_of(&s["pin"]);
    let out = json!({"now": now_ms(), "epoch": s["epoch"], "mode": if truthy(own.get("mode")) { own["mode"].clone() } else { s["mode"].clone() },
        "hold": if truthy(own.get("mode")) { own.get("hold").cloned().unwrap_or(Value::Null) } else { s["hold"].clone() }, "idleSeconds": s["idleSeconds"],
        "resetAt": int(s.get("resetAt")).max(int(own.get("resetAt"))), "name": own.get("name").cloned().unwrap_or(json!("")), "group": own.get("group").cloned().unwrap_or(json!("")),
        "message": message.get("text").cloned().unwrap_or(json!("")), "messageStyle": message.get("style").cloned().unwrap_or(json!("slide")),
        "steps": s["steps"], "offsetMs": int(own.get("offsetMs")), "kiosk": truthy(Some(&pick("kiosk"))), "locked": truthy(Some(&pick("locked"))),
        "lockAt": int(s.get("lockAt")).max(int(own.get("lockAt"))),
        "pinHash": if pin.is_empty() { String::new() } else { format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(pin.as_bytes())) },
        "apkSha": s["apk"].get("sha256").cloned().unwrap_or(json!("")), "updateAt": int(own.get("updateAt")), "removeAt": int(own.get("removeAt")),
        "facts": facts()});
    out.as_object().unwrap().clone()
}

fn control(s: &Map<String, Value>, device: &str, t: Option<&Value>) -> String {
    let mut m = demo_for(s, device);
    m.insert("type".into(), json!("control"));
    if let Some(t) = t {
        m.insert("t".into(), t.clone());
    }
    Value::Object(m).to_string()
}

/// The phones (all, or these) told at once what to show; `extra` instead for a one-off order (demo_push).
fn push(devices: Option<&[String]>, extra: Option<Value>) {
    let s = saved();
    let targets: Vec<(String, tokio::sync::mpsc::UnboundedSender<String>)> = phones().lock().unwrap().sockets.iter()
        .filter(|(d, _)| devices.is_none_or(|ds| ds.contains(d))).map(|(d, (_, tx))| (d.clone(), tx.clone())).collect();
    for (d, tx) in targets {
        let _ = tx.send(extra.as_ref().map_or_else(|| control(&s, &d, None), |e| e.to_string()));
    }
}

/// What a phone says it shows now: a visitor picking it up or putting it down is a visit, a new tab a tab opened.
fn record(device: &str, data: &Map<String, Value>) {
    let steps: Vec<Value> = data.get("steps").and_then(Value::as_array).cloned().unwrap_or_default();
    let visitor = truthy(data.get("visitor"));
    let screen = clean(data.get("screen"), 40);
    let (change, tab, started) = {
        let mut p = phones().lock().unwrap();
        if !p.devices.contains_key(device) && p.devices.len() >= 50 {
            return;
        }
        let battery = data.get("battery").filter(|b| b.as_i64().is_some_and(|n| (0..=100).contains(&n)) && b.is_i64()).cloned().unwrap_or(Value::Null);
        let b = |k: &str| json!(truthy(data.get(k)));
        let row = json!({"id": device, "model": clean(data.get("model"), 60), "version": clean(data.get("version"), 30), "touring": b("touring"), "visitor": visitor,
            "step": clean(data.get("step"), 60), "screen": screen, "seen": now(), "battery": battery, "charging": b("charging"), "owner": b("owner"),
            "kioskOn": b("kioskOn"), "lockOn": b("lockOn"), "unlocked": b("unlocked"), "apkSha": clean(data.get("apkSha"), 64), "updating": clean(data.get("updating"), 80),
            "steps": steps.iter().take(40).filter_map(|x| x.as_array().filter(|a| a.len() == 2).map(|a| json!([clean(a.first(), 30), clean(a.get(1), 60)]))).collect::<Vec<_>>()});
        p.devices.insert(device.to_string(), row.as_object().unwrap().clone());
        let started = p.visits.get(device).copied();
        let tab = (visitor && !screen.is_empty() && p.screens.get(device) != Some(&screen)).then(|| screen.clone());
        if visitor {
            p.screens.insert(device.to_string(), screen.clone());
        } else {
            p.screens.remove(device);
        }
        let change = if visitor && started.is_none() {
            p.visits.insert(device.to_string(), now());
            Some("start")
        } else if !visitor && started.is_some() {
            p.visits.remove(device);
            Some("end")
        } else {
            None
        };
        (change, tab, started)
    };
    if change.is_none() && tab.is_none() {
        return;
    }
    let day = today();
    let picked_at = clean(data.get("fromStep"), 60);
    write(|s| {
        let stats = s["stats"].as_object_mut().unwrap().entry(day.clone()).or_insert(json!({}));
        let bump = |v: &mut Value, group: &str, key: &str| {
            let g = v.as_object_mut().unwrap().entry(group).or_insert(json!({}));
            let n = g.get(key).and_then(Value::as_i64).unwrap_or(0) + 1;
            g[key] = json!(n);
        };
        if change == Some("start") && !picked_at.is_empty() {
            bump(stats, "steps", &picked_at);
        }
        if let Some(tab) = &tab {
            bump(stats, "tabs", tab);
        }
        if let Some(c) = change {
            let row = s["visits"].as_object_mut().unwrap().entry(day.clone()).or_insert(json!({})).as_object_mut().unwrap().entry(device.to_string()).or_insert(json!([0, 0]));
            if c == "start" {
                row[0] = json!(row[0].as_i64().unwrap_or(0) + 1);
            } else {
                row[1] = json!(row[1].as_i64().unwrap_or(0) + now() - started.unwrap_or(now()));
            }
        }
    });
}

/// The open day page opened from the phones' QR code (demo_qr_scan).
fn qr_scan() {
    let day = today();
    write(|s| {
        let st = s["stats"].as_object_mut().unwrap().entry(day).or_insert(json!({}));
        let n = st.get("qr").and_then(Value::as_i64).unwrap_or(0) + 1;
        st["qr"] = json!(n);
    });
}

// ---- the questionnaire

fn survey_summary() -> Result<Value, String> {
    let conn = crate::admin::open()?;
    let day_start = crate::downloads::bratislava().date_naive().and_hms_opt(0, 0, 0).unwrap().and_local_timezone(chrono_tz::Europe::Bratislava).single().map_or(0, |d| d.timestamp());
    let rows = crate::admin::rows(&conn, "SELECT * FROM openday_answers ORDER BY id DESC", &[])?;
    let mut counts = json!({"liked": LIKED.iter().map(|k| (k.to_string(), json!(0))).collect::<Map<_, _>>(),
                            "download": DOWNLOAD.iter().map(|k| (k.to_string(), json!(0))).collect::<Map<_, _>>(),
                            "travel": TRAVEL.iter().map(|k| (k.to_string(), json!(0))).collect::<Map<_, _>>()});
    let text = |r: &Map<String, Value>, k: &str| crate::model::text_of(r.get(k).unwrap_or(&Value::Null));
    for r in &rows {
        for v in text(r, "liked").split(',').filter(|v| !v.is_empty()) {
            let n = counts["liked"].get(v).and_then(Value::as_i64).unwrap_or(0) + 1;
            counts["liked"][v] = json!(n);
        }
        for key in ["download", "travel"] {
            let v = text(r, key);
            if !v.is_empty() {
                let n = counts[key].get(&v).and_then(Value::as_i64).unwrap_or(0) + 1;
                counts[key][v.as_str()] = json!(n);
            }
        }
    }
    let ratings: Vec<i64> = rows.iter().filter_map(|r| r.get("rating").and_then(Value::as_i64).filter(|&x| x != 0)).collect();
    Ok(json!({"total": rows.len(), "today": rows.iter().filter(|r| r["created_at"].as_i64().unwrap_or(0) >= day_start).count(), "counts": counts,
              "rating": if ratings.is_empty() { Value::Null } else { json!(crate::live::round_to(ratings.iter().sum::<i64>() as f64 / ratings.len() as f64, 1)) },
              "ratings": ratings.len(),
              "comments": rows.iter().filter(|r| !text(r, "comment").is_empty()).take(50).map(|r| json!({"at": r["created_at"], "text": r["comment"], "lang": r["lang"]})).collect::<Vec<_>>()}))
}

/// One filled-in questionnaire (survey_answer): false when nothing was answered.
fn survey_answer(form: &HashMap<String, Vec<String>>, lang: &str) -> Result<bool, String> {
    let get = |k: &str| form.get(k).cloned().unwrap_or_default();
    let one = |k: &str, allowed: &[&str]| get(k).into_iter().find(|v| allowed.contains(&v.as_str())).unwrap_or_default();
    let liked: Vec<&str> = LIKED.iter().copied().filter(|v| get("liked").iter().any(|x| x == v)).collect();
    let rating = get("rating").into_iter().find(|v| ["1", "2", "3", "4", "5"].contains(&v.as_str())).map(|v| v.parse::<i64>().unwrap());
    let comment = clean(Some(&json!(get("comment").into_iter().next().unwrap_or_default())), 500);
    let (liked, download, travel) = (liked.join(","), one("download", &DOWNLOAD), one("travel", &TRAVEL));
    if liked.is_empty() && download.is_empty() && travel.is_empty() && rating.is_none() && comment.is_empty() {
        return Ok(false);
    }
    crate::admin::open()?.execute("INSERT INTO openday_answers(created_at, lang, liked, download, travel, rating, comment) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                                  rusqlite::params![now(), lang, liked, download, travel, rating, comment]).map_err(|e| e.to_string())?;
    Ok(true)
}

const THANKS_SK: &str = "<section><h1>Ďakujeme!</h1><p class=\"lead\">Vaše odpovede nám pomôžu Plan&amp;Ride zlepšiť.</p><div class=\"actions\"><a class=\"btn\" href=\"https://play.google.com/store/apps/details?id=com.ksjd.testem&amp;hl=sk\">Stiahnuť z Google Play</a><a class=\"btn quiet\" href=\"%WEB_URL%\">Otvoriť v prehliadači</a></div></section>";
const THANKS_EN: &str = "<section><h1>Thank you!</h1><p class=\"lead\">Your answers help us make Plan&amp;Ride better.</p><div class=\"actions\"><a class=\"btn\" href=\"https://play.google.com/store/apps/details?id=com.ksjd.testem&amp;hl=en\">Get it on Google Play</a><a class=\"btn quiet\" href=\"%WEB_URL%\">Open in the browser</a></div></section>";

/// GET /den (with ?z=qr from the phones' code) and POST /den (the questionnaire). (status, content type, body, Location).
pub fn openday(lang: &str, post: Option<&[u8]>, qr: bool, allowed: bool) -> Result<(u16, &'static str, String, Option<String>), String> {
    let conn = crate::admin::open()?;
    let Some(body) = post else {
        if qr {
            qr_scan();
        }
        return Ok((200, "text/html", crate::pages::render_site(&conn, "openday", lang, None)?, None));
    };
    if !allowed {
        return Ok((429, "application/json", json!({"error": "Too many requests"}).to_string(), None));
    }
    let mut form: HashMap<String, Vec<String>> = HashMap::new();
    for (k, v) in form_urlencoded::parse(&body[..body.len().min(10_000)]) {
        form.entry(k.into_owned()).or_default().push(v.into_owned());
    }
    if !survey_answer(&form, lang)? {
        return Ok((303, "text/html", String::new(), Some(crate::pages::site_url("openday", lang))));
    }
    Ok((200, "text/html", crate::pages::render_site(&conn, "openday", lang, Some(if lang == "en" { THANKS_EN } else { THANKS_SK }))?, None))
}

// ---- the dashboard (GET demo, POST demo, POST demo/apk)

pub fn view() -> Result<Value, String> {
    let s = saved();
    let day = today();
    let empty = Map::new();
    let today_visits = s["visits"].get(&day).and_then(Value::as_object).cloned().unwrap_or_default();
    // copied out: demo_for reads facts(), which takes this lock too (holding it here hung the server, 2026-11-29)
    let (phone_list, visits, online): (Vec<Map<String, Value>>, HashMap<String, i64>, std::collections::HashSet<String>) = {
        let p = phones().lock().unwrap();
        (p.devices.values().cloned().collect(), p.visits.clone(), p.sockets.keys().cloned().collect())
    };
    let mut devices: Vec<Value> = Vec::new();
    for d in &phone_list {
        let id = crate::model::text_of(&d["id"]);
        let shown = demo_for(&s, &id);
        let own = s["devices"].get(&id).and_then(Value::as_object).unwrap_or(&empty);
        let v = today_visits.get(&id).cloned().unwrap_or(json!([0, 0]));
        let mut seconds = v[1].as_i64().unwrap_or(0);
        if let Some(st) = visits.get(&id) {
            seconds += now() - st;
        }
        let mut row = d.clone();
        for (k, x) in [("mode", shown["mode"].clone()), ("hold", shown["hold"].clone()), ("name", shown["name"].clone()), ("group", shown["group"].clone()),
                       ("own", own.get("mode").cloned().unwrap_or(json!(""))), ("message", own.get("message").and_then(|m| m.get("text")).cloned().unwrap_or(json!(""))),
                       ("offsetMs", shown["offsetMs"].clone()), ("kiosk", shown["kiosk"].clone()), ("locked", shown["locked"].clone()),
                       ("current", json!(!truthy(s.get("apk")) || d.get("apkSha") == s["apk"].get("sha256"))), ("online", json!(online.contains(&id))),
                       ("visits", v[0].clone()), ("visitSeconds", json!(seconds))] {
            row.insert(k.into(), x);
        }
        devices.push(Value::Object(row));
    }
    let text = |v: &Value, k: &str| crate::model::text_of(v.get(k).unwrap_or(&Value::Null));
    devices.sort_by(|a, b| {
        let key = |x: &Value| (text(x, "group"), { let n = text(x, "name"); if n.is_empty() { text(x, "model") } else { n } }, text(x, "id"));
        key(a).cmp(&key(b))
    });
    let mut groups: Vec<String> = s["devices"].as_object().into_iter().flat_map(|m| m.values()).filter_map(|v| v.get("group").filter(|g| truthy(Some(g))).map(crate::build::py_str)).collect();
    groups.sort();
    groups.dedup();
    let mut out = demo_for(&s, "");
    for (k, x) in [("mode", s["mode"].clone()), ("hold", s["hold"].clone()), ("devices", json!(devices)), ("pin", s["pin"].clone()), ("apk", s["apk"].clone()),
                   ("kiosk", s["kiosk"].clone()), ("locked", s["locked"].clone()), ("groups", json!(groups)), ("stats", s["stats"].get(&day).cloned().unwrap_or(json!({}))),
                   ("survey", survey_summary()?), ("visits", json!(today_visits.values().map(|v| v[0].as_i64().unwrap_or(0)).sum::<i64>())),
                   ("visitSeconds", json!(today_visits.values().map(|v| v[1].as_i64().unwrap_or(0)).sum::<i64>()))] {
        out.insert(k.into(), x);
    }
    Ok(Value::Object(out))
}

fn py_int(v: Option<&Value>, default: i64) -> Result<i64, String> {
    match v {
        Some(x) if truthy(Some(x)) => match x {
            Value::Number(n) => Ok(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64)),
            Value::String(s) => s.trim().parse().map_err(|_| format!("invalid literal for int() with base 10: '{s}'")),
            Value::Bool(b) => Ok(*b as i64),
            _ => Err("int() argument must be a string, a bytes-like object or a real number".into()),
        },
        _ => Ok(default),
    }
}

/// POST demo: for all phones, a group or one (Python's actions, one by one). Ok: (status, answer, the line for the log).
pub fn save(user: &str, data: &Map<String, Value>) -> Result<(u16, Value), String> {
    let at = now_ms();
    let (device, group) = (clean(data.get("device"), 64), clean(data.get("group"), 40));
    let action = data.get("action").and_then(Value::as_str).unwrap_or("").to_string();
    if action == "blink" && !device.is_empty() {
        push(Some(&[device]), Some(json!({"type": "blink"})));
        return Ok((200, json!({"ok": true})));
    }
    let mut gap = 700;
    let mut order: Vec<String> = Vec::new();
    if action == "wave" {
        gap = py_int(data.get("gapMs"), 700)?.clamp(100, 5000);
        let p = phones().lock().unwrap();
        order = p.devices.keys().filter(|d| p.sockets.contains_key(*d)).cloned().collect();
    }
    let mut error = None;
    let mut pushed: Option<Vec<String>> = None;
    let idle = py_int(data.get("idleSeconds"), 60)?;
    let known: HashMap<String, String> = phones().lock().unwrap().devices.iter().map(|(k, v)| (k.clone(), crate::model::text_of(v.get("model").unwrap_or(&Value::Null)))).collect();
    write(|s| {
        let ids: Option<Vec<String>> = if !device.is_empty() {
            Some(vec![device.clone()])
        } else if !group.is_empty() {
            Some(s["devices"].as_object().unwrap().iter().filter(|(_, v)| v.get("group").and_then(Value::as_str) == Some(group.as_str())).map(|(k, _)| k.clone()).collect())
        } else {
            None
        };
        pushed = ids.clone();
        let on = truthy(data.get("on"));
        let targets: Vec<Option<String>> = match &ids { Some(v) => v.iter().cloned().map(Some).collect(), None => vec![None] };
        for target in targets {
            if let Some(d) = &target {
                s["devices"].as_object_mut().unwrap().entry(d.clone()).or_insert(json!({}));
            }
            let all = target.is_none();
            let mut change = |s: &mut Map<String, Value>| -> Option<&'static str> {
                let t: &mut Map<String, Value> = match &target { Some(d) => s.get_mut("devices").unwrap().get_mut(d).unwrap().as_object_mut().unwrap(), None => s };
                let mode = data.get("mode").and_then(Value::as_str);
                match action.as_str() {
                    "mode" if mode.is_some_and(|m| MODES.contains(&m) || (!all && m.is_empty())) => {
                        t.insert("mode".into(), json!(mode.unwrap()));
                        t.insert("hold".into(), json!(clean(data.get("hold"), 30)));
                    }
                    "kiosk" | "locked" => {
                        t.insert(action.clone(), json!(on));
                        if on {
                            t.insert("lockAt".into(), json!(at));
                        }
                    }
                    "follow" if !all => {
                        for k in OWN {
                            t.remove(k);
                        }
                    }
                    "reset" => {
                        t.insert("resetAt".into(), json!(at));
                    }
                    "message" => {
                        t.insert("message".into(), json!({"text": clean(data.get("text"), 300), "style": if data.get("style").and_then(Value::as_str) == Some("strip") { "strip" } else { "slide" }}));
                    }
                    "update" if !all => return Some("update"),
                    "remove" if !all => {
                        t.insert("removeAt".into(), json!(at));
                    }
                    "name" if !device.is_empty() => {
                        t.insert("name".into(), json!(clean(data.get("name"), 40)));
                    }
                    "setgroup" if !device.is_empty() => {
                        t.insert("group".into(), json!(clean(data.get("name"), 40)));
                    }
                    "restart" if all => {
                        t.insert("epoch".into(), json!(at));
                    }
                    "idle" if all => {
                        t.insert("idleSeconds".into(), json!(idle.clamp(15, 600)));
                    }
                    "pin" if all && data.get("pin").map(crate::build::py_str).is_some_and(|p| (4..=8).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit())) => {
                        t.insert("pin".into(), json!(crate::build::py_str(&data["pin"])));
                    }
                    "steps" if all && data.get("steps").is_some_and(Value::is_array) => {
                        let steps: Vec<Value> = data["steps"].as_array().unwrap().iter().take(40).filter(|x| x.is_string()).map(|x| json!(clean(Some(x), 30))).collect();
                        t.insert("steps".into(), json!(steps));
                        t.insert("epoch".into(), json!(at));
                    }
                    "wave" | "line" if all => return Some("order"),
                    _ => return Some("error"),
                }
                None
            };
            match change(s) {
                Some("update") => {
                    if truthy(s.get("apk")) {
                        s["devices"][target.as_ref().unwrap().as_str()]["updateAt"] = json!(at);
                    } else {
                        error = Some("Unknown action for this target");
                    }
                }
                Some("order") => {
                    let devs = s["devices"].as_object_mut().unwrap();
                    for other in devs.values_mut() {
                        if let Some(o) = other.as_object_mut() {
                            o.remove("offsetMs");
                        }
                    }
                    let mut sorted = order.clone();
                    sorted.sort_by_key(|d| {
                        let name = devs.get(d).and_then(|v| v.get("name")).filter(|n| truthy(Some(n))).map(crate::build::py_str).unwrap_or_else(|| known.get(d).cloned().unwrap_or_default());
                        (name, d.clone())
                    });
                    for (i, d) in sorted.iter().enumerate() {
                        devs.entry(d.clone()).or_insert(json!({}))["offsetMs"] = json!(i as i64 * gap);
                    }
                }
                Some(_) => error = Some("Unknown action for this target"),
                None => {}
            }
        }
        if ids.is_none() && ["mode", "kiosk", "locked"].contains(&action.as_str()) {
            let keys: Vec<&str> = if action == "mode" { vec!["mode", "hold"] } else { vec![action.as_str()] };
            for own in s["devices"].as_object_mut().unwrap().values_mut() {
                if let Some(o) = own.as_object_mut() {
                    for k in &keys {
                        o.remove(*k);
                    }
                }
            }
            if action == "mode" {
                s.insert("epoch".into(), json!(at));
            }
        }
    });
    if let Some(e) = error {
        return Ok((400, json!({"error": e})));
    }
    let target = if !device.is_empty() { format!(" {device}") } else if !group.is_empty() { format!(" group {group}") } else { String::new() };
    let text = |k: &str| data.get(k).map(crate::build::py_str).unwrap_or_default();
    let line = format!("demo phones{target}: {action} {} {} {}", text("mode"), text("hold"), text("on"));
    if let Ok(conn) = crate::admin::open() {
        let _ = crate::admin_writes::audit(&conn, user, line.trim());
    }
    push(pushed.as_deref(), None);
    Ok((200, json!({"ok": true})))
}

/// POST demo/apk: the demo build, base64 in JSON.
pub fn upload(user: &str, data: &Map<String, Value>) -> Result<(u16, Value), String> {
    use base64::Engine;
    let text = data.get("apk").filter(|v| truthy(Some(v))).map(crate::build::py_str).unwrap_or_default();
    let Ok(apk) = base64::engine::general_purpose::STANDARD.decode(text.as_bytes()) else { return Ok((400, json!({"error": "Not a base64 APK"}))) };
    if apk.len() < 1000 || &apk[..2] != b"PK" {
        return Ok((400, json!({"error": "Not an APK"})));
    }
    let path = folder().join("demo.apk");
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &apk).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    let sha = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&apk));
    let size = apk.len();
    write(|s| { s.insert("apk".into(), json!({"sha256": sha, "size": size, "at": now(), "by": user})); });
    if let Ok(conn) = crate::admin::open() {
        let _ = crate::admin_writes::audit(&conn, user, &format!("demo phones: build uploaded {} ({size} bytes)", &sha[..12]));
    }
    push(None, None);
    Ok((200, json!({"ok": true, "sha256": sha})))
}

/// GET /api/v1/demo/apk: the uploaded demo build.
pub fn apk() -> Option<Vec<u8>> {
    std::fs::read(folder().join("demo.apk")).ok()
}

/// A demo phone's live line (/api/v1/demo/live?id=): control at once and after each state the phone sends.
pub async fn run_socket(mut ws: WebSocket, device: String) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let me = {
        let mut p = phones().lock().unwrap();
        p.next += 1;
        let me = p.next;
        p.sockets.insert(device.clone(), (me, tx));
        me
    };
    let first = control(&saved(), &device, None);
    if ws.send(Message::Text(first.into())).await.is_ok() {
        loop {
            tokio::select! {
                out = rx.recv() => match out {
                    Some(text) => if ws.send(Message::Text(text.into())).await.is_err() { break },
                    None => break,
                },
                got = tokio::time::timeout(std::time::Duration::from_secs(90), ws.recv()) => match got {
                    Err(_) | Ok(None) | Ok(Some(Err(_))) | Ok(Some(Ok(Message::Close(_)))) => break,
                    Ok(Some(Ok(Message::Text(text)))) => {
                        let Ok(Value::Object(m)) = serde_json::from_str::<Value>(&text) else { continue };
                        if m.get("type").and_then(Value::as_str) == Some("state") {
                            let d = device.clone();
                            let m2 = m.clone();
                            let _ = tokio::task::spawn_blocking(move || record(&d, &m2)).await;
                            if ws.send(Message::Text(control(&saved(), &device, m.get("t")).into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Ok(Some(Ok(_))) => {}
                },
            }
        }
    }
    let visiting = {
        let mut p = phones().lock().unwrap();
        if p.sockets.get(&device).is_some_and(|s| s.0 == me) {
            p.sockets.remove(&device);
        }
        p.visits.contains_key(&device).then(|| p.devices.get(&device).cloned().unwrap_or_default())
    };
    if let Some(mut last) = visiting {
        // gone mid-visit: the visit ends now
        last.insert("visitor".into(), json!(false));
        let d = device.clone();
        let _ = tokio::task::spawn_blocking(move || record(&d, &last)).await;
    }
}
