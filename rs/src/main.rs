//! emHUB 2 (Rust). The front server: it listens where emHUB always did (HUB_LISTEN, 0.0.0.0:8080), answers the
//! routes moved to Rust (HUB_RS_ROUTES) from the timetable Python builds (HUB_SNAPSHOT), and hands every other request
//! to the Python emHUB (HUB_BACKEND, 127.0.0.1:8081), WebSockets and event streams included.

mod admin;
mod admin_views;
mod admin_writes;
mod bugs;
mod build;
mod writes;
mod api;
mod community;
mod edits;
mod schema;
mod auth;
mod imap;
mod mailbox;
mod demo;
mod fleet;
mod health;
mod downloads;
mod extras;
mod fares;
mod live;
mod mail;
mod model;
mod p2p;
mod pages;
mod plan;
mod planapi;
mod proxy;
mod query;
mod sadzv;
mod shares;
mod text;
mod tt;
mod map;

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

#[tokio::main]
async fn main() {
    // emhub answer <snapshot> <queries>: each line "route<TAB>query string" answered as JSON, for comparing with Python
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--version") {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return;
    }
    // emhub mapanswer <queries>: the map editor's requests one after another on the timetable built from HUB_TEST_DB
    if args.len() == 3 && args[1] == "mapanswer" {
        let _ = community::DB_PATH.set(crate::community::db_path());
        if std::env::var("HUB_TEST_DB").is_err() {
            eprintln!("map saves are compared only on a copy: set HUB_TEST_DB");
            std::process::exit(2);
        }
        let holder = tt::init(Box::new(|_| {}));
        holder.rebuild().expect("timetable");
        for line in std::fs::read_to_string(&args[2]).expect("queries").lines() {
            let (route, q) = line.split_once('\t').unwrap_or((line, ""));
            let (q, at) = match q.split_once('\t') { Some((q, at)) => (q, at.parse().ok()), None => (q, None) };
            community::set_now(at);
            let out = match map::answer_line(route, &api::parse_query(Some(q))) {
                Ok((status, body)) => serde_json::json!([status, body]),
                Err(message) => serde_json::json!([400, {"error": message}]),
            };
            println!("{out}");
        }
        return;
    }
    // emhub edits <n>: n map saves' timetable swaps on HUB_TEST_DB's build, with time and memory after each
    if args.len() == 3 && args[1] == "edits" {
        if std::env::var("HUB_TEST_DB").is_err() {
            eprintln!("it changes traces: only on a copy, set HUB_TEST_DB");
            std::process::exit(2);
        }
        let _ = community::DB_PATH.set(crate::community::db_path());
        let holder = tt::init(Box::new(|_| {}));
        holder.rebuild().expect("timetable");
        let rss = || std::fs::read_to_string("/proc/self/statm").ok().and_then(|s| s.split(' ').nth(1)?.parse::<u64>().ok()).unwrap_or(0) * 4 / 1024;
        eprintln!("built: {} MB", rss());
        for i in 0..args[2].parse::<usize>().unwrap_or(10) {
            let t = std::time::Instant::now();
            let whole = i % 3 == 0;
            // on the blocking threads, as the server's saves run, with reads of the timetable beside them
            let readers: Vec<_> = (0..4).map(|_| tokio::task::spawn_blocking(move || { let t = holder.current().unwrap(); (0..50).map(|_| t.map().route_keys.len() + t.traces().segments.len()).sum::<usize>() })).collect();
            tokio::task::spawn_blocking(move || if whole { holder.edit(|_| ()).map(|_| ()) } else { { let keys: Vec<String> = holder.current().unwrap().traces().db.keys().take(30).cloned().collect(); holder.edit_traces(&keys).map(|_| ()) } }).await.unwrap().expect("edit");
            for r in readers { let _ = r.await; }
            eprintln!("edit {i} ({}): {:.2} s, {} MB", if whole { "whole" } else { "traces" }, t.elapsed().as_secs_f64(), rss());
        }
        // the quick swap against a whole rebuild, after a trace changed, one added, one deleted and a checkpoint added
        let conn = admin::open().expect("db");
        let t = holder.current().unwrap();
        let keys: Vec<String> = t.traces().db.keys().take(2).cloned().collect();
        conn.execute("UPDATE map_segments SET points='[[48.1,19.1],[48.2,19.2]]' WHERE segment=?1", [&keys[0]]).unwrap();
        conn.execute("DELETE FROM map_segments WHERE segment=?1", [&keys[1]]).unwrap();
        let added = format!("{}>{}", t.station_ids[0], t.station_ids[1]);
        conn.execute("INSERT OR REPLACE INTO map_segments(segment, points, source, updated_by, updated_at) VALUES (?1,'[[48.3,19.3],[48.4,19.4],[48.5,19.5]]','osrm','test',0)", [&added]).unwrap();
        conn.execute("INSERT OR REPLACE INTO map_vias(segment, points, updated_by, updated_at) VALUES (?1,'[[48.35,19.35]]','test',0)", [&added]).unwrap();
        let changed = vec![keys[0].clone(), keys[1].clone(), added];
        holder.edit_traces(&changed).expect("quick");
        let quick = holder.current().unwrap().traces();
        let whole = holder.edit(|_| ()).expect("whole").unwrap().1.traces();
        let same = quick.segments.len() == whole.segments.len() && quick.segments.iter().all(|(k, v)| whole.segments.get(k) == Some(v))
            && quick.ends == whole.ends && quick.vias == whole.vias
            && quick.db.iter().map(|(k, v)| (k.clone(), (**v).clone())).collect::<Vec<_>>() == whole.db.iter().map(|(k, v)| (k.clone(), (**v).clone())).collect::<Vec<_>>();
        eprintln!("quick swap equals a whole rebuild: {same} ({} traces, {} in the database)", whole.segments.len(), whole.db.len());
        return;
    }
    // emhub collect: sadzv's city day read once into HUB_GTFS_DIR (what the nightly refresh does; for a missed night)
    if args.len() == 2 && args[1] == "collect" {
        let _ = community::DB_PATH.set(crate::community::db_path());
        match downloads::collect(&build::gtfs_dir()).await {
            Ok(saved) => println!("city day read, saved: {saved}"),
            Err(e) => { eprintln!("city day not read: {e}"); std::process::exit(1) }
        }
        return;
    }
    // emhub build <out.json>: the timetable built here, written as Python's snapshot (for comparing)
    if args.len() == 3 && args[1] == "build" {
        let _ = community::DB_PATH.set(crate::community::db_path());
        if let Err(e) = build::command(&args[2]) {
            eprintln!("build failed: {e}");
            std::process::exit(1);
        }
        return;
    }
    if args.len() == 4 && args[1] == "answer" {
        let _ = community::DB_PATH.set(crate::community::db_path());
        let t = Arc::new(model::Timetable::load(&args[2]).expect("snapshot"));
        // HUB_TEST_LIVE: a folder with the live sources' answers (sadzv.json, fleet.json, page.txt) as Python got them
        let gps = std::env::var("HUB_TEST_LIVE").ok().map(|dir| {
            let read = |f: &str| std::fs::read_to_string(format!("{dir}/{f}")).ok();
            let raw = live::Raw {
                sadzv: read("sadzv.json").and_then(|x| serde_json::from_str(&x).ok()),
                fleet: read("fleet.json").and_then(|x| serde_json::from_str(&x).ok()),
                page: read("page.txt"),
            };
            live::merge(&raw, community::now() as f64)
        });
        // HUB_TEST_GPS: the buses themselves, as Python's dict (made-up ones, to compare the matching)
        let gps = match std::env::var("HUB_TEST_GPS") {
            Ok(file) => Some(live::gps_from_json(&serde_json::from_str(&std::fs::read_to_string(file).expect("gps file")).expect("gps json"))),
            Err(_) => gps,
        };
        let mut limits: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
        for line in std::fs::read_to_string(&args[3]).expect("queries").lines() {
            let (route, q) = line.split_once('\t').unwrap_or((line, ""));
            // an optional third field: the moment to answer at
            let (q, at) = match q.split_once('\t') { Some((q, at)) => (q, at.parse().ok()), None => (q, None) };
            community::set_now(at);
            if route.starts_with("post:") && std::env::var("HUB_TEST_DB").is_err() {
                eprintln!("writes are compared only on a copy: set HUB_TEST_DB");
                std::process::exit(2);
            }
            let query = api::parse_query(Some(q));
            let answer = match route {
                "community/delay" => api::community_query(&t, &query),
                "mail" => mail::answer(&query),
                r if r.starts_with("mailbox/") => Ok(mailbox::test(r, &query)),
                "openday" => {
                    let body = query.contains_key("post").then(|| query.get("body").cloned().unwrap_or_default().into_bytes());
                    demo::openday(query.get("lang").map(String::as_str).unwrap_or("sk"), body.as_deref(), query.contains_key("qr"), true)
                        .map(|(s, kind, text, to)| (s, serde_json::json!([kind, text, to])))
                }
                "fleet" => Ok((200, fleet::snapshot(query.get("map").is_none()).await)),
                "page" => match pages::public_page(query.get("path").map(String::as_str).unwrap_or("")) {
                    Some(Ok((kind, body))) => Ok((200, serde_json::json!([kind, body]))),
                    Some(Err(e)) => Err(e),
                    None => Ok((404, serde_json::json!({"error": "Not found"}))),
                },
                r if r.starts_with("admin/") || r.starts_with("post:admin/") => admin::answer(r, &query, Some(&t)),
                "post:submissions" => {
                    let raw = query.get("body").cloned().unwrap_or_default().into_bytes();
                    let ip = query.get("ip").cloned().unwrap_or_default();
                    let mut allow = |kind: &str, key: &str| {
                        let n = limits.entry(format!("{kind}|{key}")).or_insert(0);
                        *n += 1;
                        *n <= 20
                    };
                    writes::submission(Some(&t), &raw, &mut allow, &ip)
                }
                "post:bugs" => {
                    let raw = query.get("body").cloned().unwrap_or_default().into_bytes();
                    let ip = query.get("ip").cloned().unwrap_or_default();
                    let mut allow = |kind: &str, key: &str| {
                        let n = limits.entry(format!("{kind}|{key}")).or_insert(0);
                        *n += 1;
                        *n <= 10
                    };
                    bugs::submit(&raw, &mut allow, &ip).map(|(s, b, _)| (s, b))
                }
                "post:community/reports" | "post:community/crowd" => {
                    let raw = query.get("body").cloned().unwrap_or_default().into_bytes();
                    let ip = query.get("ip").cloned().unwrap_or_default();
                    let mut allow = |kind: &str, key: &str| {
                        let n = limits.entry(format!("{kind}|{key}")).or_insert(0);
                        *n += 1;
                        *n <= if kind == "report" { 1200 } else { 300 }
                    };
                    if route == "post:community/reports" { writes::report(&raw, &mut allow, &ip) } else { writes::crowd(&raw, &mut allow, &ip) }
                }
                "p2p/pack" | "p2p/boards" | "p2p/key" | "notices" | "fares" => api::public_query(&t, route, &query, gps.as_ref()),
                "plan" => planapi::plan_query(t.clone(), query).await,
                "sadzv" => {
                    let point = |k: &str| { let (a, b) = query[k].split_once(',').unwrap(); (a.parse().unwrap(), b.parse().unwrap()) };
                    let tn = t.clone();
                    let name_of = move |lat: f64, lon: f64| query::near(&tn, lat, lon, 120.0, 1, &query::Groups::old_apps()).first().and_then(|s| s["name"].as_str().map(str::to_string));
                    Ok((200, serde_json::Value::Array(sadzv::journeys(point("a"), point("b"), query["when"].parse().unwrap(), query["n"].parse().unwrap(), name_of).await)))
                }
                "odds" => community::transfer_odds(&query["a"], &query["b"], query["slack"].parse().unwrap_or(0))
                    .map(|o| (200, o.unwrap_or(serde_json::Value::Null))),
                "gps" => Ok((200, gps.as_ref().map_or(serde_json::Value::Null, live::gps_to_json))),
                _ => api::timetable_query(&t, route, &query, gps.as_ref()),
            };
            let out = match answer {
                Ok((status, body)) => serde_json::json!([status, body]),
                Err(message) => serde_json::json!([400, {"error": message}]),
            };
            println!("{out}");
        }
        return;
    }
    let listen = std::env::var("HUB_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".into());
    let backend = std::env::var("HUB_BACKEND").unwrap_or_else(|_| "127.0.0.1:8081".into());
    let hub = Arc::new(api::Hub::from_env(proxy::Backend::new(backend.clone())));
    let _ = community::DB_PATH.set(hub.db_path.clone());
    if let Err(e) = schema::init() {
        eprintln!("[emhub-rs] database not set up: {e}");
    }
    {
        let h = hub.clone();
        let holder = tt::init(Box::new(move |t| *h.timetable.write().unwrap() = Some(t)));
        tokio::spawn(tt::run(holder));
        health::start();
    }
    // Handover without a gap (deploy.sh): this process takes requests only once its timetable is built (at most 2 min),
    // on a port it shares with the one it replaces (SO_REUSEPORT); that one, stopped, finishes what it has.
    let started = std::time::Instant::now();
    while hub.timetable.read().unwrap().is_none() && started.elapsed() < Duration::from_secs(120) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tokio::spawn(downloads::refresher());
    tokio::spawn(health::backup_worker());
    tokio::spawn(community::rain_worker());
    tokio::spawn(mailbox::watch());
    let app = axum::Router::new().fallback(api::entry).with_state(hub.clone());
    let addr: SocketAddr = listen.parse().expect("listen address");
    let socket = if addr.is_ipv4() { tokio::net::TcpSocket::new_v4() } else { tokio::net::TcpSocket::new_v6() }.expect("socket");
    socket.set_reuseaddr(true).expect("reuseaddr");
    socket.set_reuseport(true).expect("reuseport");
    socket.bind(addr).expect("listen address");
    let listener = socket.listen(1024).expect("listen");
    println!("[emhub-rs] {} on {listen}, routes {:?}, the rest to {backend}", env!("CARGO_PKG_VERSION"), hub.routes);
    let stop = async {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal");
        term.recv().await;
        println!("[emhub-rs] stopping: no new connections, 30 s for the open ones (live sockets reconnect to the next)");
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(30)).await;
            std::process::exit(0);
        });
    };
    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(stop).await.expect("server");
}

