//! The timetable in use: built here (build.rs) at the start, again when the feed files change (a download, sadzv's
//! day) or a new day starts, and when a save asks for it; map edits are applied to the kept build and the timetable is
//! swapped in whole (timetable.load / rebuild_timetable / the editor's in-place apply_* calls).

use crate::build::Build;
use crate::model::Timetable;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock};

pub struct Built {
    pub build: Build,
    pub rail: HashMap<String, serde_json::Value>,
    day: chrono::NaiveDate,
}

pub struct Holder {
    built: Mutex<Option<Built>>,
    current: RwLock<Option<Arc<Timetable>>>,
    generation: std::sync::atomic::AtomicI64,
    /// counts the edits applied, so a rebuild that read the tables before one of them applies them again
    edits: std::sync::atomic::AtomicU64,
    wanted: std::sync::atomic::AtomicBool,
    on_install: Box<dyn Fn(Arc<Timetable>) + Send + Sync>,
}

static HOLDER: OnceLock<Holder> = OnceLock::new();

pub fn init(on_install: Box<dyn Fn(Arc<Timetable>) + Send + Sync>) -> &'static Holder {
    HOLDER.get_or_init(|| Holder {
        built: Mutex::new(None), current: RwLock::new(None), generation: 1.into(), edits: 0.into(), wanted: false.into(), on_install,
    })
}

pub fn holder() -> Option<&'static Holder> {
    HOLDER.get()
}

/// Ask for a rebuild from the files already here (an approved stop, a line, a moved stop): done in the background.
pub fn request_rebuild() {
    if let Some(h) = holder() {
        h.wanted.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

fn zones() -> serde_json::Value {
    static Z: OnceLock<serde_json::Value> = OnceLock::new();
    Z.get_or_init(|| crate::admin::open().map(|c| crate::build::fare_extras(&c).1).unwrap_or_default()).clone()
}

impl Holder {
    pub fn current(&self) -> Option<Arc<Timetable>> {
        self.current.read().unwrap().clone()
    }

    fn install(&self, b: &Built) -> Result<Arc<Timetable>, String> {
        let conn = crate::admin::open()?;
        let fares = crate::admin_writes::fares_load(&crate::admin_views::full_setting(&conn, "fares"));
        let generation = self.generation.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut t = Timetable::from_snapshot(b.build.snapshot(generation, &b.rail, fares, zones()))?;
        t.set_traces(crate::model::Traces::new(&b.build, &b.rail, Arc::new(b.build.map_info(&b.rail))));
        let t = Arc::new(t);
        *self.current.write().unwrap() = Some(t.clone());
        (self.on_install)(t.clone());
        give_back();
        Ok(t)
    }

    /// Everything built again from the files and the database (timetable.load).
    pub fn rebuild(&self) -> Result<Arc<Timetable>, String> {
        let started = std::time::Instant::now();
        let seen = self.edits.load(std::sync::atomic::Ordering::SeqCst);
        let conn = crate::admin::open()?;
        let day = crate::model::local_date(crate::community::now());
        let loaded = crate::build::load(&conn, day)?;
        let mut built = Built { build: loaded.build, rail: loaded.rail_traces, day };
        let mut slot = self.built.lock().unwrap();
        if self.edits.load(std::sync::atomic::Ordering::SeqCst) != seen {
            // an edit saved while this one was building: in again
            built.build.reload_edits(&conn)?;
            built.build.apply_stop_edits();
            built.build.apply_station_edits();
            built.build.apply_routes();
            built.build.link();
        }
        let t = self.install(&built)?;
        let failed: Vec<String> = built.build.feeds.iter().filter(|f| f.1.is_none()).map(|f| f.0.clone()).collect();
        let read = built.build.feeds.keys().filter(|f| !["sad-zvolen-as-city", "dpmbb"].contains(&f.as_str())).count();
        crate::downloads::log_build(&built.build.log, &t, read, &failed, started.elapsed().as_secs_f64());
        if let Err(e) = crate::downloads::record_build(&t, &built.build.feeds) {
            eprintln!("[emhub-rs] build not recorded: {e}");
        }
        *slot = Some(built);
        eprintln!("[emhub-rs] timetable {} built: {} stations, {} trips in {:.1} s", t.generation, t.names.len(), t.trips.len(), started.elapsed().as_secs_f64());
        Ok(t)
    }

    /// A map edit (hub.load_map_edits, then the in-place apply_* steps the change needs): the edits read again, `f`
    /// changes the build, and the timetable is swapped in. None: nothing built yet.
    pub fn edit<R>(&self, f: impl FnOnce(&mut Build) -> R) -> Result<Option<(R, Arc<Timetable>)>, String> {
        let conn = crate::admin::open()?;
        let mut slot = self.built.lock().unwrap();
        let Some(built) = slot.as_mut() else { return Ok(None) };
        self.edits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        built.build.reload_edits(&conn)?;
        let r = f(&mut built.build);
        let t = self.install(built)?;
        Ok(Some((r, t)))
    }

    /// A save that changed only road traces (snap, bulk snap, a drawn segment): the traces and the editor's info swapped
    /// into the timetable in use, in a fraction of a second, instead of a whole new timetable (2-3 s and ~1 GB each).
    pub fn edit_traces(&self, keys: &[String]) -> Result<Option<Arc<Timetable>>, String> {
        let conn = crate::admin::open()?;
        let mut slot = self.built.lock().unwrap();
        let Some(built) = slot.as_mut() else { return Ok(None) };
        let Some(t) = self.current() else { return Ok(None) };
        self.edits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        built.build.reload_traces(&conn, keys)?;
        let traces = t.traces().with(&built.build, &built.rail, keys);
        t.set_traces(traces);
        Ok(Some(t))
    }

    /// The edits as the build holds them (for tests and the editor's checks).
    pub fn with_build<R>(&self, f: impl FnOnce(&Build) -> R) -> Option<R> {
        self.built.lock().unwrap().as_ref().map(|b| f(&b.build))
    }
}

/// The memory a swap freed handed back to the system: glibc keeps it in its per-thread pools otherwise, and the
/// server grew by ~1 GB every few saves until the LXC ran out (2026-11-29).
fn give_back() {
    // SAFETY: malloc_trim only releases free heap memory; no pointers are touched.
    unsafe { libc::malloc_trim(0) };
}

/// What the feed folder holds (names, sizes, times): a new download or sadzv day shows here.
fn fingerprint() -> Vec<(String, u64, std::time::SystemTime)> {
    let mut out: Vec<_> = std::fs::read_dir(crate::build::gtfs_dir()).into_iter().flatten().filter_map(|e| e.ok()).filter_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        let wanted = name.ends_with(".zip") || (name.starts_with("sadzv-") && name.ends_with(".json")) || name == "dpmbb.json";
        let meta = e.metadata().ok()?;
        wanted.then(|| (name, meta.len(), meta.modified().unwrap_or(std::time::UNIX_EPOCH)))
    }).collect();
    out.sort();
    out
}

/// The builder: at the start, when the feed files change (checked every 20 s, built once they're quiet), a new day
/// (after 04:45, when the night's downloads are in) or when asked (request_rebuild).
pub async fn run(h: &'static Holder) {
    let mut seen: Option<Vec<_>> = None;
    loop {
        let now = fingerprint();
        let day = crate::model::local_date(crate::community::now());
        let local = crate::downloads::bratislava();
        let late = chrono::Timelike::hour(&local) * 60 + chrono::Timelike::minute(&local) >= 4 * 60 + 45;
        let old_day = h.built.lock().unwrap().as_ref().is_some_and(|b| b.day < day) && late;
        let asked = h.wanted.swap(false, std::sync::atomic::Ordering::SeqCst);
        if seen.as_ref() != Some(&now) || old_day || asked {
            if seen.is_some() && seen.as_ref() != Some(&now) {
                tokio::time::sleep(std::time::Duration::from_secs(20)).await; // a download still being written
                if fingerprint() != now {
                    continue;
                }
            }
            seen = Some(now);
            match tokio::task::spawn_blocking(move || h.rebuild()).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => eprintln!("[emhub-rs] timetable not built: {e}"),
                Err(e) => eprintln!("[emhub-rs] timetable builder: {e}"),
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(20)).await;
    }
}
