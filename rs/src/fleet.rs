//! Live buses of the transport companies on qrbus.me for the dashboard's Fleet tab (fleet.py). Records older than
//! 3 minutes don't count; driver fields are dropped here and never kept or shown. Banska Bystrica's buses the city's
//! map page (HUB_CITY_PAGE) has and qrbus doesn't (or has without a trip) are added.

use serde_json::{json, Map, Value};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const CITIES: [(&str, &str, &str, (f64, f64)); 3] = [("bb", "Banská Bystrica and Zvolen", "m.mhdbb.qrbus.me", (48.736, 19.146)),
                                                     ("hk", "Hradec Králové", "m.dpmhk.qrbus.me", (50.21, 15.83)),
                                                     ("ke", "Košice", "qrbus.me", (48.72, 21.26))];
const PASSENGERS: [&str; 5] = ["NumberOfPassengers", "LastNumberOfPassengers", "AllEntryPassengers", "StopEntryPassangers", "StopExitPassengers"];
const MAP_FIELDS: [&str; 12] = ["city", "Vin", "Latitude", "Longitude", "LineNumberText", "TripNumber", "Delay", "Speed", "NumberOfPassengers", "Licence", "Destination", "source"];
const MAX_AGE_S: i64 = 180;

fn truthy(v: Option<&Value>) -> bool {
    crate::model::truthy(v)
}

fn personal(k: &str) -> bool {
    let k = k.to_lowercase();
    k.contains("driver") || k.contains("dut")
}

async fn fetch(host: &str) -> Result<Vec<Value>, String> {
    let body = r#"{"lon1": -18000000, "lat1": -9000000, "lon2": 18000000, "lat2": 9000000}"#;
    let root: Value = crate::live::client().post(format!("https://{host}/api/rest/rtdwebglobal/getVehicleStatus")).header("Content-Type", "application/json")
        .header("Origin", format!("https://{host}")).header("Referer", format!("https://{host}/transport-detail")).body(body)
        .timeout(Duration::from_secs(15)).send().await.map_err(|e| e.to_string())?.json().await.map_err(|e| e.to_string())?;
    let rows = root.get("vehicles").filter(|v| truthy(Some(v))).or_else(|| root.get("vehicleStatus"));
    Ok(rows.and_then(Value::as_array).cloned().unwrap_or_default())
}

/// The city's map page as rows shaped like qrbus's (fleet._portal).
async fn portal(now: i64) -> Option<Vec<Value>> {
    let url = std::env::var("HUB_CITY_PAGE").ok().filter(|u| !u.is_empty())?;
    let text = crate::live::client().get(url).header("X-Requested-With", "XMLHttpRequest").timeout(Duration::from_secs(15)).send().await.ok()?.text().await.ok()?;
    let root: Value = serde_json::from_str(&text).ok()?;
    let snippet = root["snippets"]["snippet--data"].as_str()?;
    let start = snippet.find("rawItems:")? + 9;
    let items: Value = serde_json::Deserializer::from_str(snippet[start..].trim_start()).into_iter::<Value>().next()?.ok()?;
    let s = |v: Option<&Value>| if truthy(v) { crate::build::py_str(v.unwrap()) } else { String::new() };
    let mut out = Vec::new();
    for x in items.as_array()? {
        if !x.is_object() || !crate::model::text_of(x.get("id").unwrap_or(&Value::Null)).starts_with("vehicle-") {
            continue;
        }
        let row = (|| {
            let c = x["position"]["coordinates"].as_array()?;
            if c.len() != 2 {
                return None;
            }
            let (lon, lat) = (c[0].as_f64()?, c[1].as_f64()?);
            let id = crate::build::py_str(x.get("vehicleId")?);
            let deviation = match x.get("deviation") { Some(Value::Number(n)) => n.as_f64()?, Some(Value::String(t)) if !t.is_empty() => t.trim().parse().ok()?, _ => 0.0 };
            let route = match x.get("routeId") { Some(Value::Number(n)) => n.as_i64()?, Some(Value::String(t)) if !t.is_empty() => t.trim().parse().ok()?, _ => 0 };
            Some(json!({"city": "bb", "source": "portal", "Vin": id, "Licence": id, "Latitude": (lat * 1e5).round_ties_even() as i64, "Longitude": (lon * 1e5).round_ties_even() as i64,
                        "DeliveryDateTime": now, "LineNumberText": s(x.get("routeShortName")), "LineId": route, "Delay": (deviation * 60.0).round_ties_even() as i64,
                        "Destination": s(x.get("finalStop")), "NextStop": s(x.get("nextStop").and_then(|n| n.get("name"))), "Mode": s(x.get("itemType"))}))
        })();
        out.extend(row);
    }
    Some(out)
}

async fn city(c: &(&str, &str, &str, (f64, f64))) -> (Value, Vec<Value>) {
    let (cid, name, host, center) = *c;
    let mut out = json!({"id": cid, "name": name, "center": [center.0, center.1], "total": 0, "live": 0, "onTrip": 0, "counted": 0});
    let rows: Vec<Value> = match fetch(host).await {
        Ok(r) => r.into_iter().filter(Value::is_object).collect(),
        Err(e) => {
            out["error"] = json!(e.chars().take(200).collect::<String>());
            return (out, Vec::new());
        }
    };
    let now = crate::community::now();
    let mut live: Vec<Value> = rows.iter().filter(|x| {
        let at = x.get("DeliveryDateTime").filter(|v| v.is_i64()).and_then(Value::as_i64);
        at.is_some_and(|at| now - at <= MAX_AGE_S) && x.get("Latitude").is_some_and(Value::is_i64) && x.get("Longitude").is_some_and(Value::is_i64) && !truthy(x.get("GpsInvalid"))
    }).map(|x| {
        let mut m = Map::new();
        m.insert("city".into(), json!(cid));
        for (k, v) in x.as_object().unwrap() {
            if !personal(k) {
                m.insert(k.clone(), v.clone());
            }
        }
        Value::Object(m)
    }).collect();
    if cid == "bb" {
        if let Some(page) = portal(now).await {
            let plate = |x: &Value| crate::model::text_of(x.get("Licence").unwrap_or(&Value::Null));
            let on_trip: std::collections::HashMap<String, usize> = live.iter().enumerate().filter(|(_, x)| truthy(x.get("LineId"))).map(|(i, x)| (plate(x), i)).collect();
            for x in &page {
                if let Some(&i) = on_trip.get(&plate(x)) {
                    if truthy(x.get("Destination")) {
                        live[i]["Destination"] = x["Destination"].clone();
                    }
                }
            }
            let extra: Vec<Value> = page.into_iter().filter(|x| !on_trip.contains_key(&plate(x))).collect();
            let shown: std::collections::HashSet<String> = extra.iter().map(plate).collect();
            live.retain(|x| truthy(x.get("LineId")) || !shown.contains(&plate(x)));
            if !extra.is_empty() {
                out["portal"] = json!(extra.len());
            }
            live.extend(extra);
        }
    }
    out["total"] = json!(rows.len());
    out["live"] = json!(live.len());
    out["onTrip"] = json!(live.iter().filter(|x| truthy(x.get("LineId"))).count());
    out["counted"] = json!(live.iter().filter(|x| PASSENGERS.iter().any(|k| truthy(x.get(*k)))).count());
    (out, live)
}

/// GET fleet: {"at", "cities", "vehicles"}, asked for at most every 15 s; ?map: only the map's fields (fleet.snapshot).
pub async fn snapshot(full: bool) -> Value {
    static CACHE: OnceLock<tokio::sync::Mutex<Option<(Instant, Value)>>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().await;
    if cache.as_ref().is_none_or(|c| c.0.elapsed() > Duration::from_secs(15)) {
        let got = futures::future::join_all(CITIES.iter().map(city)).await;
        let snap = json!({"at": crate::community::now(), "cities": got.iter().map(|g| g.0.clone()).collect::<Vec<_>>(),
                          "vehicles": got.into_iter().flat_map(|g| g.1).collect::<Vec<_>>()});
        *cache = Some((Instant::now(), snap));
    }
    let snap = cache.as_ref().unwrap().1.clone();
    if full {
        return snap;
    }
    let mut s = snap;
    let vehicles: Vec<Value> = s["vehicles"].as_array().unwrap().iter().map(|v| MAP_FIELDS.iter().map(|k| (k.to_string(), v.get(*k).cloned().unwrap_or(Value::Null))).collect::<Map<String, Value>>().into()).collect();
    s["vehicles"] = json!(vehicles);
    s
}
