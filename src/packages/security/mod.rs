//! Package `security` (PLAN-v5 §1): one Security tab per project and a summary of every project. Checks: secrets in
//! the working tree and in git history (`rules`, own gitleaks-style rules), env files on disk outside the vault (Move
//! to vault: `envplus::files::move_files`), `.forge/*.md` configs holding a secret value, dependency advisories (OSV,
//! `osv`), services and containers listening on every interface, the project's containers running as root.
//!
//! Runs when a project is added (the first round of its background job finds projects never scanned), on a schedule
//! (`schedule_hours`), on demand (window, MCP `security_scan`), and before a push or a deploy through [`gate`].
//! Findings carry a severity and never a secret value (a masked preview and a fingerprint); the ignore list keeps
//! fingerprints per project (the person's, from the window).
//!
//!   GET  /api/security                                  every project's last scan: counts by severity
//!   GET  /api/projects/:id/security                     its last scan: findings (ignored ones marked), errors
//!   POST /api/projects/:id/security/scan {checks?}      scan now (in the background; the person's)
//!   POST /api/projects/:id/security/ignore {fingerprint, ignore}   the person's
//!   POST /api/projects/:id/security/move-to-vault {files}          env files into the vault (the person's)
//!
//! Tables: `security_scans` (last scan per project), `security_ignored` (fingerprints). Event `security.secret` when a
//! scan finds a new secret (phone alerts read it), `security.blocked` when the gate stops a push or deploy.

pub mod checks;
pub mod osv;
pub mod rules;

use super::{Check, Field, Kind, Migration, Package, PageHook, Routed, UiHooks, config};
use crate::engine::Engine;
use crate::mcp::{arg, s, tool};
use crate::store::Project;
use rules::{Finding, Severity};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;
use tiny_http::Method;

pub struct Security;

pub const NAME: &str = "security";
/// Every check, in the order they run and show.
pub const CHECKS: &[&str] = &["secrets", "history", "dotenv", "config", "dependencies", "ports", "images"];

impl Package for Security {
    fn name(&self) -> &'static str {
        NAME
    }
    fn title(&self) -> &'static str {
        "Security"
    }
    fn summary(&self) -> &'static str {
        "Checks for secrets in code and config, dotenv files on disk, vulnerable dependencies, open ports and images."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "checks", kind: Kind::List, default: "[secrets, history, dotenv, config, dependencies, ports, images]", about: "which checks run" },
            Field { key: "block_commits", kind: Kind::Bool, default: "true", about: "refuse commits that add a secret (with the git package)" },
            Field { key: "ignore", kind: Kind::List, default: "[]", about: "paths the checks skip (`fixtures`, `*.test.ts`)" },
            Field { key: "schedule_hours", kind: Kind::Int, default: "24", about: "hours between scheduled scans of each project (0: only on add and on demand)" },
            Field { key: "block_at", kind: Kind::OneOf(&["critical", "high", "medium", "low"]), default: "high", about: "findings this severe or worse stop a push or deploy" },
        ]
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration {
            id: "1",
            sql: "CREATE TABLE IF NOT EXISTS security_scans (project_id TEXT PRIMARY KEY, at INTEGER NOT NULL, why TEXT NOT NULL, findings TEXT NOT NULL DEFAULT '[]', errors TEXT NOT NULL DEFAULT '[]', ms INTEGER NOT NULL DEFAULT 0);
                  CREATE TABLE IF NOT EXISTS security_ignored (project_id TEXT NOT NULL, fingerprint TEXT NOT NULL, title TEXT NOT NULL DEFAULT '', at INTEGER NOT NULL, PRIMARY KEY (project_id, fingerprint));",
        }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["security_scans", "security_ignored"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["security_scan"]
    }
    fn tools(&self) -> Vec<Value> {
        vec![tool(
            "security_scan",
            "Security checks of a project: secrets in its files and git history (rule, file, line, a masked preview: never the value), env files outside Forge's vault, `.forge/*.md` configs holding a secret, dependency advisories (OSV), services listening on every interface, containers running as root. With projectId: scans now (up to a minute) and returns the findings the person hasn't ignored, by severity. Without: every project's last scan. Fix a secret by moving it to the vault (set_env_from_user / move_env_files) and removing it from the code; history needs the person.",
            json!({"projectId": s("Forge project id (leave out for every project's last scan)"), "checks": {"type": "array", "items": {"type": "string", "enum": CHECKS}, "description": "only these checks (default: the configured ones)"}}),
            &[],
        )]
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        (name == "security_scan").then(|| match arg(a, "projectId") {
            Some(pid) => {
                let p = e.project(pid)?;
                let only: Option<Vec<String>> = a.get("checks").and_then(|v| v.as_array()).map(|x| x.iter().filter_map(|c| c.as_str().map(String::from)).collect());
                let r = scan(e, &p, "agent", only.as_deref())?;
                Ok(agent_view(e, &p.id, &r))
            }
            None => Ok(summary(e)),
        })
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "security"] | ["api", "projects", _, "security", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, b: &Value) -> Routed {
        route(e, m, seg, b)
    }
    fn background(&self, e: &Engine) {
        let (e, job) = (e.clone(), super::job(e, NAME));
        std::thread::spawn(move || schedule_loop(&e, &job));
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[PageHook { id: "security", title: "Security" }], project_tab: Some("Security"), settings: None }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["security-findings"]
    }
    fn checks(&self, _e: &Engine, config: &Map<String, Value>) -> Vec<Check> {
        let bad: Vec<String> = config.get("checks").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|c| c.as_str()).filter(|c| !CHECKS.contains(c)).map(String::from).collect();
        vec![if bad.is_empty() { Check::ok("known checks") } else { Check::fail("known checks", format!("unknown: {} (known: {})", bad.join(", "), CHECKS.join(", "))) }]
    }
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::security::page(app, ui);
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::security::tab(app, ui, p);
    }
}

// settings ---------------------------------------------------------------------------------------------------------------

/// What a scan of one project uses: the global config, with the project's `.forge/security.md` on top (its `checks`
/// replace, its `ignore` adds).
#[derive(Clone, Debug)]
pub struct Settings {
    pub checks: Vec<String>,
    pub ignore: Vec<String>,
    pub schedule_hours: i64,
    pub block_at: Severity,
}

fn list_of(m: &Map<String, Value>, k: &str) -> Option<Vec<String>> {
    m.get(k).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
}

pub fn settings(e: &Engine, p: Option<&Project>) -> Settings {
    let g = config::read(&config::global_path(e, NAME)).ok().flatten().map(|d| d.front).unwrap_or_default();
    let pr = p.and_then(|p| config::read(&config::project_path(Path::new(&p.path), NAME)).ok().flatten()).map(|d| d.front).unwrap_or_default();
    let mut ignore = list_of(&g, "ignore").unwrap_or_default();
    ignore.extend(list_of(&pr, "ignore").unwrap_or_default());
    Settings {
        checks: list_of(&pr, "checks").or_else(|| list_of(&g, "checks")).unwrap_or_else(|| CHECKS.iter().map(|c| c.to_string()).collect()),
        ignore,
        schedule_hours: pr.get("schedule_hours").or(g.get("schedule_hours")).and_then(|v| v.as_i64()).unwrap_or(24),
        block_at: pr.get("block_at").or(g.get("block_at")).and_then(|v| v.as_str()).and_then(Severity::parse).unwrap_or(Severity::High),
    }
}

// the scan ---------------------------------------------------------------------------------------------------------------

/// What a scan reads from outside: Docker, OSV, the listening sockets.
pub struct Io<'a> {
    pub cli: &'a dyn crate::containers::Cli,
    pub http: osv::Http<'a>,
    pub listeners: &'a dyn Fn() -> Vec<checks::Listener>,
}

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub at: i64,
    pub why: String,
    pub findings: Vec<Finding>,
    /// Checks that couldn't run, in words.
    pub errors: Vec<String>,
    pub ms: i64,
}

/// Projects being scanned now (one scan at a time per project).
static RUNNING: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Running(String);
impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.lock().unwrap_or_else(|e| e.into_inner()).retain(|x| x != &self.0);
    }
}

pub fn running(pid: &str) -> bool {
    RUNNING.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|x| x == pid)
}

/// Scans with the real Docker, OSV and sockets, and keeps the result.
pub fn scan(e: &Engine, p: &Project, why: &str, only: Option<&[String]>) -> Result<Report, String> {
    let io = Io { cli: e.containers.cli(), http: &osv::real_http, listeners: &checks::listeners };
    scan_with(e, p, why, only, &io)
}

pub fn scan_with(e: &Engine, p: &Project, why: &str, only: Option<&[String]>, io: &Io) -> Result<Report, String> {
    let key = format!("{}:{}", e.data.display(), p.id);
    {
        let mut g = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        if g.contains(&key) {
            return Err(format!("{} is being scanned already: its findings show when that scan ends.", p.name));
        }
        g.push(key.clone());
    }
    let _done = Running(key);
    let st = settings(e, Some(p));
    let wanted: Vec<String> = match only {
        Some(o) => o.iter().filter(|c| CHECKS.contains(&c.as_str())).cloned().collect(),
        None => st.checks.clone(),
    };
    let r = run_checks(e, p, &wanted, &st, io);
    let mut r = Report { why: why.into(), ..r };
    // A partial scan (some checks only) keeps the other checks' last findings.
    if only.is_some()
        && let Some(prev) = last(e, &p.id)
    {
        r.findings.extend(prev.findings.into_iter().filter(|f| !wanted.contains(&f.check)));
    }
    sort(&mut r.findings);
    announce(e, p, &r);
    save(e, &p.id, &r);
    Ok(r)
}

fn sort(v: &mut [Finding]) {
    v.sort_by(|a, b| b.severity.cmp(&a.severity).then(CHECKS.iter().position(|c| *c == a.check).cmp(&CHECKS.iter().position(|c| *c == b.check))).then(a.path.cmp(&b.path)).then(a.line.cmp(&b.line)));
}

fn run_checks(e: &Engine, p: &Project, wanted: &[String], st: &Settings, io: &Io) -> Report {
    let started = std::time::Instant::now();
    let root = Path::new(&p.path);
    let ign = st.ignore.clone();
    let skip = move |rel: &str| ign.iter().any(|g| checks::glob_match(g, rel));
    let on = |c: &str| wanted.iter().any(|w| w == c);
    let mut r = Report { at: crate::store::now(), ..Default::default() };
    if !root.is_dir() {
        r.errors.push(format!("The folder {} isn't there.", p.path));
        return r;
    }
    if on("secrets") {
        r.findings.extend(checks::secrets(root, &skip));
    }
    if on("history") {
        match checks::history(root, &skip) {
            Some(f) => r.findings.extend(f),
            None => r.errors.push("history: git couldn't read the history.".into()),
        }
    }
    if on("dotenv") {
        r.findings.extend(checks::dotenv(root, &skip));
    }
    if on("config") {
        r.findings.extend(checks::forge_configs(root));
    }
    if on("dependencies") {
        let deps = osv::deps_of(root, &skip);
        if !deps.is_empty() {
            match osv::check(&deps, io.http) {
                Ok(f) => r.findings.extend(f),
                Err(x) => r.errors.push(format!("dependencies: {x}")),
            }
        }
    }
    if on("ports") {
        let svcs: Vec<(String, u16)> = e.store.services(Some(&p.id)).into_iter().filter_map(|s| e.effective_port(&s).map(|port| (s.name.clone(), port))).collect();
        r.findings.extend(checks::ports(&svcs, &(io.listeners)()));
    }
    if on("ports") || on("images") {
        match checks::containers(io.cli, &p.id, on("ports"), on("images")) {
            Ok(f) => r.findings.extend(f),
            // No Docker is no finding: the project has no containers to check.
            Err(x) if x.to_lowercase().contains("not found") || x.to_lowercase().contains("no such file") => {}
            Err(x) => r.errors.push(format!("ports and images: Docker didn't answer ({})", x.lines().next().unwrap_or(""))),
        }
    }
    r.ms = started.elapsed().as_millis() as i64;
    r
}

/// New secrets (not in the last scan, not ignored): one event, which phone alerts read.
fn announce(e: &Engine, p: &Project, r: &Report) {
    let before: HashSet<String> = last(e, &p.id).map(|x| x.findings.into_iter().map(|f| f.fingerprint).collect()).unwrap_or_default();
    let ign = ignored(e, &p.id);
    let new: Vec<&Finding> = r.findings.iter().filter(|f| matches!(f.check.as_str(), "secrets" | "history" | "config") && !before.contains(&f.fingerprint) && !ign.contains(&f.fingerprint)).collect();
    if let Some(first) = new.first() {
        let more = if new.len() > 1 { format!(" and {} more", new.len() - 1) } else { String::new() };
        e.store.add_event("security.secret", Some(&p.id), Some("security"), &format!("{}: {} in {}{more}", p.name, first.title, first.path));
    }
}

fn save(e: &Engine, pid: &str, r: &Report) {
    let f = serde_json::to_string(&r.findings).unwrap_or_else(|_| "[]".into());
    let er = serde_json::to_string(&r.errors).unwrap_or_else(|_| "[]".into());
    let _ = e.store.with(|c| c.execute("INSERT OR REPLACE INTO security_scans(project_id, at, why, findings, errors, ms) VALUES(?, ?, ?, ?, ?, ?)", rusqlite::params![pid, r.at, r.why, f, er, r.ms]));
    e.bump();
}

fn finding_of(v: &Value) -> Option<Finding> {
    Some(Finding {
        check: v["check"].as_str()?.into(),
        rule: v["rule"].as_str()?.into(),
        severity: Severity::parse(v["severity"].as_str()?)?,
        title: v["title"].as_str().unwrap_or("").into(),
        path: v["path"].as_str().unwrap_or("").into(),
        line: v["line"].as_u64().unwrap_or(0) as usize,
        detail: v["detail"].as_str().unwrap_or("").into(),
        fingerprint: v["fingerprint"].as_str()?.into(),
        fix: v["fix"].as_str().map(String::from),
    })
}

/// The last scan of a project.
pub fn last(e: &Engine, pid: &str) -> Option<Report> {
    let row: Option<(i64, String, String, String, i64)> = e
        .store
        .with(|c| c.query_row("SELECT at, why, findings, errors, ms FROM security_scans WHERE project_id=?", [pid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))))
        .ok();
    let (at, why, f, er, ms) = row?;
    let findings = serde_json::from_str::<Vec<Value>>(&f).unwrap_or_default().iter().filter_map(finding_of).collect();
    Some(Report { at, why, findings, errors: serde_json::from_str(&er).unwrap_or_default(), ms })
}

pub fn ignored(e: &Engine, pid: &str) -> HashSet<String> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT fingerprint FROM security_ignored WHERE project_id=?")?;
            st.query_map([pid], |r| r.get::<_, String>(0))?.collect::<Result<HashSet<_>, _>>()
        })
        .unwrap_or_default()
}

pub fn set_ignored(e: &Engine, pid: &str, fingerprint: &str, title: &str, on: bool) -> Result<(), String> {
    if fingerprint.len() != 16 || !fingerprint.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("not a finding's fingerprint".into());
    }
    e.store
        .with(|c| {
            if on {
                c.execute("INSERT OR REPLACE INTO security_ignored(project_id, fingerprint, title, at) VALUES(?, ?, ?, ?)", rusqlite::params![pid, fingerprint, title, crate::store::now()])
            } else {
                c.execute("DELETE FROM security_ignored WHERE project_id=? AND fingerprint=?", rusqlite::params![pid, fingerprint])
            }
        })
        .map(|_| e.bump())
}

fn counts(fs: &[&Finding]) -> Value {
    let n = |s: Severity| fs.iter().filter(|f| f.severity == s).count();
    json!({"critical": n(Severity::Critical), "high": n(Severity::High), "medium": n(Severity::Medium), "low": n(Severity::Low)})
}

/// A scan for the window: every finding, ignored ones marked.
pub fn view(e: &Engine, pid: &str) -> Value {
    let ign = ignored(e, pid);
    let st = settings(e, e.store.project(pid).as_ref());
    match last(e, pid) {
        Some(r) => {
            let open: Vec<&Finding> = r.findings.iter().filter(|f| !ign.contains(&f.fingerprint)).collect();
            json!({
                "at": r.at, "why": r.why, "ms": r.ms, "errors": r.errors, "running": running_here(e, pid), "checks": st.checks,
                "counts": counts(&open), "ignoredCount": r.findings.len() - open.len(),
                "findings": r.findings.iter().map(|f| { let mut v = json!(f); v["ignored"] = json!(ign.contains(&f.fingerprint)); v }).collect::<Vec<_>>(),
            })
        }
        None => json!({"at": null, "running": running_here(e, pid), "checks": st.checks, "findings": [], "errors": [], "counts": counts(&[])}),
    }
}

fn running_here(e: &Engine, pid: &str) -> bool {
    running(&format!("{}:{pid}", e.data.display()))
}

/// What an agent gets: the open findings (never values), counts, errors.
fn agent_view(e: &Engine, pid: &str, r: &Report) -> Value {
    let ign = ignored(e, pid);
    let open: Vec<&Finding> = r.findings.iter().filter(|f| !ign.contains(&f.fingerprint)).collect();
    json!({"projectId": pid, "at": r.at, "counts": counts(&open), "ignored": r.findings.len() - open.len(), "errors": r.errors, "findings": open})
}

/// Every project's last scan.
pub fn summary(e: &Engine) -> Value {
    let mut total: Vec<Finding> = vec![];
    let projects: Vec<Value> = e
        .store
        .projects()
        .into_iter()
        .map(|p| {
            let ign = ignored(e, &p.id);
            match last(e, &p.id) {
                Some(r) => {
                    let open: Vec<Finding> = r.findings.into_iter().filter(|f| !ign.contains(&f.fingerprint)).collect();
                    let refs: Vec<&Finding> = open.iter().collect();
                    let top = open.first().map(|f| json!({"title": f.title, "path": f.path, "severity": f.severity}));
                    let v = json!({"id": p.id, "name": p.name, "at": r.at, "counts": counts(&refs), "errors": r.errors.len(), "top": top, "running": running_here(e, &p.id)});
                    total.extend(open);
                    v
                }
                None => json!({"id": p.id, "name": p.name, "at": null, "counts": counts(&[]), "errors": 0, "running": running_here(e, &p.id)}),
            }
        })
        .collect();
    let refs: Vec<&Finding> = total.iter().collect();
    json!({"projects": projects, "counts": counts(&refs)})
}

// the gate ---------------------------------------------------------------------------------------------------------------

/// Before a push or a deploy (`when`: `push`, `deploy`, `commit`): the quick checks (working-tree secrets, `.forge`
/// configs, env files committed to git; a push also the history it would send). Err: the findings at or above the
/// configured `block_at` that the person hasn't ignored. Always Ok while the package isn't installed.
pub fn gate(e: &Engine, project: &str, when: &str) -> Result<(), Vec<Finding>> {
    if !super::installed(e, NAME) {
        return Ok(());
    }
    let Some(p) = e.store.project(project) else { return Ok(()) };
    let st = settings(e, Some(&p));
    let root = Path::new(&p.path);
    let ign_paths = st.ignore.clone();
    let skip = move |rel: &str| ign_paths.iter().any(|g| checks::glob_match(g, rel));
    let mut found = checks::secrets(root, &skip);
    found.extend(checks::forge_configs(root));
    found.extend(checks::dotenv(root, &skip).into_iter().filter(|f| f.rule == "dotenv-committed"));
    if when == "push" {
        found.extend(checks::history(root, &skip).unwrap_or_default());
    }
    let ign = ignored(e, &p.id);
    let mut block: Vec<Finding> = found.into_iter().filter(|f| f.severity >= st.block_at && !ign.contains(&f.fingerprint)).collect();
    if block.is_empty() {
        return Ok(());
    }
    sort(&mut block);
    e.store.add_event("security.blocked", Some(&p.id), Some("security"), &format!("{}: {when} stopped: {} ({}){}", p.name, block[0].title, block[0].path, if block.len() > 1 { format!(" and {} more", block.len() - 1) } else { String::new() }));
    Err(block)
}

/// The gate's findings in one sentence (for an error).
pub fn gate_words(f: &[Finding]) -> String {
    let first: Vec<String> = f.iter().take(3).map(|x| format!("{} in {}{}", x.title, x.path, if x.line > 0 { format!(":{}", x.line) } else { String::new() })).collect();
    format!("Security check: {}{}. Move secrets to the vault, or ignore a finding in the project's Security tab.", first.join("; "), if f.len() > 3 { format!(" and {} more", f.len() - 3) } else { String::new() })
}

// HTTP -------------------------------------------------------------------------------------------------------------------

fn route(e: &Engine, m: &Method, seg: &[&str], b: &Value) -> Routed {
    let person = |what: &str| crate::authority::require_person(what).map_err(|x| (403, x));
    Some(match (m, seg) {
        (Method::Get, ["api", "security"]) => Ok(summary(e)),
        (Method::Get, ["api", "projects", id, "security"]) => e.project(id).map(|p| view(e, &p.id)).map_err(|x| (404, x)),
        (Method::Post, ["api", "projects", id, "security", "scan"]) => (|| {
            person("start a security scan here")?;
            let p = e.project(id).map_err(|x| (404, x))?;
            if running_here(e, &p.id) {
                return Ok(json!({"started": false, "running": true}));
            }
            let only: Option<Vec<String>> = b.get("checks").and_then(|v| v.as_array()).map(|x| x.iter().filter_map(|c| c.as_str().map(String::from)).collect());
            let e2 = e.clone();
            std::thread::spawn(move || {
                if let Err(x) = scan(&e2, &p, "you", only.as_deref()) {
                    e2.store.add_event("security.error", Some(&p.id), Some("security"), &x);
                }
            });
            // Let the scan mark itself running before the window asks again.
            std::thread::sleep(Duration::from_millis(50));
            Ok(json!({"started": true}))
        })(),
        (Method::Post, ["api", "projects", id, "security", "ignore"]) => (|| {
            person("ignore a security finding")?;
            let p = e.project(id).map_err(|x| (404, x))?;
            let fp = b["fingerprint"].as_str().ok_or((400, "`fingerprint` is required".to_string()))?;
            let title = last(e, &p.id).and_then(|r| r.findings.into_iter().find(|f| f.fingerprint == fp)).map(|f| format!("{} · {}", f.title, f.path)).unwrap_or_default();
            set_ignored(e, &p.id, fp, &title, b["ignore"].as_bool().unwrap_or(true)).map_err(|x| (400, x))?;
            Ok(view(e, &p.id))
        })(),
        (Method::Post, ["api", "projects", id, "security", "move-to-vault"]) => (|| {
            person("move env files into the vault")?;
            let p = e.project(id).map_err(|x| (404, x))?;
            move_to_vault(e, &p, &b["files"]).map_err(|x| (400, x))
        })(),
        _ => return None,
    })
}

/// Env files into the vault with the env files code (values sealed, the file kept in the vault and taken off disk,
/// `.gitignore` updated), then the dotenv findings again.
pub fn move_to_vault(e: &Engine, p: &Project, files: &Value) -> Result<Value, String> {
    use crate::ext::envplus::files::{self, Conflicts, MoveOpts};
    let reqs = files::reqs_from(e, p, files);
    if reqs.is_empty() {
        return Err("No env file to move.".into());
    }
    let out = files::move_files(e, p, &reqs, &MoveOpts { conflicts: Conflicts::KeepForge, gitignore: true, source: "you" });
    if let Some(mut r) = last(e, &p.id) {
        let st = settings(e, Some(p));
        let skip = |rel: &str| st.ignore.iter().any(|g| checks::glob_match(g, rel));
        r.findings.retain(|f| f.check != "dotenv");
        r.findings.extend(checks::dotenv(Path::new(&p.path), &skip));
        sort(&mut r.findings);
        save(e, &p.id, &r);
    }
    Ok(out)
}

// schedule ---------------------------------------------------------------------------------------------------------------

/// Every minute: a project never scanned (just added) is scanned, then any whose last scan is older than its
/// `schedule_hours`. One scan at a time. Ends when the package is uninstalled.
fn schedule_loop(e: &Engine, job: &super::Job) {
    if !job.sleep(Duration::from_secs(20)) {
        return;
    }
    while job.alive() {
        let now = crate::store::now();
        for p in e.store.projects() {
            if !job.alive() {
                return;
            }
            let st = settings(e, Some(&p));
            let why = match last(e, &p.id) {
                None => "added",
                Some(r) if st.schedule_hours > 0 && now - r.at > st.schedule_hours * 3_600_000 => "schedule",
                _ => continue,
            };
            let _ = scan(e, &p, why, None);
        }
        if !job.sleep(Duration::from_secs(60)) {
            return;
        }
    }
}

#[cfg(test)]
mod tests;
