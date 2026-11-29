//! The Server page (hub.server_health): this process, the machine, the database, request times, recent errors, app
//! versions, and the database backups (backup_db, list_backups, the daily backup).

use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

#[derive(Default)]
struct State {
    /// "app: timetable/plan" -> [requests, total ms, slowest ms]
    timings: HashMap<String, (u64, f64, f64)>,
    errors: VecDeque<Value>,
    versions: HashMap<String, u64>,
}

fn state() -> &'static Mutex<State> {
    static S: OnceLock<Mutex<State>> = OnceLock::new();
    S.get_or_init(Default::default)
}

fn started() -> &'static std::time::SystemTime {
    static S: OnceLock<std::time::SystemTime> = OnceLock::new();
    S.get_or_init(std::time::SystemTime::now)
}

pub fn start() {
    let _ = started();
}

/// "app: timetable/plan", "admin: bugs/#": two parts of the route, numbers as # (hub.route_group).
fn route_group(path: &str) -> String {
    let parts: Vec<&str> = path.trim_matches('/').split('/').map(|p| if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) { "#" } else { p }).collect();
    let two = |from: usize| parts.iter().skip(from).take(2).cloned().collect::<Vec<_>>().join("/");
    match parts.as_slice() {
        ["api", "v1", ..] => format!("app: {}", two(2)),
        ["admin", "api", ..] => format!("admin: {}", two(2)),
        _ => "pages".into(),
    }
}

/// One request answered (not 401-499: unknown routes would grow the table; not live streams).
pub fn note(path: &str, status: u16, ms: f64, app_version: &str, stream: bool) {
    let mut s = state().lock().unwrap();
    if !stream && (status < 400 || status >= 500) {
        let t = s.timings.entry(route_group(path)).or_insert((0, 0.0, 0.0));
        t.0 += 1;
        t.1 += ms;
        t.2 = t.2.max(ms);
        let v: String = app_version.chars().take(40).collect();
        if !v.is_empty() && (s.versions.contains_key(&v) || s.versions.len() < 50) {
            *s.versions.entry(v).or_insert(0) += 1;
        }
    }
    if status >= 500 {
        s.errors.push_front(json!({"at": crate::community::now(), "where": path, "error": format!("HTTP {status}")}));
        s.errors.truncate(30);
    }
}

pub fn note_error(at: &str, error: &str) {
    let mut s = state().lock().unwrap();
    s.errors.push_front(json!({"at": crate::community::now(), "where": at, "error": error.chars().take(2000).collect::<String>()}));
    s.errors.truncate(30);
}

fn backup_dir() -> std::path::PathBuf {
    std::env::var("HUB_BACKUP_DIR").map(Into::into).unwrap_or_else(|_| std::path::Path::new(&crate::community::db_path()).with_file_name("backups"))
}

fn backups() -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(backup_dir()).into_iter().flatten().filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("hub-") && n.ends_with(".db"))).collect();
    v.sort();
    v
}

pub fn list_backups() -> Vec<Value> {
    backups().iter().rev().filter_map(|p| {
        let m = std::fs::metadata(p).ok()?;
        Some(json!({"name": p.file_name()?.to_str()?, "size": m.len(), "at": m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs()}))
    }).collect()
}

/// A consistent copy of the database (VACUUM INTO) in the backup folder; the newest 14 are kept.
pub fn backup_db() -> Result<String, String> {
    let dir = backup_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let name = format!("hub-{}.db", crate::downloads::bratislava().format("%Y-%m-%d-%H%M%S"));
    let conn = crate::admin::open()?;
    conn.execute("VACUUM INTO ?1", [dir.join(&name).to_string_lossy().into_owned()]).map_err(|e| e.to_string())?;
    let all = backups();
    for old in all.iter().take(all.len().saturating_sub(14)) {
        let _ = std::fs::remove_file(old);
    }
    Ok(name)
}

/// A backup once a day: the newest one's age looked at every hour.
pub async fn backup_worker() {
    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
    loop {
        let newest = backups().iter().filter_map(|p| std::fs::metadata(p).ok()?.modified().ok()).max();
        if newest.is_none_or(|n| n.elapsed().map_or(true, |e| e.as_secs_f64() > 23.5 * 3600.0)) {
            match tokio::task::spawn_blocking(backup_db).await {
                Ok(Ok(name)) => eprintln!("[emhub-rs] database backup {name}"),
                Ok(Err(e)) => note_error("daily backup", &e),
                Err(e) => note_error("daily backup", &e.to_string()),
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    }
}

fn disk(path: &std::path::Path) -> Option<(u64, u64)> {
    // df's POSIX output: blocks of 1024
    let out = std::process::Command::new("df").arg("-Pk").arg(path).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let f: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    Some((f.get(1)?.parse::<u64>().ok()? * 1024, f.get(3)?.parse::<u64>().ok()? * 1024))
}

/// GET server.
pub fn server_health(conn: &rusqlite::Connection) -> Result<Value, String> {
    let mut out = json!({"version": env!("CARGO_PKG_VERSION"), "started": started().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
                         "now": crate::community::now(), "mailQueue": crate::mail::queued()});
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            let n = || line.split_whitespace().nth(1).and_then(|x| x.parse::<u64>().ok()).unwrap_or(0);
            if line.starts_with("VmRSS:") {
                out["rss"] = json!(n() * 1024);
            }
            if line.starts_with("Threads:") {
                out["threads"] = json!(n());
            }
        }
    }
    if let Ok(mem) = std::fs::read_to_string("/proc/meminfo") {
        let get = |k: &str| mem.lines().find(|l| l.starts_with(k)).and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()).unwrap_or(0) * 1024;
        out["memTotal"] = json!(get("MemTotal:"));
        out["memAvailable"] = json!(get("MemAvailable:"));
    }
    if let Ok(load) = std::fs::read_to_string("/proc/loadavg") {
        out["load"] = json!(load.split_whitespace().take(3).filter_map(|x| x.parse::<f64>().ok()).collect::<Vec<_>>());
    }
    out["cpus"] = json!(std::thread::available_parallelism().map_or(1, |n| n.get()));
    let db = crate::community::db_path();
    if let Some((total, free)) = disk(std::path::Path::new(&db).parent().unwrap_or(std::path::Path::new("/"))) {
        out["disk"] = json!({"total": total, "free": free});
    }
    out["dbSize"] = json!(["", "-wal", "-shm"].iter().map(|e| std::fs::metadata(format!("{db}{e}")).map_or(0, |m| m.len())).sum::<u64>());
    let s = state().lock().unwrap();
    let mut routes: Vec<Value> = s.timings.iter().map(|(k, (c, t, m))| json!({"route": k, "count": c, "avgMs": (t / *c as f64).round(), "sendMs": 0, "maxMs": m.round()})).collect();
    routes.sort_by_key(|r| -(r["count"].as_u64().unwrap_or(0) as i64));
    out["routes"] = json!(routes);
    out["errors"] = json!(s.errors);
    let mut versions: Vec<Value> = s.versions.iter().map(|(k, v)| json!({"version": k, "requests": v})).collect();
    versions.sort_by_key(|r| -(r["requests"].as_u64().unwrap_or(0) as i64));
    out["appVersions"] = json!(versions);
    drop(s);
    out["reportedVersions"] = json!(crate::admin::rows(conn, "SELECT platform, app_version AS version, COUNT(*) AS reports, MAX(created_at) AS last FROM bugs
        WHERE created_at>=?1 AND app_version<>'' GROUP BY platform, app_version ORDER BY last DESC LIMIT 20", &[&(crate::community::now() - 90 * 86400)])?);
    out["backups"] = json!(list_backups());
    Ok(out)
}
