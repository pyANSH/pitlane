//! Health checks (core, PLAN-v5 §0.1 and §11 "Health checks with auto-restart and back-off").
//!
//! Every running service gets a check: HTTP (any answer under 500 on a path), TCP (the port takes a connection), a
//! command (exit 0, set by the person only) or, without a port, "the process is alive". The default comes from the
//! port: well-known database and queue ports get TCP, every other port HTTP on `/` (a port that answers but doesn't
//! speak HTTP still counts as up), no port the process. One state per service and per project, shown the same in the
//! window, `GET /api/state`, `list_projects` and the MCP tool `status`:
//!
//!   healthy    running and its check passes
//!   degraded   running, but its last check failed (or two did)
//!   down       crashed, or its check failed FAILS_DOWN times in a row (then Forge restarts it, with back-off)
//!   starting | stopped   not checked
//!
//! Crashes (the supervisor restarts those itself with back-off) and health restarts count towards a crash loop:
//! `LOOP_RESTARTS` within `LOOP_WINDOW` and Forge stops restarting it. Each crash, down and crash loop leaves a
//! **crash report** (service, exit code, time, the last log lines redacted, recent commits, env NAMES never values)
//! for the phone and automation, and a **health event** other modules subscribe to ([`subscribe`]).
//!
//!   GET /api/projects/:id/health                 the project's health, its services' checks and crash reports
//!   PUT /api/projects/:id/health/:service {kind, target}   the person's: auto | http (target: path) | tcp | command | none
//!   GET /api/crash-reports[?project=&limit=]      newest first (names and redacted lines only)
//!   GET /api/crash-reports/:id
//!
//! MCP: `status` (projects, their health, the last crash), `crash_report` (one report).

use crate::engine::Engine;
use crate::mcp::{arg, n, s, tool};
use crate::supervisor::State;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tiny_http::Method;

/// Migration `core-health`.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS service_health (
  service_id TEXT PRIMARY KEY REFERENCES services(id) ON DELETE CASCADE,
  kind TEXT NOT NULL DEFAULT 'auto',
  target TEXT NOT NULL DEFAULT '',
  updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS crash_reports (
  id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, project_id TEXT NOT NULL, service TEXT NOT NULL,
  kind TEXT NOT NULL, exit_code INTEGER, restarts INTEGER NOT NULL DEFAULT 0, summary TEXT NOT NULL,
  log_tail TEXT NOT NULL DEFAULT '[]', commits TEXT NOT NULL DEFAULT '[]', env_names TEXT NOT NULL DEFAULT '[]');
CREATE INDEX IF NOT EXISTS crash_reports_project ON crash_reports(project_id, at DESC);
";

/// Failed checks in a row before a running service counts as down (and is restarted).
pub const FAILS_DOWN: u32 = 3;
/// Restarts (crashes and health restarts) within `LOOP_WINDOW` that make a crash loop: no more restarts.
pub const LOOP_RESTARTS: usize = 5;
pub const LOOP_WINDOW: Duration = Duration::from_secs(600);
/// Between checks of a healthy service, and of one whose last check failed.
const EVERY_OK: Duration = Duration::from_secs(10);
const EVERY_FAILING: Duration = Duration::from_secs(3);
/// Log lines a crash report keeps.
const REPORT_LINES: usize = 40;
/// Crash reports kept per project.
const REPORTS_KEPT: i64 = 200;
/// Ports that never speak HTTP: checked over TCP.
const TCP_PORTS: &[u16] = &[1433, 1521, 2181, 3306, 4222, 5432, 5672, 6379, 9042, 9092, 11211, 27017, 26257, 28015];

// the check ---------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    /// Any HTTP answer under 500 on `path`. `strict: false` (the default from a port): a port that takes the
    /// connection but doesn't speak HTTP passes too.
    Http { port: u16, path: String, strict: bool },
    Tcp { port: u16 },
    /// A command line, run in the service's folder: exit 0 passes. Only the person sets one.
    Command { line: String },
    /// No port: alive is healthy.
    Process,
    /// The person turned checks off for it.
    Off,
}

impl Probe {
    pub fn describe(&self) -> String {
        match self {
            Probe::Http { port, path, .. } => format!("HTTP GET {path} on port {port}"),
            Probe::Tcp { port } => format!("port {port} takes a connection"),
            Probe::Command { line } => format!("command `{line}` exits 0"),
            Probe::Process => "the process is running".into(),
            Probe::Off => "no check".into(),
        }
    }
}

/// The check a service gets when nobody chose one: from its port.
pub fn default_probe(port: Option<u16>) -> Probe {
    match port {
        Some(p) if TCP_PORTS.contains(&p) => Probe::Tcp { port: p },
        Some(p) => Probe::Http { port: p, path: "/".into(), strict: false },
        None => Probe::Process,
    }
}

/// The check from a stored choice (`kind`, `target`) and the service's port.
pub fn probe_of(kind: &str, target: &str, port: Option<u16>) -> Probe {
    match (kind, port) {
        ("none", _) => Probe::Off,
        ("command", _) if !target.trim().is_empty() => Probe::Command { line: target.trim().to_string() },
        ("http", Some(p)) => Probe::Http { port: p, path: if target.starts_with('/') { target.to_string() } else { "/".into() }, strict: true },
        ("tcp", Some(p)) => Probe::Tcp { port: p },
        _ => default_probe(port),
    }
}

/// The stored choice of a service: (kind, target); `auto` when there is none.
pub fn choice(e: &Engine, service_id: &str) -> (String, String) {
    e.store
        .with(|c| c.query_row("SELECT kind, target FROM service_health WHERE service_id=?", [service_id], |r| Ok((r.get(0)?, r.get(1)?))))
        .unwrap_or_else(|_| ("auto".into(), String::new()))
}

/// What an HTTP probe saw.
#[derive(Debug, PartialEq, Eq)]
pub enum HttpSeen {
    Status(u16),
    NotHttp,
    NoAnswer,
}

/// One plain `GET path` over HTTP/1.0 on 127.0.0.1 (no redirects followed, nothing kept).
pub fn http_probe(port: u16, path: &str, timeout: Duration) -> HttpSeen {
    let Ok(mut s) = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), timeout.min(Duration::from_secs(2))) else { return HttpSeen::NoAnswer };
    let _ = s.set_read_timeout(Some(timeout));
    let _ = s.set_write_timeout(Some(timeout));
    let req = format!("GET {path} HTTP/1.0\r\nHost: localhost:{port}\r\nUser-Agent: forge-health\r\nAccept: */*\r\nConnection: close\r\n\r\n");
    if s.write_all(req.as_bytes()).is_err() {
        return HttpSeen::NotHttp;
    }
    let mut buf = [0u8; 64];
    let mut got = 0;
    while got < 12 {
        match s.read(&mut buf[got..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => got += k,
        }
    }
    parse_status_line(&buf[..got]).map(HttpSeen::Status).unwrap_or(HttpSeen::NotHttp)
}

/// `HTTP/1.1 503 ...` -> 503.
pub fn parse_status_line(b: &[u8]) -> Option<u16> {
    let t = std::str::from_utf8(b).ok()?;
    let rest = t.strip_prefix("HTTP/")?;
    let code = rest.split_whitespace().nth(1)?;
    code.get(..3)?.parse().ok()
}

/// Runs a check once: true when it passes.
pub fn run_probe(p: &Probe, cwd: &Path) -> bool {
    match p {
        Probe::Off | Probe::Process => true,
        Probe::Tcp { port } => TcpStream::connect_timeout(&([127, 0, 0, 1], *port).into(), Duration::from_secs(2)).is_ok(),
        Probe::Http { port, path, strict } => match http_probe(*port, path, Duration::from_secs(4)) {
            HttpSeen::Status(c) => c < 500,
            HttpSeen::NotHttp => !strict,
            HttpSeen::NoAnswer => false,
        },
        Probe::Command { line } => {
            let mut c = crate::platform::shell(line);
            c.current_dir(cwd);
            matches!(crate::supervisor::run_capture(&mut c, Duration::from_secs(10)), Ok((0, _)))
        }
    }
}

// the state machine ---------------------------------------------------------------------------------------------------

/// One service's or project's health, worst last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Stopped,
    Healthy,
    Starting,
    Degraded,
    Down,
}

impl Level {
    pub fn word(self) -> &'static str {
        match self {
            Level::Stopped => "stopped",
            Level::Healthy => "healthy",
            Level::Starting => "starting",
            Level::Degraded => "degraded",
            Level::Down => "down",
        }
    }
}

/// The level from the process state, the failed checks in a row and whether restarts gave up.
pub fn level_of(state: State, fails: u32, crash_loop: bool) -> Level {
    match state {
        State::Stopped | State::Stopping => Level::Stopped,
        State::Crashed => Level::Down,
        _ if crash_loop => Level::Down,
        State::Starting => Level::Starting,
        State::Running if fails >= FAILS_DOWN => Level::Down,
        State::Running if fails > 0 => Level::Degraded,
        State::Running => Level::Healthy,
    }
}

/// How long before the n-th restart in a row (0 = the first): 0.5 s, 1 s, 2 s ... at most a minute.
pub fn backoff(n: u32) -> Duration {
    Duration::from_millis(500u64.saturating_mul(1u64 << n.min(7))).min(Duration::from_secs(60))
}

/// What to do about a service that is down, from the times (ms) of its restarts so far.
#[derive(Debug, PartialEq, Eq)]
pub enum Restart {
    Now,
    /// Not before this time (ms).
    Wait(i64),
    /// `LOOP_RESTARTS` within `LOOP_WINDOW`: give up.
    Loop,
}

pub fn restart_decision(history: &[i64], now: i64) -> Restart {
    let window = LOOP_WINDOW.as_millis() as i64;
    let recent: Vec<i64> = history.iter().copied().filter(|t| now - t < window).collect();
    if recent.len() >= LOOP_RESTARTS {
        return Restart::Loop;
    }
    match recent.iter().max() {
        Some(last) => {
            let at = last + backoff(recent.len() as u32).as_millis() as i64;
            if now >= at { Restart::Now } else { Restart::Wait(at) }
        }
        None => Restart::Now,
    }
}

#[derive(Clone, Debug)]
struct Svc {
    level: Level,
    fails: u32,
    checked: Option<Instant>,
    /// Restarts (crashes and health restarts), ms.
    restarts: Vec<i64>,
    crash_loop: bool,
    seen_state: State,
    seen_restarts: u32,
    /// The restart count at which this loop saw it crashed (that crash is counted).
    counted: Option<u32>,
    since: i64,
    probe: String,
}

impl Default for Svc {
    fn default() -> Self {
        Svc { level: Level::Stopped, fails: 0, checked: None, restarts: vec![], crash_loop: false, seen_state: State::Stopped, seen_restarts: 0, counted: None, since: crate::store::now(), probe: String::new() }
    }
}

#[derive(Clone, Debug, Default)]
struct ProjHealth {
    level: Option<Level>,
    /// Since when every running service has been healthy (None: not now).
    healthy_since: Option<i64>,
    /// The last time one of its services was down (a crash, a failing check).
    last_down: Option<i64>,
}

/// The engine's health book (`Engine::health`): in memory; crash reports and events go to the store.
#[derive(Default)]
pub struct Health {
    svcs: Mutex<HashMap<(String, String), Svc>>,
    projects: Mutex<HashMap<String, ProjHealth>>,
    pruned: Mutex<Option<Instant>>,
}

// events ----------------------------------------------------------------------------------------------------------------

/// What happened to a service's health. Also written to the store as event `health.<kind>`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct HealthEvent {
    /// healthy | degraded | down | crashed | crash-loop | restarted
    pub kind: &'static str,
    pub project: String,
    pub service: String,
    pub at: i64,
    /// The crash report it left, if any.
    pub report: Option<i64>,
    pub detail: String,
}

pub type Listener = fn(&Engine, &HealthEvent);

static LISTENERS: Mutex<Vec<(&'static str, Listener)>> = Mutex::new(Vec::new());

/// Calls `f` on every health event from now on (any engine). Registering the same name again replaces it. For
/// packages (checkpoints, phone, automation): keep `f` quick; spawn a thread for slow work.
pub fn subscribe(name: &'static str, f: Listener) {
    let mut g = LISTENERS.lock().unwrap_or_else(|p| p.into_inner());
    g.retain(|(n, _)| *n != name);
    g.push((name, f));
}

fn emit(e: &Engine, ev: HealthEvent) {
    let summary = match ev.kind {
        "healthy" => format!("{} is healthy again", ev.service),
        "degraded" => format!("{} is having trouble: {}", ev.service, ev.detail),
        "down" => format!("{} is down: {}", ev.service, ev.detail),
        "crashed" => format!("{} crashed{}", ev.service, if ev.detail.is_empty() { String::new() } else { format!(" ({})", ev.detail) }),
        "crash-loop" => format!("{} keeps crashing: Forge stopped restarting it", ev.service),
        "restarted" => format!("{} restarted by Forge: {}", ev.service, ev.detail),
        _ => ev.detail.clone(),
    };
    e.store.add_event(&format!("health.{}", ev.kind), Some(&ev.project), Some(&ev.service), &summary);
    let ls: Vec<Listener> = LISTENERS.lock().unwrap_or_else(|p| p.into_inner()).iter().map(|x| x.1).collect();
    for f in ls {
        f(e, &ev);
    }
    e.bump();
}

// reading it ------------------------------------------------------------------------------------------------------------

impl Health {
    /// A service's level (stopped when Forge never saw it run).
    pub fn service(&self, project: &str, service: &str) -> Level {
        self.svcs.lock().unwrap().get(&(project.to_string(), service.to_string())).map(|s| s.level).unwrap_or(Level::Stopped)
    }

    /// Whether Forge stopped restarting it (a crash loop).
    pub fn crash_loop(&self, project: &str, service: &str) -> bool {
        self.svcs.lock().unwrap().get(&(project.to_string(), service.to_string())).is_some_and(|s| s.crash_loop)
    }

    /// The project's level: the worst of its services that run (stopped when none does).
    pub fn project(&self, project: &str) -> Level {
        self.svcs.lock().unwrap().iter().filter(|((p, _), _)| p == project).map(|(_, s)| s.level).filter(|l| *l != Level::Stopped).max().unwrap_or(Level::Stopped)
    }

    /// Since when every running service of the project has been healthy (ms); None when it isn't now.
    pub fn healthy_since(&self, project: &str) -> Option<i64> {
        self.projects.lock().unwrap().get(project).and_then(|p| p.healthy_since)
    }

    /// The last time a service of the project was down (ms), while this engine ran.
    pub fn last_down(&self, project: &str) -> Option<i64> {
        self.projects.lock().unwrap().get(project).and_then(|p| p.last_down)
    }
}

// the loop --------------------------------------------------------------------------------------------------------------

/// Starts the checks (once per engine).
pub fn background(e: &Engine) {
    let me = e.clone();
    std::thread::spawn(move || {
        loop {
            tick(&me);
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// One round: notices crashes, runs the checks that are due, restarts what is down (with back-off), keeps the
/// project levels and the crash reports.
pub fn tick(e: &Engine) {
    let statuses = e.sup.all();
    let services = e.store.services(None);
    let now = crate::store::now();
    // Who needs a check now (outside the lock: checks take seconds).
    let mut due: Vec<((String, String), Probe, std::path::PathBuf)> = vec![];
    let mut crashed: Vec<(crate::supervisor::Status, bool)> = vec![];
    {
        let mut g = e.health.svcs.lock().unwrap();
        // Services the supervisor no longer knows: stopped.
        g.retain(|k, _| statuses.iter().any(|s| s.project == k.0 && s.service == k.1));
        for st in &statuses {
            let key = (st.project.clone(), st.service.clone());
            let sv = g.entry(key.clone()).or_default();
            // A crash: newly crashed, or the supervisor restarted it since the last round (a crash this loop didn't
            // see as such: it came back within the second). One report per round at most.
            let seen_crash = st.state == State::Crashed && sv.seen_state != State::Crashed;
            let unseen = st.restarts.saturating_sub(sv.seen_restarts).saturating_sub(u32::from(sv.counted == Some(sv.seen_restarts)));
            if seen_crash || unseen > 0 {
                for _ in 0..unseen.max(1) {
                    sv.restarts.push(now);
                }
                crashed.push((st.clone(), st.crash_loop && !sv.crash_loop));
            }
            if seen_crash {
                sv.counted = Some(st.restarts);
            }
            if st.crash_loop && !sv.crash_loop {
                sv.crash_loop = true;
            }
            if matches!(st.state, State::Stopped | State::Stopping) {
                sv.fails = 0;
                sv.crash_loop = false;
                sv.restarts.clear();
                sv.checked = None;
            }
            if st.restarts < sv.seen_restarts {
                sv.restarts.clear();
                sv.counted = None;
            }
            sv.seen_state = st.state;
            sv.seen_restarts = st.restarts;
            if st.state != State::Running {
                sv.fails = 0;
                continue;
            }
            let Some(svc) = services.iter().find(|x| x.project_id == st.project && x.name == st.service) else { continue };
            let (kind, target) = choice(e, &svc.id);
            let probe = probe_of(&kind, &target, st.port.or(svc.port));
            sv.probe = probe.describe();
            let every = if sv.fails > 0 { EVERY_FAILING } else { EVERY_OK };
            if sv.checked.is_none_or(|t| t.elapsed() >= every) {
                sv.checked = Some(Instant::now());
                let cwd = e.store.project(&st.project).map(|p| crate::platform::native_path(&p.path).join(&svc.cwd)).unwrap_or_default();
                due.push((key, probe, cwd));
            }
        }
    }
    for (st, gave_up) in crashed {
        let report = record_crash(e, &st.project, &st.service, if gave_up { "crash-loop" } else { "crash" }, st.exit_code, st.restarts);
        let detail = st.exit_code.map(|c| format!("exit code {c}")).unwrap_or_default();
        emit(e, HealthEvent { kind: "crashed", project: st.project.clone(), service: st.service.clone(), at: now, report, detail });
        if gave_up {
            emit(e, HealthEvent { kind: "crash-loop", project: st.project.clone(), service: st.service.clone(), at: now, report, detail: String::new() });
        }
    }
    // The checks, side by side.
    let results: Vec<((String, String), bool)> = std::thread::scope(|sc| {
        let hs: Vec<_> = due.iter().map(|(k, p, cwd)| sc.spawn(move || (k.clone(), run_probe(p, cwd)))).collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let mut restart: Vec<(String, String)> = vec![];
    let mut events: Vec<HealthEvent> = vec![];
    let mut reports: Vec<(String, String, &'static str)> = vec![];
    {
        let mut g = e.health.svcs.lock().unwrap();
        for (k, ok) in results {
            if let Some(sv) = g.get_mut(&k) {
                sv.fails = if ok { 0 } else { sv.fails + 1 };
            }
        }
        for st in &statuses {
            let key = (st.project.clone(), st.service.clone());
            let Some(sv) = g.get_mut(&key) else { continue };
            let level = level_of(st.state, sv.fails, sv.crash_loop);
            if level != sv.level {
                let kind = match level {
                    Level::Healthy if sv.level != Level::Starting && sv.level != Level::Stopped => Some("healthy"),
                    Level::Degraded => Some("degraded"),
                    // A crash has its own event and report.
                    Level::Down if st.state == State::Running => Some("down"),
                    _ => None,
                };
                if let Some(kind) = kind {
                    if kind == "down" {
                        reports.push((key.0.clone(), key.1.clone(), "down"));
                    }
                    events.push(HealthEvent { kind, project: key.0.clone(), service: key.1.clone(), at: now, report: None, detail: format!("{} failed {} time{} in a row", sv.probe, sv.fails, if sv.fails == 1 { "" } else { "s" }) });
                }
                sv.level = level;
                sv.since = now;
            }
            // Alive but not answering: restart it, with back-off; a loop gives up.
            if level == Level::Down && st.state == State::Running && !sv.crash_loop && st.pid.is_some() {
                match restart_decision(&sv.restarts, now) {
                    Restart::Now => {
                        sv.restarts.push(now);
                        sv.fails = 0;
                        sv.checked = None;
                        restart.push(key.clone());
                    }
                    Restart::Wait(_) => {}
                    Restart::Loop => {
                        sv.crash_loop = true;
                        reports.push((key.0.clone(), key.1.clone(), "crash-loop"));
                        events.push(HealthEvent { kind: "crash-loop", project: key.0.clone(), service: key.1.clone(), at: now, report: None, detail: String::new() });
                    }
                }
            }
        }
    }
    for (p, sname, kind) in reports {
        let st = statuses.iter().find(|x| x.project == p && x.service == sname);
        let id = record_crash(e, &p, &sname, kind, st.and_then(|x| x.exit_code), st.map(|x| x.restarts).unwrap_or(0));
        for ev in events.iter_mut().filter(|ev| ev.project == p && ev.service == sname && (ev.kind == kind)) {
            ev.report = id;
        }
    }
    for ev in events {
        emit(e, ev);
    }
    for (p, sname) in restart {
        e.logs.push(&p, &sname, "[forge] it stopped answering its health check: restarting it", true);
        match e.sup.respawn(&p, &sname) {
            Ok(st) => {
                // Its own restart is no crash.
                if let Some(sv) = e.health.svcs.lock().unwrap().get_mut(&(p.clone(), sname.clone())) {
                    sv.seen_restarts = st.restarts;
                    sv.seen_state = st.state;
                }
                emit(e, HealthEvent { kind: "restarted", project: p, service: sname, at: now, report: None, detail: "not answering its health check".into() })
            }
            Err(m) => e.logs.push(&p, &sname, &format!("[forge] restart failed: {m}"), true),
        }
    }
    update_projects(e, now);
    let prune_due = e.health.pruned.lock().unwrap().is_none_or(|t| t.elapsed() > Duration::from_secs(3600));
    if prune_due {
        *e.health.pruned.lock().unwrap() = Some(Instant::now());
        prune_reports(e);
    }
}

/// Projects' levels, since when they are healthy and their last down.
fn update_projects(e: &Engine, now: i64) {
    let mut levels: HashMap<String, Level> = HashMap::new();
    for ((p, _), s) in e.health.svcs.lock().unwrap().iter() {
        let l = levels.entry(p.clone()).or_insert(Level::Stopped);
        if s.level != Level::Stopped {
            *l = if *l == Level::Stopped { s.level } else { (*l).max(s.level) };
        }
    }
    let mut g = e.health.projects.lock().unwrap();
    g.retain(|p, _| levels.contains_key(p) || e.store.project(p).is_some());
    for (p, level) in levels {
        let ph = g.entry(p).or_default();
        if level == Level::Down {
            ph.last_down = Some(now);
        }
        if level == Level::Healthy {
            if ph.healthy_since.is_none() {
                ph.healthy_since = Some(now);
            }
        } else {
            ph.healthy_since = None;
        }
        ph.level = Some(level);
    }
}

// crash reports ---------------------------------------------------------------------------------------------------------

/// Records a crash report: the last log lines (redacted), recent commits and the project's env NAMES (never values).
/// `kind`: crash | down | crash-loop. None when it could not be stored, or one for the same service was made in the
/// last 10 seconds (a flapping watcher) and this is no crash loop.
pub fn record_crash(e: &Engine, project: &str, service: &str, kind: &str, exit_code: Option<i32>, restarts: u32) -> Option<i64> {
    let now = crate::store::now();
    if kind != "crash-loop" {
        let recent: i64 = e.store.with(|c| c.query_row("SELECT count(*) FROM crash_reports WHERE project_id=? AND service=? AND at > ?", rusqlite::params![project, service, now - 10_000], |r| r.get(0))).unwrap_or(0);
        if recent > 0 {
            return None;
        }
    }
    let secrets = crate::redact::known_secrets(e);
    let lines: Vec<String> = e.logs.tail(project, Some(service), REPORT_LINES).into_iter().map(|l| crate::redact::scrub(&crate::redact::redact(&l.text, &secrets))).collect();
    let p = e.store.project(project);
    let commits = p.as_ref().map(|p| recent_commits(&crate::platform::native_path(&p.path), 5)).unwrap_or_default();
    let env_names = p.as_ref().map(|p| env_names(e, &p.id, &p.run_env)).unwrap_or_default();
    let summary = match kind {
        "down" => format!("{service} stopped answering its health check"),
        "crash-loop" => format!("{service} keeps crashing ({restarts} restarts): Forge stopped restarting it"),
        _ => match exit_code {
            Some(c) => format!("{service} crashed (exit code {c})"),
            None => format!("{service} crashed"),
        },
    };
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO crash_reports(at, project_id, service, kind, exit_code, restarts, summary, log_tail, commits, env_names) VALUES(?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![now, project, service, kind, exit_code, restarts, summary, json!(lines).to_string(), json!(commits).to_string(), json!(env_names).to_string()],
            )?;
            Ok(c.last_insert_rowid())
        })
        .ok()
}

/// A project's env names in an environment: names only (the vault's, locally; never a value).
pub fn env_names(e: &Engine, project: &str, env: &str) -> Vec<String> {
    let mut v: Vec<String> = e.store.vault_names(&e.vault_owner(project), env).into_iter().map(|(n, _)| n).collect();
    v.sort();
    v.dedup();
    v
}

/// `git log` of the folder: the last `n` commits as `abc1234 subject (2 hours ago)`; none when it isn't a repo.
pub fn recent_commits(dir: &Path, n: usize) -> Vec<String> {
    if !dir.is_dir() {
        return vec![];
    }
    let mut c = std::process::Command::new("git");
    c.arg("-C").arg(dir).args(crate::ext::git::safe_git_args(dir)).args(["log", &format!("-{n}"), "--format=%h %s (%ar)"]).env("GIT_OPTIONAL_LOCKS", "0");
    match crate::supervisor::run_capture(&mut c, Duration::from_secs(10)) {
        Ok((0, out)) => out.lines().map(|l| l.chars().take(200).collect()).filter(|l: &String| !l.is_empty()).collect(),
        _ => vec![],
    }
}

fn report_view(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    let arr = |s: String| serde_json::from_str::<Value>(&s).unwrap_or(json!([]));
    Ok(json!({
        "id": r.get::<_, i64>(0)?, "at": r.get::<_, i64>(1)?, "projectId": r.get::<_, String>(2)?, "service": r.get::<_, String>(3)?,
        "kind": r.get::<_, String>(4)?, "exitCode": r.get::<_, Option<i32>>(5)?, "restarts": r.get::<_, i64>(6)?, "summary": r.get::<_, String>(7)?,
        "logTail": arr(r.get(8)?), "commits": arr(r.get(9)?), "envNames": arr(r.get(10)?),
    }))
}

const REPORT_COLS: &str = "id, at, project_id, service, kind, exit_code, restarts, summary, log_tail, commits, env_names";

/// Crash reports, newest first (one project or all).
pub fn crash_reports(e: &Engine, project: Option<&str>, limit: usize) -> Vec<Value> {
    e.store
        .with(|c| {
            let lim = limit.clamp(1, 500) as i64;
            match project {
                Some(p) => {
                    let mut st = c.prepare(&format!("SELECT {REPORT_COLS} FROM crash_reports WHERE project_id=? ORDER BY at DESC, id DESC LIMIT ?"))?;
                    st.query_map(rusqlite::params![p, lim], report_view)?.collect()
                }
                None => {
                    let mut st = c.prepare(&format!("SELECT {REPORT_COLS} FROM crash_reports ORDER BY at DESC, id DESC LIMIT ?"))?;
                    st.query_map([lim], report_view)?.collect()
                }
            }
        })
        .unwrap_or_default()
}

pub fn crash_report(e: &Engine, id: i64) -> Option<Value> {
    e.store.with(|c| c.query_row(&format!("SELECT {REPORT_COLS} FROM crash_reports WHERE id=?"), [id], report_view)).ok()
}

/// The project's newest crash report.
pub fn last_crash(e: &Engine, project: &str) -> Option<Value> {
    crash_reports(e, Some(project), 1).into_iter().next()
}

fn prune_reports(e: &Engine) {
    let _ = e.store.with(|c| {
        c.execute(
            "DELETE FROM crash_reports WHERE id IN (SELECT id FROM (SELECT id, ROW_NUMBER() OVER (PARTITION BY project_id ORDER BY at DESC, id DESC) AS n FROM crash_reports) WHERE n > ?)",
            [REPORTS_KEPT],
        )
    });
}

// views, HTTP and MCP ---------------------------------------------------------------------------------------------------

/// One project's health: its level, each service's level and check, its last crash.
pub fn project_view(e: &Engine, project: &str) -> Value {
    let svcs: Vec<Value> = e
        .store
        .services(Some(project))
        .into_iter()
        .map(|s| {
            let st = e.sup.status(project, &s.name);
            let (kind, target) = choice(e, &s.id);
            let port = st.as_ref().and_then(|x| x.port).or(s.port);
            json!({
                "name": s.name, "state": st.as_ref().map(|x| x.state).unwrap_or(State::Stopped), "health": e.health.service(project, &s.name).word(),
                "check": {"kind": kind, "target": target, "describe": probe_of(&kind, &target, port).describe()},
                "crashLoop": e.health.crash_loop(project, &s.name), "restarts": st.as_ref().map(|x| x.restarts).unwrap_or(0),
            })
        })
        .collect();
    json!({
        "projectId": project, "health": e.health.project(project).word(), "healthySince": e.health.healthy_since(project),
        "lastDown": e.health.last_down(project), "services": svcs, "lastCrash": last_crash(e, project),
    })
}

/// Sets a service's check (the person's: a command check runs a command).
pub fn set_check(e: &Engine, project: &str, service: &str, kind: &str, target: &str) -> Result<Value, String> {
    let s = e.store.services(Some(project)).into_iter().find(|s| s.name == service || s.id == service).ok_or_else(|| format!("project `{project}` has no service `{service}`"))?;
    if !matches!(kind, "auto" | "http" | "tcp" | "command" | "none") {
        return Err("kind: auto, http, tcp, command or none".into());
    }
    if kind == "http" && !target.is_empty() && !target.starts_with('/') {
        return Err("an HTTP check's target is a path that starts with /".into());
    }
    if kind == "command" && target.trim().is_empty() {
        return Err("a command check needs the command".into());
    }
    if target.len() > 500 || target.contains('\n') {
        return Err("the target is one line, at most 500 characters".into());
    }
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO service_health(service_id, kind, target, updated_at) VALUES(?,?,?,?) ON CONFLICT(service_id) DO UPDATE SET kind=excluded.kind, target=excluded.target, updated_at=excluded.updated_at",
                rusqlite::params![s.id, kind, target, crate::store::now()],
            )
        })
        .map_err(|x| x.to_string())?;
    e.store.add_event("health.check-set", Some(project), Some(&s.name), &format!("{}'s health check: {}", s.name, probe_of(kind, target, s.port).describe()));
    e.bump();
    Ok(project_view(e, project))
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> crate::ext::Routed {
    use Method::*;
    let r = match (m, seg) {
        (Get, ["api", "projects", id, "health"]) => e.project(id).map(|_| project_view(e, id)).map_err(|x| (404, x)),
        (Put, ["api", "projects", id, "health", svc]) => match e.project(id) {
            Ok(_) => set_check(e, id, svc, b["kind"].as_str().unwrap_or("auto"), b["target"].as_str().unwrap_or("")).map_err(|x| (400, x)),
            Err(x) => Err((404, x)),
        },
        (Get, ["api", "crash-reports"]) => Ok(json!(crash_reports(e, q.get("project").map(String::as_str), q.get("limit").and_then(|l| l.parse().ok()).unwrap_or(50)))),
        (Get, ["api", "crash-reports", id]) => id.parse::<i64>().ok().and_then(|i| crash_report(e, i)).ok_or((404, format!("no crash report {id}"))),
        _ => return None,
    };
    Some(r)
}

pub fn tools() -> Vec<Value> {
    vec![
        tool("status", "Health of the projects (or one): each app's state and health (healthy, degraded, down, starting, stopped), its check, whether it is in a crash loop, and the project's last crash report (summary).", json!({"projectId": s("one project (default: every project in the active workspace)")}), &[]),
        tool("crash_report", "One crash report, or a project's latest ones: service, exit code, time, the last log lines (secrets redacted), recent commits and the env NAMES it had (never values).", json!({"id": n("report id"), "projectId": s("a project's latest reports"), "limit": n("1-50, default 5")}), &[]),
    ]
}

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    Some(match name {
        "status" => match arg(a, "projectId") {
            Some(p) => e.project(p).map(|pr| {
                let mut v = project_view(e, &pr.id);
                v["name"] = json!(pr.name);
                v
            }),
            None => Ok(json!(e
                .views()
                .into_iter()
                .map(|p| {
                    let mut v = project_view(e, &p.project.id);
                    v["name"] = json!(p.project.name);
                    if let Some(lc) = v["lastCrash"].as_object_mut() {
                        lc.remove("logTail");
                    }
                    v
                })
                .collect::<Vec<_>>())),
        },
        "crash_report" => match (a.get("id").and_then(|v| v.as_i64()), arg(a, "projectId")) {
            (Some(id), _) => crash_report(e, id).ok_or_else(|| format!("no crash report {id}")),
            (None, Some(p)) => e.project(p).map(|_| json!(crash_reports(e, Some(p), a.get("limit").and_then(|v| v.as_u64()).unwrap_or(5).min(50) as usize))),
            _ => Err("give id or projectId".into()),
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_check_follows_the_port() {
        assert_eq!(default_probe(Some(5432)), Probe::Tcp { port: 5432 });
        assert_eq!(default_probe(Some(3000)), Probe::Http { port: 3000, path: "/".into(), strict: false });
        assert_eq!(default_probe(None), Probe::Process);
        assert_eq!(probe_of("http", "/health", Some(8000)), Probe::Http { port: 8000, path: "/health".into(), strict: true });
        assert_eq!(probe_of("http", "/health", None), Probe::Process, "no port: nothing to ask");
        assert_eq!(probe_of("command", "  ", Some(1)), default_probe(Some(1)), "an empty command is no command");
        assert_eq!(probe_of("none", "", Some(3000)), Probe::Off);
    }

    #[test]
    fn levels_and_backoff() {
        assert_eq!(level_of(State::Running, 0, false), Level::Healthy);
        assert_eq!(level_of(State::Running, 1, false), Level::Degraded);
        assert_eq!(level_of(State::Running, FAILS_DOWN, false), Level::Down);
        assert_eq!(level_of(State::Crashed, 0, false), Level::Down);
        assert_eq!(level_of(State::Running, 0, true), Level::Down, "a loop stays down");
        assert_eq!(level_of(State::Stopped, 9, true), Level::Stopped);
        assert_eq!(backoff(0), Duration::from_millis(500));
        assert_eq!(backoff(3), Duration::from_secs(4));
        assert_eq!(backoff(30), Duration::from_secs(60));
        assert!(Level::Down > Level::Degraded && Level::Degraded > Level::Healthy);
    }

    #[test]
    fn restarts_back_off_and_a_loop_gives_up() {
        let t = 1_000_000;
        assert_eq!(restart_decision(&[], t), Restart::Now);
        // One restart 200 ms ago: the second waits 1 s after it.
        assert_eq!(restart_decision(&[t - 200], t), Restart::Wait(t - 200 + 1000));
        assert_eq!(restart_decision(&[t - 2000], t), Restart::Now);
        let five: Vec<i64> = (0..5).map(|i| t - 60_000 + i * 1000).collect();
        assert_eq!(restart_decision(&five, t), Restart::Loop);
        // Old ones fall out of the window.
        let old: Vec<i64> = (0..5).map(|i| t - 700_000 + i).collect();
        assert_eq!(restart_decision(&old, t), Restart::Now);
    }

    #[test]
    fn http_and_tcp_checks_against_a_real_port() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let answers = std::sync::Arc::new(std::sync::Mutex::new(vec!["HTTP/1.1 200 OK\r\n\r\n", "HTTP/1.1 503 Busy\r\n\r\n", "not http at all\r\n"]));
        let a2 = answers.clone();
        std::thread::spawn(move || {
            for c in l.incoming() {
                let Ok(mut c) = c else { break };
                let mut buf = [0u8; 512];
                let _ = c.read(&mut buf);
                let ans = { a2.lock().unwrap().remove(0) };
                let _ = c.write_all(ans.as_bytes());
                if a2.lock().unwrap().is_empty() {
                    break;
                }
            }
        });
        let cwd = std::env::temp_dir();
        assert!(run_probe(&Probe::Http { port, path: "/".into(), strict: true }, &cwd));
        assert!(!run_probe(&Probe::Http { port, path: "/".into(), strict: true }, &cwd), "503 fails");
        assert!(run_probe(&Probe::Http { port, path: "/".into(), strict: false }, &cwd), "answers, but not HTTP: up for the default check");
        // Nothing listens there any more.
        std::thread::sleep(Duration::from_millis(100));
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(!run_probe(&Probe::Tcp { port: free }, &cwd));
        assert_eq!(parse_status_line(b"HTTP/1.0 404 Not Found"), Some(404));
        assert_eq!(parse_status_line(b"SSH-2.0"), None);
    }

    #[test]
    fn command_checks() {
        let cwd = std::env::temp_dir();
        assert!(run_probe(&Probe::Command { line: "exit 0".into() }, &cwd));
        assert!(!run_probe(&Probe::Command { line: "exit 3".into() }, &cwd));
    }

    fn engine(tag: &str) -> (Engine, std::path::PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-health-{tag}-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        std::fs::create_dir_all(tmp.join("app")).unwrap();
        (Engine::open(tmp.join("d")).unwrap(), tmp)
    }

    static SEEN: Mutex<Vec<(String, &'static str)>> = Mutex::new(Vec::new());
    fn listener(_e: &Engine, ev: &HealthEvent) {
        SEEN.lock().unwrap().push((ev.project.clone(), ev.kind));
    }

    #[test]
    fn a_crash_leaves_a_report_with_names_never_values_and_an_event() {
        let (e, tmp) = engine("crash");
        let p = e.add_project(&tmp.join("app").to_string_lossy()).unwrap();
        e.vault.set(&e.vault_owner(&p.id), &p.run_env, "API_KEY", "sup3r-secret-value-123").unwrap();
        subscribe("health-test", listener);
        let cmd = if cfg!(windows) { "echo using sup3r-secret-value-123 & exit 7" } else { "echo using sup3r-secret-value-123; exit 7" };
        e.add_service(&p.id, "web", "x", ".", None).unwrap();
        e.sup
            .start(crate::supervisor::Spec { project: p.id.clone(), service: "web".into(), cmd: cmd.into(), cwd: tmp.join("app"), env: BTreeMap::new(), port: None, restart_on_crash: false })
            .unwrap();
        tick(&e);
        let end = Instant::now() + Duration::from_secs(10);
        while e.sup.status(&p.id, "web").map(|s| s.state) != Some(State::Crashed) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        tick(&e);
        assert_eq!(e.health.service(&p.id, "web"), Level::Down);
        assert_eq!(e.health.project(&p.id), Level::Down);
        let r = last_crash(&e, &p.id).expect("a report");
        assert_eq!(r["exitCode"], 7);
        assert_eq!(r["kind"], "crash");
        assert_eq!(r["envNames"], json!(["API_KEY"]));
        let text = r.to_string();
        assert!(!text.contains("sup3r-secret-value-123"), "{text}");
        assert!(r["logTail"].as_array().unwrap().iter().any(|l| l.as_str().unwrap_or("").contains("using")));
        assert!(SEEN.lock().unwrap().iter().any(|(pr, k)| *pr == p.id && *k == "crashed"));
        // Through MCP too.
        let st = call(&e, "status", &json!({"projectId": p.id})).unwrap().unwrap();
        assert_eq!(st["health"], "down");
        assert_eq!(st["services"][0]["health"], "down");
        e.sup.stop_all();
        tick(&e);
        assert_eq!(e.health.project(&p.id), Level::Stopped);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_service_that_stops_answering_goes_down_and_is_restarted() {
        let (e, tmp) = engine("down");
        let p = e.add_project(&tmp.join("app").to_string_lossy()).unwrap();
        e.add_service(&p.id, "api", "sleep 30", ".", None).unwrap();
        set_check(&e, &p.id, "api", "command", if cfg!(windows) { "exit 1" } else { "false" }).unwrap();
        let cmd = if cfg!(windows) { "ping -n 30 127.0.0.1 >NUL" } else { "sleep 30" };
        e.sup.start(crate::supervisor::Spec { project: p.id.clone(), service: "api".into(), cmd: cmd.into(), cwd: tmp.join("app"), env: BTreeMap::new(), port: None, restart_on_crash: true }).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while e.sup.status(&p.id, "api").map(|s| s.state) != Some(State::Running) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        let mut saw = vec![];
        for _ in 0..FAILS_DOWN {
            // Due at once: forget when it was checked.
            e.health.svcs.lock().unwrap().values_mut().for_each(|s| s.checked = None);
            tick(&e);
            saw.push(e.health.service(&p.id, "api"));
        }
        assert_eq!(saw[0], Level::Degraded);
        // The round that found it down restarted it.
        assert_eq!(e.sup.status(&p.id, "api").unwrap().restarts, 1, "{saw:?}");
        let r = last_crash(&e, &p.id).unwrap();
        assert_eq!(r["kind"], "down");
        e.sup.stop_all();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
