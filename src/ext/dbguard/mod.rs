//! dbguard: Forge's databases never fill the disk unseen (2026-11-12: one shared Postgres reached 206 GB, filled
//! the Windows drive under WSL and WSL stopped starting).
//!
//! Lines of defence, fastest first:
//! - Free space, every 15 s on its own thread, without a docker call (statvfs of Docker's data folder and, in WSL, of
//!   the Windows drives under the distro's and Docker Desktop's disks, C: always; each probe on a deadline). Under
//!   `minFreeCriticalGb`: Forge's containers stop at once and won't start (the `Containers` gate). Free space that
//!   can't be read, or no Windows drive seen in WSL, is a standing warning. Moved by more than 2 GB: a look.
//! - A look (measure, decide, act) on another thread: every 5 minutes while a Forge container runs, every 30 s while
//!   sizes or free space move by more than 2 GB or while Docker doesn't answer, at once when a container starts.
//!   Per database sizes (PostgreSQL, MySQL, MongoDB), the `forge-*` volumes. Rules in `decide.rs`: warnings past a
//!   line; a PostgreSQL database over its cap climbs a ladder (read-only -> sessions ended -> closed -> its container
//!   stopped) one stage per look that it still grows; a cap removed outside Forge comes back one stage up; the total
//!   is compared with its base when it crossed its cap (slow growth counts), and kinds with no read-only switch have
//!   a per-volume cap that ends in a stop. Nothing is ever deleted.
//! - `temp_file_limit` (per process): min(tempFileGb, free/4) / (1 + parallel workers), from `Containers::tune`.
//!   A superuser session can raise it for itself: the volume and the total catch that.
//! - Docker that doesn't answer (`docker ps` failed or a database couldn't be measured) three looks in a row: warning
//!   + `db.guard-blind`, `db.guard-sees` when it answers again. Every docker call has a deadline, clients inside the
//!   container are ended by `timeout --foreground -s KILL`, both threads restart after a panic (`db.guard-error`).
//!
//!   GET  /api/databases/sizes[?fresh=1]          per container, per database, volumes, free space, warnings
//!   GET  /api/databases/:kind/:db/tables          the 15 biggest tables of a PostgreSQL database
//!   GET  /api/databases/limits                    the limits
//!   PUT  /api/databases/limits                    change them (numbers in GB; `databases: {"postgres/x": {capGb}}`)
//!   POST /api/databases/:kind/:db/writable {capGb?}   lift a read-only (Forge's, or on a database Forge made)
//!   POST /api/databases/:kind/:db/readonly             make it read-only now
//!   POST /api/databases/:kind/:db/open-again           open a database Forge closed (it stays read-only)
//!   POST /api/databases/:kind/start-again              the person made room: a container Forge stopped may start
//!   (all POSTs and PUT are the window's only: refused over keyless HTTP, no MCP tool; `fresh=1` from anything but
//!   the window gets at most one new look per 20 s)
//!
//! MCP `database_sizes` (read-only). Events, one per crossing, subject = the warning's id (phone alerts read them):
//! `db.size-warning`, `db.capped`, `db.sessions-ended`, `db.closed`, `db.stopped`, `db.uncapped`, `db.opened`,
//! `db.disk-low`, `db.disk-critical`, `db.disk-unknown`, `db.guard-blind`, `db.guard-sees`, `db.guard-error`.
//! Settings: `dbLimits`, `dbCapped` (Forge's caps), `dbCapState` ({id: {base, stage, pending, lifting}}), `dbClosed`,
//! `dbBaselines`, `dbStopped` ({container: {id, text}}), `dbSeen`, `dbTotalState`, `dbVolumes`.

pub mod decide;
pub mod measure;

use super::Routed;
use crate::disk as os;
use crate::containers::{Cli, Real, split_kind};
use crate::engine::Engine;
use crate::mcp::{arg, s, tool};
use crate::store::Store;
use decide::{Action, Capped, Db, Free, GB, Limits, Past, STOPPED, SeenDb, TotalState, Vol};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::{Duration, Instant};
use tiny_http::Method;

pub const SETTING: &str = "dbLimits";
/// Databases Forge made read-only (`kind/db`): only these (and databases Forge made) are made writable again.
pub const CAPPED: &str = "dbCapped";
/// Per Forge cap: size at its last ladder step, the stage, and an intent not yet seen in place.
pub const CAP_STATE: &str = "dbCapState";
/// Databases Forge closed (`ALLOW_CONNECTIONS false`).
pub const CLOSED: &str = "dbClosed";
/// Size at first sight of databases already over their cap (see `decide::grace_line`).
pub const BASELINES: &str = "dbBaselines";
/// Containers Forge stopped for growth: they don't start until the person raises the limit or says they made room.
pub const STOPPED_SET: &str = "dbStopped";
/// Every database and container Forge has measured (grace once per database, ever).
pub const SEEN: &str = "dbSeen";
/// The total's base while over the total cap.
pub const TOTAL: &str = "dbTotalState";
/// Volume bases while over the per-volume cap.
pub const VOLUMES: &str = "dbVolumes";
/// Looks while nothing moves.
const SLOW: Duration = Duration::from_secs(300);
/// Looks while sizes or free space move by more than [`MOVED`] between looks, or while Docker doesn't answer.
const FAST: Duration = Duration::from_secs(30);
const MOVED: u64 = 2 * GB;
/// The free-space check.
const DISK_EVERY: Duration = Duration::from_secs(15);
/// A window asking within this long of the last measurement gets that one; anything else asking for a fresh one
/// gets at most one per this long.
const FRESH_MS: u64 = 20_000;
/// Looks in a row that couldn't see before the guard says it is blind.
pub const BLIND_AFTER: u32 = 3;

/// A lock a panic elsewhere never poisons for good.
fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One measurement.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub at: u64,
    /// Every existing Forge container (key, running).
    pub containers: Vec<(String, bool)>,
    pub dbs: Vec<Db>,
    pub volumes: Vec<(String, u64)>,
    pub free: Option<Free>,
    /// Containers whose databases were measured this look.
    pub measured: Vec<String>,
    /// What couldn't be measured, in words.
    pub errors: Vec<String>,
    /// `docker ps` answered (false: nothing is known about what runs, which is not "nothing runs").
    pub ps_ok: bool,
    /// Running database containers whose databases couldn't be measured.
    pub unmeasured: Vec<String>,
}

/// The container key of a `forge-*` volume (`forge-postgres-16` -> `postgres@16`).
pub fn key_of_volume(v: &str) -> String {
    let k = v.trim_start_matches("forge-").replacen('-', "@", 1);
    if crate::containers::key(&k).is_ok() { k } else { v.trim_start_matches("forge-").to_string() }
}

impl Snapshot {
    /// Volumes with their container, marked when they count toward the total (a measured container's).
    pub fn vols(&self) -> Vec<Vol> {
        self.volumes
            .iter()
            .map(|(n, b)| {
                let key = key_of_volume(n);
                Vol { counts: self.measured.contains(&key), running: self.containers.iter().any(|(k, r)| *r && *k == key), name: n.clone(), key, bytes: *b }
            })
            .collect()
    }
    pub fn total(&self) -> u64 {
        decide::container_totals(&self.dbs, &self.vols(), &self.measured).values().sum()
    }
    /// This look couldn't see everything it should have.
    pub fn failed(&self) -> bool {
        !self.ps_ok || !self.unmeasured.is_empty()
    }
}

/// What the free-space check saw.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FreeLook {
    pub free: Option<Free>,
    pub wsl: bool,
    /// In WSL: at least one Windows drive under the disks could be read.
    pub windows_seen: bool,
}

#[derive(Default)]
struct Guard {
    last: Mutex<Snapshot>,
    /// Raised warnings of the last look by what they are about (`db:postgres/x`, `total`, `vol:…`, `disk-low`).
    active: Mutex<BTreeMap<String, Warning>>,
    /// Raised by the free-space check and the start gate (`disk-critical`, `disk-unknown`, `windows-unseen`,
    /// `start-unknown`).
    disk_warns: Mutex<BTreeMap<String, Warning>>,
    critical: AtomicBool,
    /// Free space when `temp_file_limit` was last sized.
    tuned_free: Mutex<Option<u64>>,
    /// A Forge container was seen running at the last look that could tell (one started before this engine, or by
    /// hand). Left as it was when Docker didn't answer.
    known_running: AtomicBool,
    background: AtomicBool,
    /// One measurement (and one window change) at a time.
    busy: Mutex<()>,
    /// Looks in a row that couldn't see.
    blind: AtomicU32,
    /// The free-space check asks for a look.
    wake: AtomicBool,
    /// The last fresh look asked for by something other than the window.
    last_fresh: Mutex<Option<Instant>>,
    /// The free-space check's last reading.
    last_free: Mutex<Option<(Instant, FreeLook)>>,
}

fn guard(e: &Engine) -> Arc<Guard> {
    static ALL: OnceLock<Mutex<HashMap<PathBuf, Arc<Guard>>>> = OnceLock::new();
    lk(ALL.get_or_init(Default::default)).entry(e.data.clone()).or_default().clone()
}

fn now() -> u64 {
    crate::logs::now_ms()
}

pub fn limits(store: &Store) -> Limits {
    Limits::from_setting(store.setting(SETTING).as_ref())
}

// settings ------------------------------------------------------------------------------------------------------------------

fn str_list(store: &Store, key: &str) -> Vec<String> {
    store.setting(key).and_then(|v| v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())).unwrap_or_default()
}

fn set_in_list(store: &Store, key: &str, id: &str, on: bool) {
    let mut l = str_list(store, key);
    let had = l.iter().any(|x| x == id);
    if had == on {
        return;
    }
    l.retain(|x| x != id);
    if on {
        l.push(id.to_string());
    }
    let _ = store.set_setting(key, &json!(l));
}

fn capped_list(store: &Store) -> Vec<String> {
    str_list(store, CAPPED)
}

fn closed_list(store: &Store) -> Vec<String> {
    str_list(store, CLOSED)
}

fn set_closed(store: &Store, id: &str, on: bool) {
    set_in_list(store, CLOSED, id, on);
}

fn cap_states(store: &Store) -> BTreeMap<String, Capped> {
    store
        .setting(CAP_STATE)
        .and_then(|v| {
            v.as_object().map(|o| {
                o.iter()
                    .map(|(k, x)| {
                        let b = |f: &str| x[f].as_bool().unwrap_or(false);
                        (k.clone(), Capped { base: x["base"].as_u64().unwrap_or(0), stage: x["stage"].as_u64().unwrap_or(0).min(u64::from(STOPPED)) as u8, pending: b("pending"), lifting: b("lifting") })
                    })
                    .collect()
            })
        })
        .unwrap_or_default()
}

fn set_cap_state(store: &Store, id: &str, st: Option<Capped>) {
    let mut m = cap_states(store);
    match st {
        Some(c) => {
            m.insert(id.to_string(), c);
        }
        None if m.contains_key(id) => {
            m.remove(id);
        }
        None => return,
    }
    let v: serde_json::Map<String, Value> = m.into_iter().map(|(k, c)| (k, json!({"base": c.base, "stage": c.stage, "pending": c.pending, "lifting": c.lifting}))).collect();
    let _ = store.set_setting(CAP_STATE, &Value::Object(v));
}

fn update_cap_state(store: &Store, id: &str, f: impl FnOnce(&mut Capped)) {
    let mut c = cap_states(store).get(id).copied().unwrap_or_default();
    f(&mut c);
    set_cap_state(store, id, Some(c));
}

/// Forge's caps with their ladder state (a cap from before the ladder existed starts at size 0, stage 0: its first
/// look sets the base).
fn capped_map(store: &Store) -> BTreeMap<String, Capped> {
    let st = cap_states(store);
    capped_list(store).into_iter().map(|id| (id.clone(), st.get(&id).copied().unwrap_or_default())).collect()
}

/// On: one of Forge's caps. Off: not any more (its state and its "closed by Forge" go with it).
fn set_capped(store: &Store, id: &str, on: bool) {
    set_in_list(store, CAPPED, id, on);
    if !on {
        set_cap_state(store, id, None);
        set_closed(store, id, false);
    }
}

fn stopped_map(store: &Store) -> serde_json::Map<String, Value> {
    store.setting(STOPPED_SET).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn set_stopped(store: &Store, kind: &str, v: Option<Value>) {
    let mut m = stopped_map(store);
    match v {
        Some(x) => {
            m.insert(kind.to_string(), x);
        }
        None if m.contains_key(kind) => {
            m.remove(kind);
        }
        None => return,
    }
    let _ = store.set_setting(STOPPED_SET, &Value::Object(m));
}

/// Databases first seen already over their cap: their size then (`kind/db` -> bytes).
pub fn baselines(store: &Store) -> BTreeMap<String, u64> {
    store.setting(BASELINES).and_then(|v| v.as_object().map(|o| o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_u64()?))).collect())).unwrap_or_default()
}

fn set_baseline(store: &Store, id: &str, bytes: Option<u64>) {
    let mut m = baselines(store);
    let had = m.contains_key(id);
    match bytes {
        Some(b) => {
            m.insert(id.to_string(), b);
        }
        None if had => {
            m.remove(id);
        }
        None => return,
    }
    let _ = store.set_setting(BASELINES, &json!(m));
}

/// `dbSeen`: `{containers: [key], dbs: {"postgres/x": {oid, bytes}}}`.
fn seen(store: &Store) -> (BTreeSet<String>, BTreeMap<String, SeenDb>) {
    let v = store.setting(SEEN).unwrap_or(Value::Null);
    let c = v["containers"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let d = v["dbs"]
        .as_object()
        .map(|o| o.iter().map(|(k, x)| (k.clone(), SeenDb { oid: x["oid"].as_u64().and_then(|o| u32::try_from(o).ok()), bytes: x["bytes"].as_u64().unwrap_or(0) })).collect())
        .unwrap_or_default();
    (c, d)
}

fn set_seen(store: &Store, c: &BTreeSet<String>, d: &BTreeMap<String, SeenDb>) {
    let dbs: serde_json::Map<String, Value> = d.iter().map(|(k, s)| (k.clone(), json!({"oid": s.oid, "bytes": s.bytes}))).collect();
    let _ = store.set_setting(SEEN, &json!({"containers": c, "dbs": dbs}));
}

fn total_state(store: &Store) -> Option<TotalState> {
    let v = store.setting(TOTAL).filter(|v| v.is_object())?;
    let map = |f: &str| -> BTreeMap<String, u64> { v[f].as_object().map(|o| o.iter().filter_map(|(k, x)| Some((k.clone(), x.as_u64()?))).collect()).unwrap_or_default() };
    Some(TotalState { base: v["base"].as_u64()?, sig: v["sig"].as_str().unwrap_or("").to_string(), per: map("per"), dbs: map("dbs") })
}

fn set_total(store: &Store, t: Option<&TotalState>) {
    let v = t.map(|t| json!({"base": t.base, "sig": t.sig, "per": t.per, "dbs": t.dbs})).unwrap_or(Value::Null);
    if store.setting(TOTAL).unwrap_or(Value::Null) != v {
        let _ = store.set_setting(TOTAL, &v);
    }
}

fn vol_bases(store: &Store) -> BTreeMap<String, u64> {
    store.setting(VOLUMES).and_then(|v| v.as_object().map(|o| o.iter().filter_map(|(k, x)| Some((k.clone(), x.as_u64()?))).collect())).unwrap_or_default()
}

fn set_vol_base(store: &Store, name: &str, bytes: Option<u64>) {
    let mut m = vol_bases(store);
    let before = m.get(name).copied();
    match bytes {
        Some(b) => m.insert(name.to_string(), b),
        None => m.remove(name),
    };
    if before != bytes {
        let _ = store.set_setting(VOLUMES, &json!(m));
    }
}

// free space ---------------------------------------------------------------------------------------------------------------

/// Where Docker keeps its data, as far as this computer's file system can see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DockerData {
    /// A folder here (Docker Engine on Linux / in this WSL distro).
    Local(PathBuf),
    /// Not on this file system (Docker Desktop's own virtual disk, or a path this distro doesn't have): why, in words.
    Elsewhere(String),
    /// Docker didn't answer (yet).
    Unknown,
}

/// `docker info --format '{{.DockerRootDir}}|{{.OperatingSystem}}'`, told apart.
pub fn parse_docker_info(out: &str, exists: &dyn Fn(&Path) -> bool) -> DockerData {
    let (dir, os_name) = out.trim().split_once('|').unwrap_or((out.trim(), ""));
    if dir.is_empty() {
        return DockerData::Unknown;
    }
    if os_name.contains("Docker Desktop") {
        return DockerData::Elsewhere("Docker Desktop keeps its data in its own disk".into());
    }
    let p = PathBuf::from(dir);
    if exists(&p) { DockerData::Local(p) } else { DockerData::Elsewhere(format!("Docker's data folder ({dir}) isn't on this computer's file system")) }
}

/// [`DockerData`] as last known: never waits for Docker. `docker info` is asked on its own thread (every 10 minutes,
/// or until it answers), under no lock anything else needs.
fn docker_data() -> DockerData {
    static KNOWN: RwLock<Option<(Instant, DockerData)>> = RwLock::new(None);
    static ASKING: AtomicBool = AtomicBool::new(false);
    let cur = KNOWN.read().unwrap_or_else(|e| e.into_inner()).clone();
    let stale = cur.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_secs(600));
    if stale && !cfg!(test) && !ASKING.swap(true, Ordering::SeqCst) {
        std::thread::spawn(|| {
            if let Ok(o) = Real.docker(&["info", "--format", "{{.DockerRootDir}}|{{.OperatingSystem}}"], measure::QUICK) {
                let d = parse_docker_info(&o, &|p| p.exists());
                if d != DockerData::Unknown {
                    *KNOWN.write().unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), d));
                }
            }
            ASKING.store(false, Ordering::SeqCst);
        });
    }
    cur.map(|x| x.1).unwrap_or(DockerData::Unknown)
}

/// Runs `f` on its own thread and waits at most `d` for it. A probe that doesn't answer is abandoned (its thread
/// left to finish whenever it does) and reads as "can't see"; while one with the same `key` is still stuck, no
/// second one is started (None at once), so a hung mount never piles up threads.
pub fn within<T: Send + 'static>(key: &str, d: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    static BUSY: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    if !lk(&BUSY).insert(key.to_string()) {
        return None;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let k = key.to_string();
    std::thread::spawn(move || {
        let r = f();
        lk(&BUSY).remove(&k);
        let _ = tx.send(r);
    });
    rx.recv_timeout(d).ok()
}

/// The fullest of the drives that matter.
pub fn tightest(drives: Vec<os::Drive>) -> Option<Free> {
    drives.into_iter().min_by_key(|d| d.free).map(|d| Free { label: d.label, bytes: d.free })
}

/// The drives that matter, read through `probe` (statvfs; no docker call): Docker's data folder when it is here,
/// else the home drive (Docker Desktop keeps its disk under the home folder on macOS and Windows); in WSL also the
/// Windows drives under this distro's and Docker Desktop's disks, and C: (`hosts`).
pub fn free_look_with(data: &DockerData, wsl: bool, hosts: &[PathBuf], home: &Path, probe: &dyn Fn(&Path) -> Option<os::Drive>) -> FreeLook {
    let mut c = vec![];
    match data {
        DockerData::Local(p) => c.extend(probe(p)),
        // In WSL Docker Desktop's disk is on a Windows drive (in `hosts`); elsewhere it is under the home folder.
        DockerData::Elsewhere(_) | DockerData::Unknown if !wsl => c.extend(probe(home)),
        _ => {}
    }
    let mut windows_seen = false;
    if wsl {
        for h in hosts {
            if let Some(d) = probe(h) {
                windows_seen = true;
                c.push(d);
            }
        }
    }
    FreeLook { free: tightest(c), wsl, windows_seen }
}

#[cfg(test)]
pub fn free_space_with(data: &DockerData, wsl: bool, hosts: &[PathBuf], home: &Path, probe: &dyn Fn(&Path) -> Option<os::Drive>) -> Option<Free> {
    free_look_with(data, wsl, hosts, home, probe).free
}

/// This computer's [`FreeLook`]: every probe on a deadline (a hung 9p `/mnt/c` can't hold the guard).
pub fn free_look() -> FreeLook {
    let wsl = os::in_wsl();
    let hosts = if wsl { within("wsl-host-drives", Duration::from_secs(8), os::wsl_host_drives).unwrap_or_default() } else { vec![] };
    let probe = |p: &Path| {
        let q = p.to_path_buf();
        within(&format!("statvfs:{}", p.display()), Duration::from_secs(5), move || os::free_at(&q)).flatten()
    };
    free_look_with(&docker_data(), wsl, &hosts, &crate::platform::home(), &probe)
}

pub fn free_space() -> Option<Free> {
    free_look().free
}

/// What `Containers::ensure` asks before starting a container: refused while the disk is nearly full, or while
/// Forge stopped that container for a database that kept growing.
pub fn start_check(store: &Store, key: &str, free: Option<Free>) -> Result<(), String> {
    if let Some(x) = stopped_map(store).get(key) {
        return Err(format!("{} To start it anyway, raise the limit in Databases > Limits, or choose \"I made room\" there.", x["text"].as_str().unwrap_or("Forge stopped this container for a database that kept growing.")));
    }
    let lim = limits(store);
    match free {
        Some(f) if f.bytes < lim.min_free_critical => Err(decide::critical_text(&f, &lim)),
        _ => Ok(()),
    }
}

// measuring and acting -----------------------------------------------------------------------------------------------------

fn projects(e: &Engine) -> Vec<(String, String)> {
    e.store.projects().into_iter().map(|p| (p.id, p.name)).collect()
}

/// One look at everything: one `ps`, one query per running database container, and `system df` beside them on its
/// own deadline (it never holds up the database queries). A `ps` that failed is said so (`ps_ok` false).
pub fn measure(e: &Engine, cli: &dyn Cli, free: Option<Free>) -> Snapshot {
    let mut snap = Snapshot { at: now(), free, ..Default::default() };
    let st = match e.containers.status_checked(cli) {
        Ok(st) => st,
        Err(x) => {
            snap.errors.push(format!("Docker didn't list its containers: {x}"));
            return snap;
        }
    };
    snap.ps_ok = true;
    snap.containers = st.iter().filter(|c| c.running || c.kind.contains('@')).map(|c| (c.kind.clone(), c.running)).collect();
    let ps = projects(e);
    let running: Vec<String> = snap.containers.iter().filter(|(k, r)| *r && measure::measured(k)).map(|(k, _)| k.clone()).collect();
    let (vols, per) = std::thread::scope(|s| {
        let v = s.spawn(|| measure::volumes(cli));
        let per: Vec<(String, Result<Vec<Db>, String>)> = running.iter().map(|k| (k.clone(), measure::databases(cli, k, &ps))).collect();
        (v.join().unwrap_or_else(|_| Err("failed".into())), per)
    });
    for (k, r) in per {
        match r {
            Ok(d) => {
                snap.measured.push(k);
                snap.dbs.extend(d);
            }
            Err(x) => {
                snap.errors.push(format!("{k}: {x}"));
                snap.unmeasured.push(k);
            }
        }
    }
    match vols {
        Ok(v) => snap.volumes = v,
        Err(x) => snap.errors.push(format!("volume sizes: {x}")),
    }
    // Containers that exist but are stopped still hold their volume: list them too.
    for (v, _) in &snap.volumes {
        let key = key_of_volume(v);
        if crate::containers::kind(&key).is_some() && !snap.containers.iter().any(|(k, _)| crate::containers::name_of(k) == *v) {
            snap.containers.push((key, false));
        }
    }
    snap
}

/// An active warning: unique per episode (`id`), shown once in the window and in `database_sizes`.
#[derive(Clone, Debug, PartialEq)]
pub struct Warning {
    pub id: String,
    pub kind: &'static str,
    pub text: String,
}

fn warning(id: &str, text: &str) -> Warning {
    let kind = if id.starts_with("disk") || id.starts_with("windows") || id.starts_with("start-unknown") { "disk" } else { "database" };
    Warning { id: format!("{id}:{}", now()), kind, text: text.to_string() }
}

/// Watch-only: `FORGE_STORAGE_GUARD=observe` in the engine's environment. The guard measures and warns but never
/// changes a database or stops a container. For a second engine on the same Docker as the real one (a sandbox engine
/// in development sees the real containers, and must not act on them); the real engine never sets it.
pub(crate) fn observe_only() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("FORGE_STORAGE_GUARD").is_ok_and(|v| v.trim().eq_ignore_ascii_case("observe")))
}

/// What a watch-only guard does with a look's decisions: every step that would change something becomes its warning.
fn watch_only(acts: Vec<Action>) -> Vec<Action> {
    let said = |text: String| format!("{text} Watch-only: this Forge is not acting on it.");
    acts.into_iter()
        .map(|a| match a {
            Action::Cap { kind, name, text, .. } | Action::EndSessions { kind, name, text, .. } | Action::Close { kind, name, text, .. } => {
                Action::Warn { id: format!("db:{kind}/{name}"), text: said(text) }
            }
            Action::StopContainer { id, text, .. } => Action::Warn { id, text: said(text) },
            Action::StopAll { text } => Action::Warn { id: "disk-critical".into(), text: said(text) },
            other => other,
        })
        .collect()
}

/// Stops every running Forge container (the disk is nearly full). One `db.disk-critical` per crossing. Returns the
/// ones that really stopped.
fn stop_all(e: &Engine, cli: &dyn Cli, keys: &[String], text: &str) -> Vec<String> {
    if observe_only() {
        return vec![];
    }
    let g = guard(e);
    let done: Vec<String> = keys.iter().filter(|k| e.containers.stop_with(cli, k).is_ok()).cloned().collect();
    if !g.critical.swap(true, Ordering::SeqCst) {
        e.store.add_event("db.disk-critical", None, Some("disk-critical"), text);
    }
    lk(&g.disk_warns).entry("disk-critical".into()).or_insert_with(|| warning("disk-critical", text)).text = text.to_string();
    done
}

/// Carries out what `decide` said: caps, ladder steps, stops, warnings (events once per crossing). `kept`: this look
/// couldn't see everything, so warnings raised before stay. Returns the snapshot as it is after them.
pub fn apply(e: &Engine, cli: &dyn Cli, mut snap: Snapshot, acts: Vec<Action>, kept: bool) -> Snapshot {
    let g = guard(e);
    let ps = projects(e);
    let pid = |kind: &str, db: &str| measure::owner(kind, db, &ps).map(|p| p.0);
    let mut stop_text: Option<String> = None;
    let mut warns: Vec<(String, String)> = vec![];
    // Ids that already got their event this look (no second History line from their warning).
    let mut told: Vec<String> = vec![];
    let mut total_stop_failed = false;
    for a in acts {
        match a {
            Action::Cap { kind, name, oid, bytes, stage, text } => {
                let id = format!("{kind}/{name}");
                // The intent first: a change that lands while this call times out (or the engine stops before it is
                // recorded) is read back as Forge's cap at the next look.
                set_capped(&e.store, &id, true);
                set_cap_state(&e.store, &id, Some(Capped { base: bytes, stage, pending: true, lifting: false }));
                set_baseline(&e.store, &id, None);
                match measure::set_read_only(cli, &kind, oid, true) {
                    Ok(()) => {
                        update_cap_state(&e.store, &id, |c| c.pending = false);
                        if let Some(d) = snap.dbs.iter_mut().find(|d| d.kind == kind && d.oid == Some(oid)) {
                            d.read_only = true;
                        }
                        told.push(format!("db:{id}"));
                        e.store.add_event("db.capped", pid(&kind, &name).as_deref(), Some(&format!("db:{id}")), &text);
                    }
                    Err(x) => snap.errors.push(format!("{name} couldn't be made read-only (Forge tries again at the next look): {x}")),
                }
            }
            Action::Adopt { id, bytes } => {
                set_capped(&e.store, &id, true);
                set_cap_state(&e.store, &id, Some(Capped { base: bytes, stage: decide::CAPPED, pending: false, lifting: false }));
                set_baseline(&e.store, &id, None);
            }
            Action::EndSessions { kind, name, oid, bytes, text } => {
                let id = format!("{kind}/{name}");
                match measure::end_sessions(cli, &kind, oid) {
                    Ok(()) => {
                        update_cap_state(&e.store, &id, |c| {
                            c.base = bytes;
                            c.stage = decide::ENDED;
                        });
                        told.push(format!("db:{id}"));
                        e.store.add_event("db.sessions-ended", pid(&kind, &name).as_deref(), Some(&format!("db:{id}")), &text);
                    }
                    Err(x) => snap.errors.push(format!("{name}'s sessions couldn't be ended (Forge tries again at the next look): {x}")),
                }
            }
            Action::Close { kind, name, oid, bytes, stage, text } => {
                let id = format!("{kind}/{name}");
                set_closed(&e.store, &id, true);
                match measure::set_connections(cli, &kind, oid, false) {
                    Ok(()) => {
                        update_cap_state(&e.store, &id, |c| {
                            c.base = bytes;
                            c.stage = stage;
                        });
                        if let Some(d) = snap.dbs.iter_mut().find(|d| d.kind == kind && d.oid == Some(oid)) {
                            d.closed = true;
                        }
                        told.push(format!("db:{id}"));
                        e.store.add_event("db.closed", pid(&kind, &name).as_deref(), Some(&format!("db:{id}")), &text);
                    }
                    Err(x) => snap.errors.push(format!("{name} couldn't be closed (Forge tries again at the next look): {x}")),
                }
            }
            Action::StopContainer { kind, id, text, dbs } => match e.containers.stop_with(cli, &kind) {
                Ok(()) => {
                    set_stopped(&e.store, &kind, Some(json!({"id": id, "text": text, "at": now()})));
                    for c in snap.containers.iter_mut().filter(|c| c.0 == kind) {
                        c.1 = false;
                    }
                    for (d, b) in dbs {
                        update_cap_state(&e.store, &d, |c| {
                            c.base = b;
                            c.stage = STOPPED;
                        });
                    }
                    told.push(id.clone());
                    e.store.add_event("db.stopped", None, Some(&id), &text);
                }
                Err(x) => {
                    total_stop_failed |= id == "total";
                    snap.errors.push(format!("{kind} couldn't be stopped: {x}"));
                    warns.push((format!("stop:{kind}"), format!("Forge tried to stop {} because it kept growing, but Docker didn't stop it ({x}). Forge tries again at the next look.", decide::label(&kind))));
                }
            },
            Action::Confirm { id } => update_cap_state(&e.store, &id, |c| {
                c.pending = false;
                c.lifting = false;
            }),
            Action::Lifted { id } => {
                set_capped(&e.store, &id, false);
                told.push(format!("db:{id}"));
                let (k, d) = id.split_once('/').unwrap_or((&id, ""));
                e.store.add_event("db.uncapped", pid(k, d).as_deref(), Some(&format!("db:{id}")), &format!("{d} can be written to again."));
            }
            Action::TotalBase(t) => {
                if !(total_stop_failed && t.is_some()) {
                    set_total(&e.store, t.as_ref());
                }
            }
            Action::VolBase { name, bytes } => set_vol_base(&e.store, &name, bytes),
            Action::StopAll { text } => stop_text = Some(text),
            Action::Warn { id, text } => warns.push((id, text)),
            Action::Baseline { id, bytes } => set_baseline(&e.store, &id, Some(bytes)),
        }
    }
    match &stop_text {
        Some(text) => {
            let keys: Vec<String> = snap.containers.iter().filter(|c| c.1).map(|c| c.0.clone()).collect();
            let done = stop_all(e, cli, &keys, text);
            for c in snap.containers.iter_mut().filter(|c| done.contains(&c.0)) {
                c.1 = false;
            }
        }
        None => g.critical.store(false, Ordering::SeqCst),
    }
    {
        let mut active = lk(&g.active);
        let mut next = if kept { active.clone() } else { BTreeMap::new() };
        for (id, text) in warns {
            let w = match active.remove(&id) {
                Some(mut w) => {
                    w.text = text;
                    w
                }
                None => {
                    // New: one event per crossing (History's one line; phone alerts read these kinds).
                    let (kind, db) = id.strip_prefix("db:").and_then(|x| x.split_once('/')).map(|(k, d)| (k.to_string(), d.to_string())).unwrap_or_default();
                    match id.as_str() {
                        "disk-critical" | "guard-blind" => {}
                        _ if id.starts_with("stop:") => {}
                        "disk-low" => {
                            e.store.add_event("db.disk-low", None, Some("disk-low"), &text);
                        }
                        _ if told.contains(&id) => {}
                        _ => {
                            e.store.add_event("db.size-warning", pid(&kind, &db).as_deref(), Some(&id), &text);
                        }
                    }
                    warning(&id, &text)
                }
            };
            next.insert(id, w);
        }
        *active = next;
    }
    // What is gone: caps and baselines of databases no longer there. What is new: remembered for good (`dbSeen`).
    let lim = limits(&e.store);
    let here = |id: &str| {
        let (k, d) = id.split_once('/').unwrap_or((id, ""));
        (snap.measured.iter().any(|m| m == k), snap.dbs.iter().find(|x| x.kind == k && x.name == d))
    };
    for id in capped_list(&e.store) {
        if let (true, None) = here(&id) {
            set_capped(&e.store, &id, false);
        }
    }
    for id in baselines(&e.store).into_keys() {
        match here(&id) {
            (true, None) => set_baseline(&e.store, &id, None),
            (true, Some(d)) if d.holds() || d.bytes < lim.cap_of(&id) => set_baseline(&e.store, &id, None),
            _ => {}
        }
    }
    let (mut sc, mut sd) = seen(&e.store);
    let before = (sc.clone(), sd.clone());
    sc.extend(snap.measured.iter().cloned());
    sd.retain(|id, _| !matches!(here(id), (true, None)));
    for d in &snap.dbs {
        if !sd.get(&d.id()).is_some_and(|s| s.oid == d.oid) {
            sd.insert(d.id(), SeenDb { oid: d.oid, bytes: d.bytes });
        }
    }
    if before != (sc.clone(), sd.clone()) {
        set_seen(&e.store, &sc, &sd);
    }
    snap
}

fn past(e: &Engine) -> Past {
    let g = guard(e);
    let mut capped = capped_map(&e.store);
    // A cap from before the ladder: its size at the last look is its base.
    let last = lk(&g.last);
    for (id, c) in capped.iter_mut().filter(|(_, c)| c.base == 0) {
        if let Some(d) = last.dbs.iter().find(|d| d.id() == *id) {
            c.base = d.bytes;
        }
    }
    drop(last);
    let (seen_containers, seen) = seen(&e.store);
    Past {
        seen,
        seen_containers,
        baselines: baselines(&e.store),
        capped,
        closed: closed_list(&e.store).into_iter().collect(),
        total: total_state(&e.store),
        vols: vol_bases(&e.store),
    }
}

/// Measure, decide, act (one at a time).
fn tick_with(e: &Engine, cli: &dyn Cli, free: Option<Free>) -> Snapshot {
    let g = guard(e);
    let _one = lk(&g.busy);
    look(e, cli, free)
}

/// [`tick_with`] for a caller that holds `busy`.
fn look(e: &Engine, cli: &dyn Cli, free: Option<Free>) -> Snapshot {
    let g = guard(e);
    let snap = measure(e, cli, free);
    let failed = snap.failed();
    let blind = if failed {
        g.blind.fetch_add(1, Ordering::SeqCst) + 1
    } else {
        if g.blind.swap(0, Ordering::SeqCst) >= BLIND_AFTER {
            e.store.add_event("db.guard-sees", None, Some("guard-blind"), "Docker answers again: Forge measures its databases again.");
        }
        0
    };
    let blind_text = format!(
        "Forge can't measure its databases: Docker didn't answer for the last {blind} looks ({}). Until it does, Forge can't stop a database before it fills the disk; it tries again every 30 s.",
        snap.errors.first().map(String::as_str).unwrap_or("no answer")
    );
    if blind == BLIND_AFTER {
        e.store.add_event("db.guard-blind", None, Some("guard-blind"), &blind_text);
    }
    let lim = limits(&e.store);
    let mut p = past(e);
    // Caps from before the ladder, first seen now: this look's size is their base.
    for (id, c) in p.capped.iter_mut().filter(|(_, c)| c.base == 0) {
        if let Some(d) = snap.dbs.iter().find(|d| d.id() == *id) {
            c.base = d.bytes;
            set_cap_state(&e.store, id, Some(*c));
        }
    }
    // Nothing is known about what runs when `ps` failed: no rule acts on that.
    let mut acts = if snap.ps_ok { decide::decide(&snap.dbs, &snap.vols(), &snap.measured, &lim, snap.free.as_ref(), &p) } else { vec![] };
    if failed {
        // A partial look never moves (or drops) the total's base.
        acts.retain(|a| !matches!(a, Action::TotalBase(_)));
    }
    if blind >= BLIND_AFTER {
        acts.push(Action::Warn { id: "guard-blind".into(), text: blind_text });
    }
    let acts = if observe_only() { watch_only(acts) } else { acts };
    let snap = apply(e, cli, snap, acts, failed);
    if snap.ps_ok {
        g.known_running.store(snap.containers.iter().any(|c| c.1), Ordering::Relaxed);
    }
    retune_if_free_fell(e, cli, &snap);
    *lk(&g.last) = snap.clone();
    snap
}

/// `temp_file_limit` follows free space: sized again when free space fell by more than 5 GB or a fifth since.
fn retune_if_free_fell(e: &Engine, cli: &dyn Cli, snap: &Snapshot) {
    if observe_only() {
        return;
    }
    let Some(free) = snap.free.as_ref().map(|f| f.bytes) else { return };
    let g = guard(e);
    let mut t = lk(&g.tuned_free);
    let fell = t.is_some_and(|was| was > free && was - free > (5 * GB).max(was / 5));
    if t.is_none() {
        *t = Some(free);
    }
    if !fell {
        return;
    }
    *t = Some(free);
    drop(t);
    for k in snap.measured.iter().filter(|k| split_kind(k).0 == "postgres") {
        let _ = e.containers.tune_with(cli, k, Some(free));
    }
}

fn tick(e: &Engine) -> Snapshot {
    let free = free_space();
    tick_with(e, e.containers.cli(), free)
}

/// When the next look is due after this one: 30 s while the total or free space moved by more than 2 GB since the
/// look before (and a database container runs), or while Docker doesn't answer; else 5 minutes.
pub fn next_look(before: &Snapshot, after: &Snapshot) -> Duration {
    let moved = |a: u64, b: u64| a.abs_diff(b) > MOVED;
    let free_moved = match (&before.free, &after.free) {
        (Some(a), Some(b)) => moved(a.bytes, b.bytes),
        _ => false,
    };
    if after.failed() || (!after.measured.is_empty() && (moved(before.total(), after.total()) || free_moved)) { FAST } else { SLOW }
}

/// The 15-second check, on its own thread: free space only (statvfs on deadlines, no docker call unless it has to
/// stop something). Under the critical line, Forge's containers stop at once. Free space that can't be read, and in
/// WSL no Windows drive seen, are standing warnings. Returns whether free space moved by more than 2 GB since the
/// last look (time for one).
fn disk_check(e: &Engine, cli: &dyn Cli, fl: &FreeLook) -> bool {
    let g = guard(e);
    let lim = limits(&e.store);
    *lk(&g.last_free) = Some((Instant::now(), fl.clone()));
    let mut want: Vec<(&str, String)> = vec![];
    let mut critical = false;
    match &fl.free {
        None => want.push(("disk-unknown", "Forge can't read how much space is free where its databases write, so it can't stop them before the disk fills. It checks again every 15 s.".into())),
        Some(f) if f.bytes < lim.min_free_critical => {
            critical = true;
            let mut keys: BTreeSet<String> = e.containers.live().into_iter().collect();
            keys.extend(lk(&g.last).containers.iter().filter(|c| c.1).map(|c| c.0.clone()));
            let keys: Vec<String> = keys.into_iter().collect();
            // Already stopped and nothing new running: no docker call.
            if !keys.is_empty() || !g.critical.load(Ordering::SeqCst) {
                let done = stop_all(e, cli, &keys, &decide::critical_text(f, &lim));
                for c in lk(&g.last).containers.iter_mut().filter(|c| done.contains(&c.0)) {
                    c.1 = false;
                }
            }
        }
        _ => {}
    }
    if fl.wsl && !fl.windows_seen {
        want.push((
            "windows-unseen",
            "Forge can't see the Windows drive's free space (the drive under WSL's own disk), so it can't stop its databases before that drive fills, which stops WSL. Check that /mnt/c is mounted (automount in /etc/wsl.conf) and that Windows interop is on.".into(),
        ));
    }
    {
        let mut dw = lk(&g.disk_warns);
        let mut next = BTreeMap::new();
        if fl.free.is_none()
            && let Some(w) = dw.remove("start-unknown")
        {
            next.insert("start-unknown".to_string(), w);
        }
        if critical && let Some(w) = dw.remove("disk-critical") {
            next.insert("disk-critical".to_string(), w);
        }
        for (id, text) in want {
            let w = match dw.remove(id) {
                Some(mut w) => {
                    w.text = text;
                    w
                }
                None => {
                    e.store.add_event("db.disk-unknown", None, Some(id), &text);
                    warning(id, &text)
                }
            };
            next.insert(id.to_string(), w);
        }
        *dw = next;
    }
    let Some(f) = &fl.free else { return false };
    lk(&g.last).free.as_ref().is_some_and(|was| was.bytes.abs_diff(f.bytes) > MOVED)
}

// views ----------------------------------------------------------------------------------------------------------------------

pub fn view(e: &Engine, snap: &Snapshot) -> Value {
    let lim = limits(&e.store);
    let capped = capped_list(&e.store);
    let states = cap_states(&e.store);
    let closed = closed_list(&e.store);
    let base = baselines(&e.store);
    let stopped = stopped_map(&e.store);
    let ps = projects(e);
    let g = guard(e);
    let containers: Vec<Value> = snap
        .containers
        .iter()
        .map(|(k, running)| {
            let dbs: Vec<Value> = snap
                .dbs
                .iter()
                .filter(|d| d.kind == *k)
                .map(|d| {
                    let id = d.id();
                    let owner = measure::owner(&d.kind, &d.name, &ps);
                    json!({
                        "id": id, "name": d.name, "bytes": d.bytes,
                        "projectId": owner.as_ref().map(|o| &o.0), "project": owner.as_ref().map(|o| &o.1), "forge": owner.is_some(),
                        "readOnly": d.holds(), "readOnlySet": d.read_only, "overridden": d.overridden,
                        "cappedByForge": capped.contains(&id), "canCap": d.cappable(),
                        "closed": d.closed, "closedByForge": closed.contains(&id),
                        "stage": states.get(&id).filter(|_| capped.contains(&id)).map(|c| c.stage),
                        "graceUntilBytes": base.get(&id).map(|b| decide::grace_line(*b)),
                        "warnBytes": lim.warn_of(&id), "capBytes": lim.cap_of(&id),
                    })
                })
                .collect();
            json!({
                "kind": k, "label": decide::label(k), "running": running,
                "stoppedBecause": stopped.get(k).and_then(|x| x["text"].as_str()),
                "volumeBytes": snap.volumes.iter().find(|v| v.0 == crate::containers::name_of(k)).map(|v| v.1),
                "totalBytes": snap.dbs.iter().filter(|d| d.kind == *k).map(|d| d.bytes).sum::<u64>(),
                "databases": dbs,
            })
        })
        .collect();
    let fl = lk(&g.last_free).clone().map(|x| x.1);
    let mut warnings: BTreeMap<String, Warning> = lk(&g.disk_warns).clone();
    warnings.extend(lk(&g.active).clone());
    json!({
        "at": snap.at,
        "containers": containers,
        "volumes": snap.vols().iter().map(|v| json!({"name": v.name, "kind": v.key, "bytes": v.bytes, "countsToTotal": v.counts, "capBytes": (split_kind(&v.key).0 != "postgres").then_some(lim.per_volume_cap)})).collect::<Vec<_>>(),
        "totalBytes": snap.total(),
        "free": snap.free.as_ref().map(|f| json!({"label": f.label, "bytes": f.bytes})),
        "freeKnown": fl.as_ref().map(|f| f.free.is_some()),
        "windowsDriveSeen": fl.as_ref().filter(|f| f.wsl).map(|f| f.windows_seen),
        "dockerData": match docker_data_cached() { Some(DockerData::Elsewhere(why)) => json!(why), _ => Value::Null },
        "critical": g.critical.load(Ordering::Relaxed),
        "blind": g.blind.load(Ordering::Relaxed) >= BLIND_AFTER,
        "warnings": warnings.values().map(|w| json!({"id": w.id, "kind": w.kind, "text": w.text})).collect::<Vec<_>>(),
        "errors": snap.errors,
        "limits": lim.view(),
    })
}

/// [`docker_data`] (never waits for Docker); none in tests.
fn docker_data_cached() -> Option<DockerData> {
    if cfg!(test) { None } else { Some(docker_data()) }
}

/// The latest measurement, measuring again when it's older than a moment (or `fresh`). A look already running is
/// waited for and its result returned, never repeated. Anything but the window gets at most one fresh look per
/// 20 s (else the last one), so polling can't starve the background look.
fn current(e: &Engine, fresh: bool) -> Snapshot {
    let g = guard(e);
    let last = lk(&g.last).clone();
    // Tests never reach the real Docker from here (that would measure, and act on, real containers).
    if cfg!(test) || (!fresh && last.at != 0 && now().saturating_sub(last.at) < FRESH_MS) {
        return last;
    }
    if crate::containers::engine().is_none() {
        return Snapshot { at: now(), free: free_space(), ..Default::default() };
    }
    if fresh && !fresh_allowed(&mut lk(&g.last_fresh), Instant::now(), crate::api::is_window_request(), last.at != 0) {
        return last;
    }
    let one = match g.busy.try_lock() {
        Ok(one) => one,
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => {
            // A look is running: its result is as fresh as a new one.
            drop(lk(&g.busy));
            return lk(&g.last).clone();
        }
    };
    let s = look(e, e.containers.cli(), free_space());
    drop(one);
    s
}

/// A fresh look for this caller now? The window always; anything else at most one per 20 s once there is a last
/// look to give instead (`last_fresh` is when the last one was allowed).
pub fn fresh_allowed(last_fresh: &mut Option<Instant>, at: Instant, window: bool, have_last: bool) -> bool {
    if window || !have_last {
        return true;
    }
    if last_fresh.is_some_and(|t| at.saturating_duration_since(t) < Duration::from_millis(FRESH_MS)) {
        return false;
    }
    *last_fresh = Some(at);
    true
}

fn seg_decode(s: &str) -> String {
    crate::containers::percent_decode(s)
}

/// A container Forge stopped, or one that isn't running: a change to one of its databases can't be made now (409,
/// with what to do).
fn running_or_409(e: &Engine, key: &str, snap: &Snapshot) -> Result<(), (u16, String)> {
    let l = decide::label(key);
    if let Some(x) = stopped_map(&e.store).get(key) {
        return Err((409, format!("{l} is stopped: {} Choose \"Start again\" in Databases (or raise the limit), start it, then try this again.", x["text"].as_str().unwrap_or("Forge stopped it."))));
    }
    if snap.containers.iter().any(|(k, r)| k == key && !r) {
        return Err((409, format!("{l} isn't running. Start it (open a project that uses it), then try this again.")));
    }
    Ok(())
}

/// A docker error that says the container isn't running: 409 with what to do; anything else 500.
fn change_failed(key: &str, x: String) -> (u16, String) {
    let l = x.to_ascii_lowercase();
    if l.contains("is not running") || l.contains("no such container") || l.contains("not running") {
        (409, format!("{} isn't running. Start it (open a project that uses it), then try this again.", decide::label(key)))
    } else {
        (500, x)
    }
}

/// Lift a read-only: one Forge's limit set, or any on a database Forge made for a project. Never when the rules
/// would cap it again at once.
fn writable(e: &Engine, cli: &dyn Cli, kind: &str, db: &str, b: &Value) -> Result<Value, (u16, String)> {
    let (_, key) = crate::containers::key(kind).map_err(|x| (400, x))?;
    let id = format!("{key}/{db}");
    let g = guard(e);
    let _one = lk(&g.busy);
    let snap = lk(&g.last).clone();
    running_or_409(e, &key, &snap)?;
    let Some(d) = snap.dbs.iter().find(|d| d.kind == key && d.name == db).cloned() else {
        return Err((404, format!("{db} isn't a database Forge has measured in {key} (is the container running?)")));
    };
    let forge_cap = capped_list(&e.store).contains(&id);
    if !forge_cap && !d.read_only {
        return Ok(json!({"ok": true, "already": true}));
    }
    if !forge_cap && measure::owner(&key, db, &projects(e)).is_none() {
        return Err((409, format!("{db} was made read-only outside Forge and isn't a database Forge made, so Forge leaves it as it is.")));
    }
    if d.closed {
        return Err((409, format!("{db} is closed: choose \"Open again\" first, then allow writes.")));
    }
    if let Some(c) = b.get("capGb").filter(|v| !v.is_null()) {
        let s = decide::patch(e.store.setting(SETTING).as_ref(), &json!({"databases": {id.clone(): {"capGb": c}}})).map_err(|x| (400, x))?;
        e.store.set_setting(SETTING, &s).map_err(|x| (500, x))?;
    }
    let lim = limits(&e.store);
    // Would the rules cap it again right away?
    let mut dbs = snap.dbs.clone();
    for x in dbs.iter_mut().filter(|x| x.kind == key && x.name == db) {
        x.read_only = false;
        x.overridden = false;
    }
    let all = Past { seen: dbs.iter().map(|d| (d.id(), SeenDb { oid: d.oid, bytes: d.bytes })).collect(), seen_containers: snap.measured.iter().cloned().collect(), ..Default::default() };
    let again = decide::decide(&dbs, &snap.vols(), &snap.measured, &lim, None, &all).into_iter().any(|a| matches!(&a, Action::Cap { kind, name, .. } if *kind == key && name == db));
    if again {
        let why = if d.bytes >= lim.cap_of(&id) {
            format!("{db} holds {}, over its limit of {}: give it a higher limit to allow writes again.", decide::gb(d.bytes), decide::gb(lim.cap_of(&id)))
        } else {
            format!("Forge's databases together are over their limit of {}: raise that limit or make room first.", decide::gb(lim.total_cap))
        };
        return Err((400, why));
    }
    let oid = d.oid.ok_or((400, "only PostgreSQL databases are made read-only".to_string()))?;
    // The intent first: a lift that lands while this call times out is read back at the next look.
    if forge_cap {
        update_cap_state(&e.store, &id, |c| c.lifting = true);
    }
    measure::set_read_only(cli, &key, oid, false).map_err(|x| change_failed(&key, x))?;
    set_capped(&e.store, &id, false);
    let ps = projects(e);
    e.store.add_event("db.uncapped", measure::owner(&key, db, &ps).map(|p| p.0).as_deref(), Some(&format!("db:{id}")), &format!("{db} can be written to again (its limit is now {}).", decide::gb(lim.cap_of(&id))));
    for x in lk(&g.last).dbs.iter_mut().filter(|x| x.kind == key && x.name == db) {
        x.read_only = false;
    }
    lk(&g.active).remove(&format!("db:{id}"));
    Ok(json!({"ok": true}))
}

/// Make a PostgreSQL database read-only now ("when you choose"). Never the maintenance database, never MySQL /
/// MongoDB, and a database a person made read-only stays theirs (not adopted as Forge's cap).
fn read_only_now(e: &Engine, cli: &dyn Cli, kind: &str, db: &str) -> Result<Value, (u16, String)> {
    let (_, key) = crate::containers::key(kind).map_err(|x| (400, x))?;
    let id = format!("{key}/{db}");
    let g = guard(e);
    let _one = lk(&g.busy);
    let snap = lk(&g.last).clone();
    running_or_409(e, &key, &snap)?;
    let Some(d) = snap.dbs.iter().find(|d| d.kind == key && d.name == db).cloned() else {
        return Err((404, format!("{db} isn't a database Forge has measured in {key} (is the container running?)")));
    };
    if !d.cappable() {
        return Err((400, format!("Forge doesn't make {db} read-only (only PostgreSQL databases, and never PostgreSQL's own `postgres` database).")));
    }
    if d.holds() && !capped_list(&e.store).contains(&id) {
        return Err((409, format!("{db} is already read-only (set outside Forge): Forge leaves it as it is.")));
    }
    set_capped(&e.store, &id, true);
    set_cap_state(&e.store, &id, Some(Capped { base: d.bytes, stage: decide::CAPPED, pending: true, lifting: false }));
    set_baseline(&e.store, &id, None);
    measure::set_read_only(cli, &key, d.oid.unwrap_or(0), true).map_err(|x| change_failed(&key, x))?;
    update_cap_state(&e.store, &id, |c| c.pending = false);
    for x in lk(&g.last).dbs.iter_mut().filter(|x| x.kind == key && x.name == db) {
        x.read_only = true;
    }
    let ps = projects(e);
    e.store.add_event("db.capped", measure::owner(&key, db, &ps).map(|p| p.0).as_deref(), Some(&format!("db:{id}")), &format!("{db} was made read-only from the Forge window. Nothing was deleted."));
    Ok(json!({"ok": true}))
}

/// Open a database Forge closed (or one Forge made that is closed). It stays read-only if it was; its ladder starts
/// again from its size now.
fn open_again(e: &Engine, cli: &dyn Cli, kind: &str, db: &str) -> Result<Value, (u16, String)> {
    let (_, key) = crate::containers::key(kind).map_err(|x| (400, x))?;
    let id = format!("{key}/{db}");
    let g = guard(e);
    let _one = lk(&g.busy);
    let snap = lk(&g.last).clone();
    running_or_409(e, &key, &snap)?;
    let Some(d) = snap.dbs.iter().find(|d| d.kind == key && d.name == db).cloned() else {
        return Err((404, format!("{db} isn't a database Forge has measured in {key} (is the container running?)")));
    };
    let ours = closed_list(&e.store).contains(&id) || capped_list(&e.store).contains(&id) || measure::owner(&key, db, &projects(e)).is_some();
    if !d.closed {
        set_closed(&e.store, &id, false);
        return Ok(json!({"ok": true, "already": true}));
    }
    if !ours {
        return Err((409, format!("{db} was closed outside Forge, so Forge leaves it as it is.")));
    }
    let oid = d.oid.ok_or((400, "only PostgreSQL databases are closed".to_string()))?;
    // The intent first: not Forge's close any more, and its ladder starts again from its size now.
    set_closed(&e.store, &id, false);
    if capped_list(&e.store).contains(&id) {
        update_cap_state(&e.store, &id, |c| {
            c.base = d.bytes;
            c.stage = decide::CAPPED;
        });
    }
    measure::set_connections(cli, &key, oid, true).map_err(|x| change_failed(&key, x))?;
    for x in lk(&g.last).dbs.iter_mut().filter(|x| x.kind == key && x.name == db) {
        x.closed = false;
    }
    let ps = projects(e);
    let still = if d.read_only { " It is still read-only: allow writes again with a higher limit if it needs them." } else { "" };
    e.store.add_event("db.opened", measure::owner(&key, db, &ps).map(|p| p.0).as_deref(), Some(&format!("db:{id}")), &format!("{db} was opened again from the Forge window.{still}"));
    Ok(json!({"ok": true, "readOnly": d.read_only}))
}

/// What a container Forge stopped needs to start and stay up: the ladder that stopped it starts again from the
/// sizes now (the databases it named back to read-only, the total's or the volume's base forgotten / reset).
fn reset_after_stop(e: &Engine, key: &str, why: &str) {
    let snap = lk(&guard(e).last).clone();
    if why == "total" {
        set_total(&e.store, None);
    } else if let Some(v) = why.strip_prefix("vol:") {
        set_vol_base(&e.store, v, snap.volumes.iter().find(|x| x.0 == v).map(|x| x.1));
    }
    for (id, c) in capped_map(&e.store) {
        if id.split_once('/').map(|x| x.0) == Some(key) && c.stage >= decide::CLOSED {
            let bytes = snap.dbs.iter().find(|d| d.id() == id).map(|d| d.bytes).unwrap_or(c.base);
            update_cap_state(&e.store, &id, |c| {
                c.base = bytes;
                c.stage = decide::CAPPED;
            });
        }
    }
}

fn start_again(e: &Engine, kind: &str) -> Result<Value, (u16, String)> {
    let g = guard(e);
    let _one = lk(&g.busy);
    if let Some(x) = stopped_map(&e.store).get(kind).cloned() {
        reset_after_stop(e, kind, x["id"].as_str().unwrap_or(""));
    }
    set_stopped(&e.store, kind, None);
    Ok(json!({"ok": true}))
}

/// The server's own databases: never deleted from the Databases page.
fn system_db(base: &str, db: &str) -> bool {
    match base {
        "postgres" => matches!(db, "postgres" | "template0" | "template1"),
        "mysql" => matches!(db, "mysql" | "information_schema" | "performance_schema" | "sys"),
        "mongo" => matches!(db, "admin" | "local" | "config"),
        _ => false,
    }
}

/// `DELETE /api/databases/<kind>/<db>` with `confirm` (the name typed): deletes a database for good. A Forge
/// project's database goes the way disconnecting it does (its connections and their env vars removed, its database
/// and user dropped, the project stopped first); one Forge didn't make is dropped on its own.
fn delete_db(e: &Engine, cli: &dyn Cli, kind: &str, db: &str, confirm: Option<&str>) -> Result<Value, (u16, String)> {
    let (_, key) = crate::containers::key(kind).map_err(|x| (400, x))?;
    let base = split_kind(&key).0.to_string();
    if confirm.map(str::trim) != Some(db) {
        return Err((400, format!("Type {db} to delete it.")));
    }
    if !matches!(base.as_str(), "postgres" | "mysql" | "mongo") {
        return Err((400, format!("Forge deletes PostgreSQL, MySQL and MongoDB databases here, not {base}.")));
    }
    if system_db(&base, db) {
        return Err((400, format!("{db} is the database server's own: Forge never deletes it.")));
    }
    let id = format!("{key}/{db}");
    let snap = lk(&guard(e).last).clone();
    running_or_409(e, &key, &snap)?;
    if !snap.dbs.iter().any(|d| d.kind == key && d.name == db) {
        return Err((404, format!("{db} isn't a database Forge has measured in {key} (is the container running?)")));
    }
    let ps = projects(e);
    let owner = measure::owner(&key, db, &ps);
    if let Some((pid, name)) = &owner {
        // Its app would lose the database under it: stopped first.
        let running: Vec<String> = e.store.services(Some(pid)).into_iter().filter(|s| e.sup.status(pid, &s.name).is_some_and(|st| matches!(st.state, crate::supervisor::State::Running | crate::supervisor::State::Starting))).map(|s| s.name).collect();
        if !running.is_empty() {
            e.stop(pid, None).map_err(|x| (409, format!("Couldn't stop {name} first: {x}")))?;
        }
        let rs: Vec<_> = e.store.resources(Some(pid)).into_iter().filter(|r| split_kind(&r.kind).0 == base).collect();
        for r in &rs {
            for edge in e.store.edges(None).into_iter().filter(|x| x.resource_id == r.id) {
                e.disconnect(&edge.id, false).map_err(|x| (500, format!("Couldn't disconnect {db}: {x}")))?;
            }
        }
        e.containers.deprovision(&key, pid).map_err(|x| change_failed(&key, x))?;
        for r in &rs {
            let _ = e.store.delete_resource(&r.id);
        }
    } else {
        let name = crate::containers::name_of(&key);
        let r = match base.as_str() {
            "postgres" => cli.exec_stdin(&name, "psql -q -U postgres", &format!("DROP DATABASE IF EXISTS \"{}\" WITH (FORCE);\n", db.replace('"', "\"\""))),
            "mysql" => cli.exec_stdin(&name, crate::containers::MYSQL_ROOT, &format!("DROP DATABASE IF EXISTS `{}`;\n", db.replace('`', "``"))),
            _ => cli.exec_stdin(&name, crate::containers::MONGO_ROOT, &crate::containers::mongo_root_js(&format!("db.getSiblingDB({}).dropDatabase();\n", json!(db)))),
        };
        r.map_err(|x| change_failed(&key, x))?;
    }
    forget(e, &key, db);
    {
        let g = guard(e);
        lk(&g.last).dbs.retain(|x| !(x.kind == key && x.name == db));
    }
    e.store.add_event("db.deleted", owner.as_ref().map(|p| p.0.as_str()), Some(&format!("db:{id}")), &format!("{db} was deleted from the Forge window"));
    e.bump();
    Ok(json!({"ok": true, "deleted": db, "project": owner.map(|p| p.1)}))
}

/// A database emptied and made again (dbbrowse's "Start over"): Forge forgets that it capped or closed it, its
/// first-sight baseline and its size warning. (Dropping a PostgreSQL database drops its settings with it.)
pub fn forget(e: &Engine, kind: &str, db: &str) {
    let id = format!("{kind}/{db}");
    let g = guard(e);
    let _one = lk(&g.busy);
    set_capped(&e.store, &id, false);
    set_baseline(&e.store, &id, None);
    for x in lk(&g.last).dbs.iter_mut().filter(|x| x.kind == kind && x.name == db) {
        x.read_only = false;
        x.closed = false;
    }
    if lk(&g.active).remove(&format!("db:{id}")).is_some() {
    }
}

/// Limits and caps are the person's: only the Forge window (with its key) may change them, never a program over
/// keyless HTTP or an agent over MCP.
fn window_only() -> Result<(), (u16, String)> {
    if crate::api::is_window_request() { Ok(()) } else { Err((403, "Only the person can do this, from the Forge window.".into())) }
}

/// Any cap raised: per database (default or an override), the total or the per-volume one.
fn raised(before: &Limits, after: &Limits) -> bool {
    after.per_db_cap > before.per_db_cap || after.total_cap > before.total_cap || after.per_volume_cap > before.per_volume_cap || after.overrides.iter().any(|(id, o)| o.cap.is_some_and(|c| c > before.cap_of(id)))
}

fn put_limits(e: &Engine, b: &Value) -> Result<Value, (u16, String)> {
    let g = guard(e);
    let _one = lk(&g.busy);
    let before = limits(&e.store);
    let s = decide::patch(e.store.setting(SETTING).as_ref(), b).map_err(|x| (400, x))?;
    e.store.set_setting(SETTING, &s).map_err(|x| (500, x))?;
    let l = limits(&e.store);
    // A raised limit is what lets a container Forge stopped for growth start again (and stay up).
    if raised(&before, &l) {
        for (k, x) in stopped_map(&e.store) {
            reset_after_stop(e, &k, x["id"].as_str().unwrap_or(""));
        }
        let _ = e.store.set_setting(STOPPED_SET, &json!({}));
    }
    // A database back under its cap: its ladder starts again from its size now.
    let snap = lk(&g.last).clone();
    for (id, c) in capped_map(&e.store) {
        if let Some(d) = snap.dbs.iter().find(|d| d.id() == id)
            && d.bytes < l.cap_of(&id)
            && (c.stage != decide::CAPPED || c.base != d.bytes)
        {
            update_cap_state(&e.store, &id, |c| {
                c.base = d.bytes;
                c.stage = decide::CAPPED;
            });
        }
    }
    // (Never in tests: that would reach a real container.)
    if l.temp_file_gb != before.temp_file_gb && !cfg!(test) {
        e.containers.retune();
        let free = snap.free.as_ref().map(|f| f.bytes);
        for k in snap.measured.iter().filter(|k| split_kind(k).0 == "postgres") {
            let _ = e.containers.tune_with(e.containers.cli(), k, free);
        }
    }
    Ok(l.view())
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    if matches!((m, seg), (Method::Put, ["api", "databases", "limits"]) | (Method::Post, ["api", "databases", _, _, "writable" | "readonly" | "open-again"]) | (Method::Post, ["api", "databases", _, "start-again"])
            | (Method::Delete, ["api", "databases", _, _]))
        && let Err(x) = window_only()
    {
        return Some(Err(x));
    }
    Some(match (m, seg) {
        (Method::Get, ["api", "databases", "sizes"]) => Ok(view(e, &current(e, q.get("fresh").is_some_and(|v| v == "1")))),
        (Method::Get, ["api", "databases", "limits"]) => Ok(limits(&e.store).view()),
        (Method::Put, ["api", "databases", "limits"]) => put_limits(e, b),
        (Method::Post, ["api", "databases", kind, "start-again"]) => start_again(e, &seg_decode(kind)),
        (Method::Get, ["api", "databases", kind, db, "tables"]) => {
            measure::top_tables(e.containers.cli(), &seg_decode(kind), &seg_decode(db)).map(|t| json!({"tables": t})).map_err(|x| (400, x))
        }
        (Method::Post, ["api", "databases", kind, db, "writable"]) => writable(e, e.containers.cli(), &seg_decode(kind), &seg_decode(db), b),
        (Method::Post, ["api", "databases", kind, db, "readonly"]) => read_only_now(e, e.containers.cli(), &seg_decode(kind), &seg_decode(db)),
        (Method::Post, ["api", "databases", kind, db, "open-again"]) => open_again(e, e.containers.cli(), &seg_decode(kind), &seg_decode(db)),
        (Method::Delete, ["api", "databases", kind, db]) => {
            let c = b.get("confirm").and_then(|v| v.as_str()).map(String::from).or_else(|| q.get("confirm").cloned());
            delete_db(e, e.containers.cli(), &seg_decode(kind), &seg_decode(db), c.as_deref())
        }
        _ => return None,
    })
}

pub fn tools() -> Vec<Value> {
    vec![tool(
        "database_sizes",
        "How big Forge's databases are: per container (PostgreSQL, MySQL, MongoDB) each database's size, its Forge project (or \"not made by Forge\"), whether it is read-only or closed because it reached its limit, the forge-* volume sizes, the free disk space that matters and the limits. Pass `database` (a name, or kind/name like postgres/shop_dev) for its 15 biggest tables with row estimates. Read-only tool: limits, caps and lifting them are only changed by the person in the Forge window. What a cap can and cannot stop: a capped PostgreSQL database rejects writes in new sessions, but a session can turn that off for itself and the database's owner can reset it, so Forge also watches its size and acts again one step further each look it still grows: ends its sessions, then closes the database (no connections, not even a superuser's), then stops the container (data kept). A cap reset outside Forge is put back. A superuser session can raise its own temp_file_limit; that growth, the write-ahead log and databases Forge can't make read-only (PostgreSQL's own, MySQL, MongoDB) are caught by the volume and total limits, which stop the container. Under the critical free space Forge stops all its database containers.",
        json!({"database": s("a database name or kind/name: returns its biggest tables")}),
        &[],
    )]
}

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    if name != "database_sizes" {
        return None;
    }
    Some((|| {
        let snap = current(e, false);
        let mut v = view(e, &snap);
        if let Some(want) = arg(a, "database") {
            let d = snap.dbs.iter().find(|d| d.id() == want || d.name == want).ok_or_else(|| format!("no database `{want}` in Forge's running containers"))?;
            v["tables"] = json!({"database": d.id(), "tables": measure::top_tables(e.containers.cli(), &d.kind, &d.name)?});
        }
        Ok(v)
    })())
}

/// Runs `f` on its own thread, again after a panic (with a `db.guard-error` event and 5 s of rest).
fn keep_alive(e: &Engine, name: &'static str, f: fn(&Engine)) {
    let e = e.clone();
    std::thread::spawn(move || {
        loop {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&e))).is_ok() {
                return;
            }
            e.store.add_event("db.guard-error", None, Some(name), &format!("Forge's storage guard ({name}) hit an internal error and started again."));
            std::thread::sleep(Duration::from_secs(5));
        }
    });
}

/// The 15-second free-space check.
fn disk_loop(e: &Engine) {
    let g = guard(e);
    loop {
        if disk_check(e, e.containers.cli(), &free_look()) {
            g.wake.store(true, Ordering::SeqCst);
        }
        std::thread::sleep(DISK_EVERY);
    }
}

/// Looks every 5 minutes (30 s while things move or Docker doesn't answer, at once when a container starts or free
/// space jumps), and one `docker ps` every 5 minutes even when nothing is known to run.
fn look_loop(e: &Engine) {
    let g = guard(e);
    let mut last_look: Option<Instant> = None;
    let mut every = SLOW;
    let mut last_ps = Instant::now();
    let mut first_ps = false;
    let mut seen_live: Vec<String> = vec![];
    let mut any = false;
    loop {
        // To what is due next (the next look, the next `docker ps`), at most 5 s: a container started or a jump in
        // free space is acted on within that.
        let ps_in = if first_ps { SLOW } else { Duration::from_secs(30) }.saturating_sub(last_ps.elapsed());
        let look_in = if any { last_look.map(|t| every.saturating_sub(t.elapsed())).unwrap_or_default() } else { SLOW };
        std::thread::sleep(ps_in.min(look_in).clamp(Duration::from_secs(1), Duration::from_secs(5)));
        // Containers started outside Forge (`docker start` by hand) are found within 5 minutes.
        if (!first_ps && last_ps.elapsed() >= Duration::from_secs(30)) || last_ps.elapsed() >= SLOW {
            first_ps = true;
            last_ps = Instant::now();
            if crate::containers::engine().is_some()
                && let Ok(st) = e.containers.status_checked(e.containers.cli())
            {
                g.known_running.store(st.iter().any(|c| c.running), Ordering::Relaxed);
            }
        }
        let live = e.containers.live();
        any = !live.is_empty() || g.known_running.load(Ordering::Relaxed);
        let started = live.iter().any(|k| !seen_live.contains(k));
        seen_live = live;
        let jumped = g.wake.swap(false, Ordering::SeqCst);
        if any && (started || jumped || last_look.is_none_or(|t| t.elapsed() >= every)) {
            last_look = Some(Instant::now());
            let before = lk(&g.last).clone();
            let after = tick(e);
            every = next_look(&before, &after);
        }
    }
}

/// Installs the start check and the free-space probe for temp files, then runs the guard's two threads (free space,
/// looks), each restarted after a panic.
pub fn background(e: &Engine) {
    let store = e.store.clone();
    let g = guard(e);
    let gate_guard = g.clone();
    e.containers.set_gate(Arc::new(move |key: &str| {
        let recent = lk(&gate_guard.last_free).clone().filter(|(at, _)| at.elapsed() < Duration::from_secs(30)).map(|x| x.1);
        let fl = recent.unwrap_or_else(free_look);
        if fl.free.is_none() && fl.wsl {
            // Allowed, but said: Forge can't protect the Windows drive right now.
            let text = format!("{} was started while Forge couldn't read the Windows drive's free space: Forge can't stop it before that drive fills.", decide::label(key));
            let mut dw = lk(&gate_guard.disk_warns);
            if !dw.contains_key("start-unknown") {
                store.add_event("db.disk-unknown", None, Some("start-unknown"), &text);
            }
            dw.entry("start-unknown".into()).or_insert_with(|| warning("start-unknown", &text)).text = text.clone();
        }
        start_check(&store, key, fl.free)
    }));
    e.containers.set_free_probe(Arc::new(|| free_space().map(|f| f.bytes)));
    // Tests drive `tick_with` with a scripted docker; a measurer on the real one has no place there.
    if cfg!(test) || g.background.swap(true, Ordering::SeqCst) {
        return;
    }
    keep_alive(e, "free space", disk_loop);
    keep_alive(e, "looks", look_loop);
}

#[cfg(test)]
mod tests;
