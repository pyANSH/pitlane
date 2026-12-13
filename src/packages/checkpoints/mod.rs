//! Package `checkpoints` (PLAN-v5 §1.1): one switch per project, and "the app stopped working, go back to when it
//! worked and try again" in one button.
//!
//! A checkpoint is the project's folder as it is (a hidden git ref per repo, uncommitted and untracked files
//! included: `git.rs`), its env NAMES (never values; the vault keeps its own history), its manifest (services,
//! environment) and a copy of each of its databases (`db.rs`). It is taken every `every_minutes` while files change,
//! and before an agent run, a merge, a cleanup, a deploy and a restore ([`checkpoint_before`], for other packages).
//! It is marked **working** once every service stayed healthy (core health checks) for `working_after_minutes` with
//! the folder still as it was, **broken** when a service went down with the folder as it was.
//!
//! Going back ([`go_back`]): the folder as it is now is kept first (a checkpoint marked broken), the project stops,
//! the files and databases come back, it starts again and Forge watches its health; still red, the working checkpoint
//! before is offered. "Try again" ([`try_again`]) hands the change that broke it (the diff working -> broken, secrets
//! redacted) and the crash report to an agent ([`request_agent_task`]), which redoes it in its own worktree.
//!
//!   GET  /api/projects/:id/checkpoints                     settings, list, last working, the last go back / try again
//!   POST /api/projects/:id/checkpoints {note?}             one now
//!   PUT  /api/projects/:id/checkpoints/settings {enabled?, everyMinutes?, keepDays?, includeDatabases?}
//!   GET  /api/projects/:id/checkpoints/:cid/preview        what going back changes (cid: an id or `last-working`)
//!   POST /api/projects/:id/checkpoints/:cid/go-back        the person's (agents: MCP go_back, which asks)
//!   POST /api/projects/:id/checkpoints/try-again {working?, broken?}
//!   GET|PUT /api/checkpoints/settings                       the defaults (the package's config file)
//!
//! Settings: the defaults in the package's global config file; a project's own (`enabled`, `every_minutes`,
//! `keep_days`, `include_databases`) in `<repo>/.forge/checkpoints.md` front matter (committable, PLAN-v5 §0.4),
//! with table `checkpoint_projects` as their cache (read when the folder can't be). Rows from before the files are
//! written to them once ([`migrate_settings_to_files`]).
//!
//! MCP: `checkpoint`, `checkpoints`, `go_back` (asks the person, unless `preview: true`).

pub mod db;
pub mod git;
#[cfg(test)]
mod tests;

use super::{Check, Field, Kind, Migration, Package, Routed, UiHooks};
use crate::engine::Engine;
use crate::mcp::{arg, b, s, tool};
use crate::store::Project;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::Method;

pub struct Checkpoints;

const NAME: &str = "checkpoints";
/// Untracked files bigger than this are left out of a checkpoint.
const MAX_FILE_MB: u64 = 25;
/// The broken change handed to an agent: at most this much of the patch.
const PATCH_MAX: usize = 150_000;
/// After a go back, how long Forge waits for the project to turn healthy.
const RESTORE_WAIT: Duration = Duration::from_secs(90);
/// Files a dependency install writes: a folder that differs only in these is still the same.
const LOCK_FILES: &[&str] = &["package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lockb", "bun.lock", "Cargo.lock", "poetry.lock", "uv.lock", "Pipfile.lock", "go.sum", "Gemfile.lock", "composer.lock"];
/// Files whose change means the dependencies change.
const DEP_FILES: &[&str] = &[
    "package.json", "package-lock.json", "pnpm-lock.yaml", "yarn.lock", "bun.lockb", "bun.lock", "Cargo.toml", "Cargo.lock", "requirements.txt",
    "pyproject.toml", "poetry.lock", "uv.lock", "Pipfile.lock", "go.mod", "go.sum", "Gemfile", "Gemfile.lock", "composer.json", "composer.lock",
];

impl Package for Checkpoints {
    fn name(&self) -> &'static str {
        NAME
    }
    fn title(&self) -> &'static str {
        "Checkpoints"
    }
    fn summary(&self) -> &'static str {
        "One switch: Forge keeps the last working version; one button goes back to it and tries again."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "new_projects", kind: Kind::Bool, default: "true", about: "Keep checkpoints of a project nobody switched (the per-project switch wins)" },
            Field { key: "enabled", kind: Kind::Bool, default: "", about: "per project only (<repo>/.forge/checkpoints.md): keep checkpoints of this project; empty: new_projects decides" },
            Field { key: "every_minutes", kind: Kind::Int, default: "30", about: "minutes between checkpoints, taken only while files change" },
            Field { key: "keep_days", kind: Kind::Int, default: "7", about: "days a checkpoint is kept (the last working one always stays)" },
            Field { key: "include_databases", kind: Kind::Bool, default: "true", about: "copy the project's databases into each checkpoint" },
            Field { key: "working_after_minutes", kind: Kind::Int, default: "3", about: "minutes every service must stay healthy before a checkpoint counts as working" },
        ]
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration {
            id: "1",
            sql: "
CREATE TABLE IF NOT EXISTS checkpoint_points (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL, created_at INTEGER NOT NULL, reason TEXT NOT NULL,
  status TEXT NOT NULL DEFAULT 'pending', repos TEXT NOT NULL DEFAULT '[]', env_names TEXT NOT NULL DEFAULT '[]',
  manifest TEXT NOT NULL DEFAULT '{}', dbs TEXT NOT NULL DEFAULT '[]', summary TEXT NOT NULL DEFAULT '',
  decided_at INTEGER);
CREATE INDEX IF NOT EXISTS checkpoint_points_project ON checkpoint_points(project_id, created_at DESC);
CREATE TABLE IF NOT EXISTS checkpoint_projects (
  project_id TEXT PRIMARY KEY, enabled INTEGER, every_minutes INTEGER, keep_days INTEGER, include_databases INTEGER,
  last_at INTEGER, last_trees TEXT NOT NULL DEFAULT '{}', pruned_at INTEGER);
CREATE TABLE IF NOT EXISTS checkpoint_runs (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL, kind TEXT NOT NULL, started_at INTEGER NOT NULL, phase TEXT NOT NULL,
  done INTEGER NOT NULL DEFAULT 0, ok INTEGER, result TEXT NOT NULL DEFAULT '{}');
CREATE INDEX IF NOT EXISTS checkpoint_runs_project ON checkpoint_runs(project_id, started_at DESC);
",
        }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["checkpoint_points", "checkpoint_projects", "checkpoint_runs"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["checkpoint", "checkpoints", "go_back"]
    }
    fn tools(&self) -> Vec<Value> {
        let pid = s("project id");
        vec![
            tool("checkpoint", "Take a checkpoint of a project now: its files as they are (uncommitted and untracked too, as a hidden git ref; the branch, index and HEAD are not touched), env names, manifest and a copy of its databases. Take one before a risky change.", json!({"projectId": pid.clone(), "note": s("why, in a few words")}), &["projectId"]),
            tool("checkpoints", "A project's checkpoints, newest first: when, why, working / broken / pending, what they hold; the last working one; the last go back and its outcome.", json!({"projectId": pid.clone()}), &["projectId"]),
            tool("go_back", "Go back to a project's last working version (or a given checkpoint): Forge keeps the current state as a checkpoint first, restores files and databases, restarts the project and checks its health. It asks the person first. preview: true only says what would change (files, databases, dependencies).", json!({"projectId": pid, "checkpointId": s("a checkpoint id (default: the last working one)"), "preview": b("only show what would change")}), &["projectId"]),
        ]
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        let p = || arg(a, "projectId").ok_or_else(|| "`projectId` is required".to_string()).and_then(|id| e.project(id));
        Some(match name {
            "checkpoint" => p().and_then(|p| take(e, &p, &format!("by an agent{}", arg(a, "note").map(|n| format!(": {n}")).unwrap_or_default()), true)).map(|v| v.unwrap_or(json!({"skipped": "nothing to keep"}))),
            "checkpoints" => p().map(|p| overview(e, &p, 30)),
            "go_back" => p().and_then(|p| {
                let target = target(e, &p, arg(a, "checkpointId"))?;
                let pv = preview(e, &p, &target)?;
                if a.get("preview").and_then(|v| v.as_bool()) == Some(true) {
                    return Ok(pv);
                }
                if !crate::authority::is_person() {
                    return crate::approvals::ask_and_wait(e, ask_spec(&p, &target, &pv, a), crate::mcp::ASK_WAIT);
                }
                go_back(e, &p, &target.id)
            }),
            _ => return None,
        })
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "projects", _, "checkpoints", ..] | ["api", "checkpoints", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, b: &Value) -> Routed {
        use Method::*;
        let proj = |id: &str| e.project(id).map_err(|x| (404, x));
        let r = match (m, seg) {
            (Get, ["api", "checkpoints", "settings"]) => Ok(defaults_json(&defaults(e))),
            (Put, ["api", "checkpoints", "settings"]) => set_defaults(e, b).map_err(|x| (400, x)),
            (Get, ["api", "projects", id, "checkpoints"]) => proj(id).map(|p| overview(e, &p, 100)),
            (Post, ["api", "projects", id, "checkpoints"]) => proj(id).and_then(|p| {
                let note = b["note"].as_str().filter(|n| !n.is_empty()).map(|n| format!(": {n}")).unwrap_or_default();
                take(e, &p, &format!("by you{note}"), true).map(|v| v.unwrap_or(json!({"skipped": "nothing to keep"}))).map_err(|x| (400, x))
            }),
            (Put, ["api", "projects", id, "checkpoints", "settings"]) => proj(id).and_then(|p| set_settings(e, &p, b).map_err(|x| (400, x))),
            (Post, ["api", "projects", id, "checkpoints", "try-again"]) => proj(id).and_then(|p| try_again(e, &p, b["working"].as_str(), b["broken"].as_str()).map_err(|x| (400, x))),
            (Get, ["api", "projects", id, "checkpoints", cid, "preview"]) => proj(id).and_then(|p| target(e, &p, Some(cid)).and_then(|t| preview(e, &p, &t)).map_err(|x| (400, x))),
            (Post, ["api", "projects", id, "checkpoints", cid, "go-back"]) => proj(id).and_then(|p| target(e, &p, Some(cid)).and_then(|t| go_back(e, &p, &t.id)).map_err(|x| (400, x))),
            _ => return None,
        };
        Some(r)
    }
    fn background(&self, e: &Engine) {
        crate::health::subscribe("checkpoints", on_health);
        let (me, job) = (e.clone(), super::job(e, NAME));
        std::thread::spawn(move || {
            if !job.sleep(Duration::from_secs(30)) {
                return;
            }
            migrate_settings_to_files(&me);
            while job.alive() {
                tick(&me);
                if !job.sleep(Duration::from_secs(60)) {
                    return;
                }
            }
        });
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[], project_tab: Some("Checkpoints"), settings: Some("Checkpoints") }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["last-checkpoint", "go-back"]
    }
    fn checks(&self, _e: &Engine, _config: &Map<String, Value>) -> Vec<Check> {
        let mut c = std::process::Command::new("git");
        c.arg("--version");
        match crate::supervisor::run_capture(&mut c, Duration::from_secs(10)) {
            Ok((0, _)) => vec![Check::ok("git")],
            _ => vec![Check::fail("git", "git is not installed: checkpoints keep files with it")],
        }
    }
    #[cfg(feature = "ui")]
    fn settings_ui(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::checkpoints::settings(app, ui);
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::checkpoints::tab(app, ui, p);
    }
}

// settings ------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub every_minutes: i64,
    pub keep_days: i64,
    pub include_databases: bool,
    pub working_after_minutes: i64,
}

/// The defaults: the package's config file (global).
pub fn defaults(e: &Engine) -> Settings {
    let front = super::config::read(&super::config::global_path(e, NAME)).ok().flatten().map(|d| d.front).unwrap_or_default();
    let int = |k: &str, d: i64| front.get(k).and_then(|v| v.as_i64()).unwrap_or(d);
    let bool_ = |k: &str, d: bool| front.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
    Settings {
        enabled: bool_("new_projects", true),
        every_minutes: int("every_minutes", 30).clamp(5, 1440),
        keep_days: int("keep_days", 7).clamp(1, 365),
        include_databases: bool_("include_databases", true),
        working_after_minutes: int("working_after_minutes", 3).clamp(1, 120),
    }
}

fn defaults_json(s: &Settings) -> Value {
    json!({"newProjects": s.enabled, "everyMinutes": s.every_minutes, "keepDays": s.keep_days, "includeDatabases": s.include_databases, "workingAfterMinutes": s.working_after_minutes})
}

fn set_defaults(e: &Engine, b: &Value) -> Result<Value, String> {
    let p = super::get(NAME).ok_or("no checkpoints package")?;
    let path = super::config::global_path(e, NAME);
    let mut doc = super::config::read(&path)?.unwrap_or(super::frontmatter::Doc { front: super::config::defaults(p, "ready"), body: super::config::body_for(p, false) });
    for (k, key, lo, hi) in [("everyMinutes", "every_minutes", 5, 1440), ("keepDays", "keep_days", 1, 365), ("workingAfterMinutes", "working_after_minutes", 1, 120)] {
        if let Some(v) = b.get(k).filter(|v| !v.is_null()) {
            let n = v.as_i64().filter(|n| (lo..=hi).contains(n)).ok_or(format!("{k}: {lo} to {hi}"))?;
            doc.front.insert(key.into(), json!(n));
        }
    }
    for (k, key) in [("newProjects", "new_projects"), ("includeDatabases", "include_databases")] {
        if let Some(v) = b.get(k).filter(|v| !v.is_null()) {
            doc.front.insert(key.into(), json!(v.as_bool().ok_or(format!("{k}: true or false"))?));
        }
    }
    super::config::write(&path, p, &doc)?;
    e.bump();
    Ok(defaults_json(&defaults(e)))
}

/// A project's own settings (each None: the default): enabled, every_minutes, keep_days, include_databases.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Own {
    pub enabled: Option<bool>,
    pub every_minutes: Option<i64>,
    pub keep_days: Option<i64>,
    pub include_databases: Option<bool>,
}

impl Own {
    fn is_empty(&self) -> bool {
        *self == Own::default()
    }
}

/// `<repo>/.forge/checkpoints.md`: the project's own settings (committable).
pub fn project_file(p: &Project) -> PathBuf {
    super::config::project_path(&crate::platform::native_path(&p.path), NAME)
}

/// The project's file: Some(its settings) when it reads (a key of the wrong type counts as not set), None when there
/// is no file or it doesn't read.
fn own_from_file(p: &Project) -> Option<Own> {
    let doc = super::config::read(&project_file(p)).ok().flatten()?;
    let f = &doc.front;
    Some(Own {
        enabled: f.get("enabled").and_then(|v| v.as_bool()),
        every_minutes: f.get("every_minutes").and_then(|v| v.as_i64()).map(|n| n.clamp(5, 1440)),
        keep_days: f.get("keep_days").and_then(|v| v.as_i64()).map(|n| n.clamp(1, 365)),
        include_databases: f.get("include_databases").and_then(|v| v.as_bool()),
    })
}

fn own_from_cache(e: &Engine, project: &str) -> Option<Own> {
    type Row = (Option<i64>, Option<i64>, Option<i64>, Option<i64>);
    let (en, every, keep, dbs): Row = e
        .store
        .with(|c| c.query_row("SELECT enabled, every_minutes, keep_days, include_databases FROM checkpoint_projects WHERE project_id=?", [project], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))))
        .ok()?;
    Some(Own { enabled: en.map(|x| x != 0), every_minutes: every, keep_days: keep, include_databases: dbs.map(|x| x != 0) })
}

/// The cache follows the file (written only when it differs).
fn cache(e: &Engine, project: &str, own: &Own) {
    if own_from_cache(e, project).unwrap_or_default() == *own {
        return;
    }
    let _ = e.store.with(|c| {
        c.execute("INSERT OR IGNORE INTO checkpoint_projects(project_id) VALUES(?)", [project])?;
        c.execute(
            "UPDATE checkpoint_projects SET enabled=?, every_minutes=?, keep_days=?, include_databases=? WHERE project_id=?",
            rusqlite::params![own.enabled.map(i64::from), own.every_minutes, own.keep_days, own.include_databases.map(i64::from), project],
        )
    });
}

/// Writes the project's own settings into its file (other keys and the body kept; made when missing).
fn write_own(p: &Project, own: &Own, log: &str) -> Result<(), String> {
    let pkg = super::get(NAME).ok_or("no checkpoints package")?;
    let path = project_file(p);
    let mut doc = super::config::read(&path)?.unwrap_or_else(|| {
        let mut front = Map::new();
        front.insert("package".into(), json!(NAME));
        front.insert("version".into(), json!(pkg.version()));
        front.insert("status".into(), json!("ready"));
        super::frontmatter::Doc {
            front,
            body: format!("# Checkpoints\n\nThis project's own checkpoint settings: Forge reads them, the Checkpoints tab changes them. A key left out (or null) takes the default from Forge's Settings > Checkpoints. Never a secret value here.\n\n## Log\n\n- {} made by Forge.\n", super::config::today()),
        }
    });
    for (k, v) in [("enabled", own.enabled.map(|x| json!(x))), ("every_minutes", own.every_minutes.map(|x| json!(x))), ("keep_days", own.keep_days.map(|x| json!(x))), ("include_databases", own.include_databases.map(|x| json!(x)))] {
        match v {
            Some(v) => {
                doc.front.insert(k.into(), v);
            }
            None => {
                doc.front.remove(k);
            }
        }
    }
    super::config::log_line(&mut doc, log);
    super::config::write(&path, pkg, &doc)
}

/// Engines whose rows were moved to files (once per engine; recorded in `_migrations` too).
static MIGRATED: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
const FILES_MIGRATION: &str = "pkg:checkpoints:settings-files";

/// Once: every project's settings row from before the files becomes its `.forge/checkpoints.md` (a file already
/// there wins; a folder that isn't there keeps its row, read as the cache). The number of files written.
pub fn migrate_settings_to_files(e: &Engine) -> usize {
    {
        let mut m = MIGRATED.lock().unwrap();
        if m.contains(&e.data) {
            return 0;
        }
        m.push(e.data.clone());
    }
    let done = e.store.with(|c| c.query_row("SELECT count(*) FROM _migrations WHERE name=?", [FILES_MIGRATION], |r| r.get::<_, i64>(0))).unwrap_or(0) > 0;
    if done {
        return 0;
    }
    let ids: Vec<String> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT project_id FROM checkpoint_projects WHERE enabled IS NOT NULL OR every_minutes IS NOT NULL OR keep_days IS NOT NULL OR include_databases IS NOT NULL")?;
            st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default();
    let mut n = 0;
    for id in ids {
        let (Some(p), Some(own)) = (e.store.project(&id), own_from_cache(e, &id)) else { continue };
        if !crate::platform::native_path(&p.path).is_dir() || project_file(&p).exists() {
            continue;
        }
        if write_own(&p, &own, "settings moved here from Forge's database").is_ok() {
            n += 1;
        }
    }
    let _ = e.store.with(|c| c.execute("INSERT OR IGNORE INTO _migrations(name, at) VALUES(?, ?)", rusqlite::params![FILES_MIGRATION, crate::store::now()]));
    n
}

/// A project's own settings: its file; without one, nothing of its own (the cache is cleared); a folder that can't be
/// read (gone, a drive not there): the cache.
pub fn own(e: &Engine, p: &Project) -> Own {
    migrate_settings_to_files(e);
    match own_from_file(p) {
        Some(o) => {
            cache(e, &p.id, &o);
            o
        }
        None if crate::platform::native_path(&p.path).is_dir() => {
            cache(e, &p.id, &Own::default());
            Own::default()
        }
        None => own_from_cache(e, &p.id).unwrap_or_default(),
    }
}

/// A project's settings: its own where it has them, else the defaults.
pub fn settings(e: &Engine, project: &str) -> Settings {
    let d = defaults(e);
    let o = match e.store.project(project) {
        Some(p) => own(e, &p),
        None => own_from_cache(e, project).unwrap_or_default(),
    };
    Settings {
        enabled: o.enabled.unwrap_or(d.enabled),
        every_minutes: o.every_minutes.unwrap_or(d.every_minutes),
        keep_days: o.keep_days.unwrap_or(d.keep_days),
        include_databases: o.include_databases.unwrap_or(d.include_databases),
        working_after_minutes: d.working_after_minutes,
    }
}

fn settings_json(e: &Engine, project: &str) -> Value {
    let s = settings(e, project);
    json!({"enabled": s.enabled, "everyMinutes": s.every_minutes, "keepDays": s.keep_days, "includeDatabases": s.include_databases, "workingAfterMinutes": s.working_after_minutes})
}

fn set_settings(e: &Engine, p: &Project, b: &Value) -> Result<Value, String> {
    let get_int = |k: &str, lo: i64, hi: i64| -> Result<Option<i64>, String> {
        match b.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_i64().filter(|n| (lo..=hi).contains(n)).map(Some).ok_or(format!("{k}: {lo} to {hi}")),
        }
    };
    let get_bool = |k: &str| -> Result<Option<bool>, String> {
        match b.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v.as_bool().map(Some).ok_or(format!("{k}: true or false")),
        }
    };
    let (en, every, keep, dbs) = (get_bool("enabled")?, get_int("everyMinutes", 5, 1440)?, get_int("keepDays", 1, 365)?, get_bool("includeDatabases")?);
    let was = settings(e, &p.id).enabled;
    let mut o = own(e, p);
    o.enabled = en.or(o.enabled);
    o.every_minutes = every.or(o.every_minutes);
    o.keep_days = keep.or(o.keep_days);
    o.include_databases = dbs.or(o.include_databases);
    if !o.is_empty() || project_file(p).exists() {
        write_own(p, &o, "settings changed in Forge")?;
    }
    cache(e, &p.id, &o);
    let now = settings(e, &p.id).enabled;
    if now != was {
        e.store.add_event("checkpoint.settings", Some(&p.id), Some(&format!("project:{}", p.id)), &format!("{}: checkpoints {}", p.name, if now { "on" } else { "off" }));
    }
    e.bump();
    Ok(settings_json(e, &p.id))
}

// taking one ----------------------------------------------------------------------------------------------------------

/// The project's repos: its folder's own (or the one it sits in) and any service folder that is a repo of its own.
/// (path, path relative to the project folder).
pub fn repos(e: &Engine, p: &Project) -> Vec<(PathBuf, String)> {
    let root = crate::platform::native_path(&p.path);
    let mut dirs = vec![root.clone()];
    for s in e.store.services(Some(&p.id)) {
        let d = root.join(&s.cwd);
        if d.is_dir() && !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    let canon = |x: &Path| x.canonicalize().unwrap_or_else(|_| x.to_path_buf());
    let mut out: Vec<(PathBuf, String)> = vec![];
    for d in dirs {
        let Some(top) = git::toplevel(&d) else { continue };
        if out.iter().any(|(x, _)| canon(x) == canon(&top)) {
            continue;
        }
        let rel = canon(&top).strip_prefix(canon(&root)).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| ".".into());
        out.push((top, if rel.is_empty() { ".".into() } else { rel }));
    }
    out
}

/// `20261213T101500Z-1a2b3c`: sorts by time, a valid ref name.
fn new_id(at_ms: i64) -> String {
    let secs = at_ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let (y, m, d) = civil(days);
    let r = secs.rem_euclid(86_400);
    format!("{y:04}{m:02}{d:02}T{:02}{:02}{:02}Z-{}", r / 3600, r % 3600 / 60, r % 60, crate::vault::hex(&crate::vault::random_bytes::<3>()))
}

/// Days since 1970-01-01 -> (year, month, day).
fn civil(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// One at a time per project (a take, a go back).
fn project_lock(project: &str) -> Arc<Mutex<()>> {
    static LOCKS: Mutex<Option<HashMap<String, Arc<Mutex<()>>>>> = Mutex::new(None);
    let mut g = LOCKS.lock().unwrap_or_else(|p| p.into_inner());
    g.get_or_insert_with(HashMap::new).entry(project.to_string()).or_default().clone()
}

fn dump_dir(e: &Engine, project: &str, id: &str) -> PathBuf {
    e.data.join("checkpoints").join(crate::store::slug(project)).join(id)
}

fn last_trees(e: &Engine, project: &str) -> Map<String, Value> {
    e.store
        .with(|c| c.query_row("SELECT last_trees FROM checkpoint_projects WHERE project_id=?", [project], |r| r.get::<_, String>(0)))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Takes a checkpoint of the project. `force: false` (the interval) skips it when no file changed since the last
/// one: Ok(None). Err when there is nothing it could keep (no git repo and no database).
pub fn take(e: &Engine, p: &Project, reason: &str, force: bool) -> Result<Option<Value>, String> {
    let lock = project_lock(&p.id);
    let _one = lock.lock().unwrap_or_else(|x| x.into_inner());
    take_locked(e, p, reason, force, "pending")
}

fn take_locked(e: &Engine, p: &Project, reason: &str, force: bool, status: &str) -> Result<Option<Value>, String> {
    let set = settings(e, &p.id);
    let rs = repos(e, p);
    let mut snaps = vec![];
    for (path, rel) in &rs {
        snaps.push((path.clone(), rel.clone(), git::folder_tree(path, MAX_FILE_MB * 1024 * 1024)?));
    }
    let trees: Map<String, Value> = snaps.iter().map(|(_, rel, s)| (rel.clone(), json!(s.tree))).collect();
    if !force && !trees.is_empty() && trees == last_trees(e, &p.id) {
        return Ok(None);
    }
    // The interval never starts a stopped database container just to copy it.
    let kinds: Vec<String> = if set.include_databases { db::databases(e, &p.id).into_iter().filter(|k| force || e.containers.is_running(k)).collect() } else { vec![] };
    if rs.is_empty() && kinds.is_empty() {
        return Err(format!("{} is not a git repository and has no database Forge copies: nothing to keep", p.name));
    }
    let now = crate::store::now();
    let id = new_id(now);
    let mut repos_json = vec![];
    let mut left_out = vec![];
    for (path, rel, snap) in &snaps {
        let sha = git::commit(path, snap, &id, &format!("Forge checkpoint ({reason}) on {}", snap.branch), now)?;
        repos_json.push(json!({"rel": rel, "path": path.to_string_lossy(), "sha": sha, "tree": snap.tree, "base": snap.base, "branch": snap.branch}));
        left_out.extend(snap.left_out.iter().map(|f| if rel == "." { f.clone() } else { format!("{rel}/{f}") }));
    }
    let mut dbs = vec![];
    if !kinds.is_empty() {
        let dir = dump_dir(e, &p.id, &id);
        crate::store::private_dir(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let d = db::dumper(e);
        for k in kinds {
            dbs.push(match d.dump(e, &p.id, &k, &dir) {
                Ok(file) => json!({"kind": k, "file": file, "bytes": std::fs::metadata(dir.join(&file)).map(|m| m.len()).unwrap_or(0)}),
                Err(x) => json!({"kind": k, "error": x}),
            });
        }
    }
    let env_names = crate::health::env_names(e, &p.id, &p.run_env);
    let manifest = json!({
        "environment": p.run_env,
        "services": e.store.services(Some(&p.id)).into_iter().map(|s| json!({"name": s.name, "command": s.command, "cwd": s.cwd, "port": s.port})).collect::<Vec<_>>(),
    });
    let changed: usize = snaps.iter().filter_map(|(path, _, s)| s.base.as_ref().and_then(|b| git::changes(path, b, &s.tree).ok()).map(|c| c.len())).sum();
    let mut summary = if rs.is_empty() { "databases only (not a git repository)".to_string() } else if changed == 0 { "same as the last commit".to_string() } else { format!("{changed} file{} not committed", if changed == 1 { "" } else { "s" }) };
    let copied = dbs.iter().filter(|d| d["error"].is_null()).count();
    if copied > 0 {
        summary.push_str(&format!(", {copied} database{}", if copied == 1 { "" } else { "s" }));
    }
    if dbs.iter().any(|d| !d["error"].is_null()) {
        summary.push_str(", a database copy failed");
    }
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO checkpoint_points(id, project_id, created_at, reason, status, repos, env_names, manifest, dbs, summary, decided_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![id, p.id, now, reason, status, json!(repos_json).to_string(), json!(env_names).to_string(), manifest.to_string(), json!(dbs).to_string(), summary, (status != "pending").then_some(now)],
            )?;
            c.execute("INSERT OR IGNORE INTO checkpoint_projects(project_id) VALUES(?)", [&p.id])?;
            c.execute("UPDATE checkpoint_projects SET last_at=?, last_trees=? WHERE project_id=?", rusqlite::params![now, Value::Object(trees).to_string(), p.id])
        })
        .map_err(|x| x.to_string())?;
    e.store.add_event("checkpoint.taken", Some(&p.id), Some(&format!("checkpoint:{id}")), &format!("{}: checkpoint ({reason}): {summary}", p.name));
    e.bump();
    let mut v = get(e, &id).ok_or("the checkpoint was not stored")?;
    if !left_out.is_empty() {
        v["leftOut"] = json!(left_out);
    }
    Ok(Some(v))
}

/// For other packages: a checkpoint before something that may break the project (`reason`: "agent run", "merge",
/// "cleanup", "deploy", ...). Ok(None) when the package isn't installed or the project's checkpoints are off.
#[allow(dead_code)] // called by the worktrees, cleanup, deploy and agents packages as they are built
pub fn checkpoint_before(e: &Engine, project: &str, reason: &str) -> Result<Option<Value>, String> {
    if !super::installed(e, NAME) {
        return Ok(None);
    }
    let p = e.project(project)?;
    if !settings(e, &p.id).enabled {
        return Ok(None);
    }
    take(e, &p, &format!("before {reason}"), true)
}

/// For the worktrees package: fills `into`'s own Postgres database (a worktree instance's tenant) from the newest
/// checkpoint of `from` that holds a Postgres copy (a working one first). Only Postgres: MySQL and Mongo copies name
/// their source database inside, so replaying them elsewhere would touch the source. A note for the answer.
pub fn seed_database(e: &Engine, from: &str, into: &str) -> Result<String, String> {
    if !super::installed(e, NAME) {
        return Err("the Checkpoints package is not installed".into());
    }
    let has_pg = |t: &Point| t.dbs.iter().any(|d| d["error"].is_null() && d["kind"].as_str().is_some_and(|k| crate::containers::split_kind(k).0 == "postgres"));
    let all = list(e, from, 200);
    let t = all.iter().find(|t| t.status == "working" && has_pg(t)).or_else(|| all.iter().find(|t| has_pg(t))).ok_or("no checkpoint of it holds a Postgres copy yet")?;
    let d = t.dbs.iter().find(|d| d["error"].is_null() && d["kind"].as_str().is_some_and(|k| crate::containers::split_kind(k).0 == "postgres")).ok_or("no Postgres copy")?;
    let kind = d["kind"].as_str().unwrap_or("");
    let file = dump_dir(e, from, &t.id).join(d["file"].as_str().unwrap_or(""));
    db::dumper(e).restore(e, into, kind, &file)?;
    Ok(format!("Seeded its database from checkpoint {} ({}).", t.id, ago_words(t.at)))
}

// reading ---------------------------------------------------------------------------------------------------------------

/// A stored checkpoint.
#[derive(Clone, Debug)]
pub struct Point {
    pub id: String,
    pub project: String,
    pub at: i64,
    pub reason: String,
    pub status: String,
    pub repos: Vec<Value>,
    pub env_names: Value,
    pub manifest: Value,
    pub dbs: Vec<Value>,
    pub summary: String,
}

const COLS: &str = "id, project_id, created_at, reason, status, repos, env_names, manifest, dbs, summary";

fn point_of(r: &rusqlite::Row) -> rusqlite::Result<Point> {
    let j = |s: String| serde_json::from_str::<Value>(&s).unwrap_or(Value::Null);
    Ok(Point {
        id: r.get(0)?,
        project: r.get(1)?,
        at: r.get(2)?,
        reason: r.get(3)?,
        status: r.get(4)?,
        repos: j(r.get(5)?).as_array().cloned().unwrap_or_default(),
        env_names: j(r.get(6)?),
        manifest: j(r.get(7)?),
        dbs: j(r.get(8)?).as_array().cloned().unwrap_or_default(),
        summary: r.get(9)?,
    })
}

impl Point {
    pub fn view(&self) -> Value {
        json!({
            "id": self.id, "projectId": self.project, "at": self.at, "reason": self.reason, "status": self.status, "summary": self.summary,
            "repos": self.repos.iter().map(|r| json!({"rel": r["rel"], "branch": r["branch"], "sha": r["sha"], "ref": format!("{}/{}", git::REFS, self.id)})).collect::<Vec<_>>(),
            "envNames": self.env_names, "services": self.manifest["services"], "environment": self.manifest["environment"],
            "databases": self.dbs.iter().map(|d| json!({"kind": d["kind"], "bytes": d["bytes"], "error": d["error"]})).collect::<Vec<_>>(),
        })
    }
}

pub fn point(e: &Engine, id: &str) -> Option<Point> {
    e.store.with(|c| c.query_row(&format!("SELECT {COLS} FROM checkpoint_points WHERE id=?"), [id], point_of)).ok()
}

pub fn get(e: &Engine, id: &str) -> Option<Value> {
    point(e, id).map(|p| p.view())
}

/// A project's checkpoints, newest first.
pub fn list(e: &Engine, project: &str, limit: usize) -> Vec<Point> {
    e.store
        .with(|c| {
            let mut st = c.prepare(&format!("SELECT {COLS} FROM checkpoint_points WHERE project_id=? ORDER BY created_at DESC, id DESC LIMIT ?"))?;
            st.query_map(rusqlite::params![project, limit as i64], point_of)?.collect()
        })
        .unwrap_or_default()
}

/// The newest working checkpoint (older than `before` when given).
pub fn last_working(e: &Engine, project: &str, before: Option<i64>) -> Option<Point> {
    e.store
        .with(|c| {
            c.query_row(
                &format!("SELECT {COLS} FROM checkpoint_points WHERE project_id=? AND status='working' AND created_at < ? ORDER BY created_at DESC, id DESC LIMIT 1"),
                rusqlite::params![project, before.unwrap_or(i64::MAX)],
                point_of,
            )
        })
        .ok()
}

fn set_status(e: &Engine, id: &str, status: &str) {
    let _ = e.store.with(|c| c.execute("UPDATE checkpoint_points SET status=?, decided_at=? WHERE id=?", rusqlite::params![status, crate::store::now(), id]));
}

/// The checkpoint an id names (`last-working` or empty: the last working one).
fn target(e: &Engine, p: &Project, id: Option<&str>) -> Result<Point, String> {
    match id.filter(|x| !x.is_empty() && *x != "last-working") {
        Some(id) => point(e, id).filter(|x| x.project == p.id).ok_or_else(|| format!("{} has no checkpoint {id}", p.name)),
        None => last_working(e, &p.id, None).ok_or_else(|| format!("{} has no working checkpoint yet: one counts as working once the app stayed healthy a few minutes after it", p.name)),
    }
}

fn last_run(e: &Engine, project: &str, kind: &str) -> Option<Value> {
    e.store
        .with(|c| {
            c.query_row(
                "SELECT id, kind, started_at, phase, done, ok, result FROM checkpoint_runs WHERE project_id=? AND kind=? ORDER BY started_at DESC LIMIT 1",
                rusqlite::params![project, kind],
                |r| {
                    Ok(json!({"id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?, "startedAt": r.get::<_, i64>(2)?, "phase": r.get::<_, String>(3)?,
                        "done": r.get::<_, i64>(4)? != 0, "ok": r.get::<_, Option<i64>>(5)?.map(|x| x != 0), "result": serde_json::from_str::<Value>(&r.get::<_, String>(6)?).unwrap_or(Value::Null)}))
                },
            )
        })
        .ok()
}

/// What the window's tab and `checkpoints` show.
pub fn overview(e: &Engine, p: &Project, limit: usize) -> Value {
    json!({
        "projectId": p.id, "settings": settings_json(e, &p.id), "health": e.health.project(&p.id).word(),
        "lastWorking": last_working(e, &p.id, None).map(|x| x.view()),
        "checkpoints": list(e, &p.id, limit).iter().map(Point::view).collect::<Vec<_>>(),
        "goBack": last_run(e, &p.id, "go-back"), "tryAgain": last_run(e, &p.id, "try-again").map(|mut r| {
            // The brief is long: the window asks for it when it shows it.
            if let Some(o) = r["result"].as_object_mut() { o.remove("brief"); }
            r
        }),
    })
}

// going back --------------------------------------------------------------------------------------------------------------

/// What going back to `t` changes now: files (added / changed / removed), databases put back, dependency files.
pub fn preview(e: &Engine, p: &Project, t: &Point) -> Result<Value, String> {
    let mut files = vec![];
    let mut deps = vec![];
    for r in &t.repos {
        let path = PathBuf::from(r["path"].as_str().unwrap_or(""));
        let rel = r["rel"].as_str().unwrap_or(".");
        let sha = r["sha"].as_str().unwrap_or("");
        if !path.is_dir() || !git::has_ref(&path, &t.id) {
            return Err(format!("the files of checkpoint {} are gone from {}", t.id, path.display()));
        }
        let now = git::folder_tree(&path, MAX_FILE_MB * 1024 * 1024)?;
        for c in git::changes(&path, &now.tree, sha)? {
            let shown = if rel == "." { c.path.clone() } else { format!("{rel}/{}", c.path) };
            let base = c.path.rsplit('/').next().unwrap_or(&c.path);
            if DEP_FILES.contains(&base) {
                deps.push(shown.clone());
            }
            files.push(json!({"status": match c.status { 'A' => "added", 'D' => "removed", _ => "changed" }, "path": shown}));
        }
    }
    let databases: Vec<Value> = t.dbs.iter().filter(|d| d["error"].is_null() && d["file"].is_string()).map(|d| d["kind"].clone()).collect();
    let now_names = crate::health::env_names(e, &p.id, &p.run_env);
    let then: Vec<String> = t.env_names.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    let mut lines = vec![];
    lines.push(match files.len() {
        0 => "No file changes".to_string(),
        1 => "1 file changes".to_string(),
        n => format!("{n} files change"),
    });
    if !databases.is_empty() {
        lines.push(format!("Databases put back as they were: {}", databases.iter().filter_map(|d| d.as_str()).collect::<Vec<_>>().join(", ")));
    }
    if !deps.is_empty() {
        lines.push(format!("Dependencies change ({}): they install again at the start", deps.join(", ")));
    }
    let missing: Vec<&String> = then.iter().filter(|n| !now_names.contains(n)).collect();
    if !missing.is_empty() {
        lines.push(format!("It used keys you don't have now: {}", missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")));
    }
    let shown: Vec<Value> = files.iter().take(30).cloned().collect();
    Ok(json!({"checkpoint": t.view(), "lines": lines, "files": shown, "fileCount": files.len(), "databases": databases, "deps": deps}))
}

fn ask_spec(p: &Project, t: &Point, pv: &Value, a: &Value) -> crate::approvals::Spec {
    let mut sp = crate::approvals::Spec::new("checkpoint", &format!("take {} back to the checkpoint of {}", p.name, ago_words(t.at)));
    sp.project = Some(p.id.clone());
    sp.target = t.id.clone();
    sp.lines.push(format!("{} ({}, {})", t.summary, t.reason, t.status));
    for l in pv["lines"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        sp.lines.push(l.to_string());
    }
    sp.lines.push("How it is now is kept as a checkpoint first.".into());
    sp.action = crate::approvals::Action::Tool { name: "go_back".into(), args: a.clone() };
    sp
}

fn ago_words(at: i64) -> String {
    let m = (crate::store::now() - at).max(0) / 60_000;
    match m {
        0 => "just now".into(),
        1..=59 => format!("{m} min ago"),
        60..=1439 => format!("{} h ago", m / 60),
        _ => format!("{} days ago", m / 1440),
    }
}

fn run_update(e: &Engine, id: &str, phase: &str, done: Option<(bool, &Value)>) {
    let _ = e.store.with(|c| match done {
        Some((ok, result)) => c.execute("UPDATE checkpoint_runs SET phase=?, done=1, ok=?, result=? WHERE id=?", rusqlite::params![phase, ok as i64, result.to_string(), id]),
        None => c.execute("UPDATE checkpoint_runs SET phase=? WHERE id=?", rusqlite::params![phase, id]),
    });
    e.bump();
}

/// Goes back to checkpoint `id`: answers at once (`{runId, saved}`); the work runs on (the run's phase and outcome
/// are in `overview().goBack`). The person's (the window, or `go_back` after their Allow).
pub fn go_back(e: &Engine, p: &Project, id: &str) -> Result<Value, String> {
    let t = point(e, id).filter(|x| x.project == p.id).ok_or_else(|| format!("{} has no checkpoint {id}", p.name))?;
    if last_run(e, &p.id, "go-back").is_some_and(|r| r["done"] == false && crate::store::now() - r["startedAt"].as_i64().unwrap_or(0) < 600_000) {
        return Err("Forge is already going back on this project".into());
    }
    let run = format!("run-{}", new_id(crate::store::now()));
    e.store
        .with(|c| c.execute("INSERT INTO checkpoint_runs(id, project_id, kind, started_at, phase, result) VALUES(?,?,?,?,?,?)", rusqlite::params![run, p.id, "go-back", crate::store::now(), "saving", json!({"target": t.id}).to_string()]))
        .map_err(|x| x.to_string())?;
    let caller = crate::authority::caller();
    let (me, p2, run2) = (e.clone(), p.clone(), run.clone());
    let h = std::thread::spawn(move || crate::authority::with_caller(caller, || go_back_run(&me, &p2, &t, &run2)));
    // Tests wait for the outcome; the window and agents read it from the overview.
    if cfg!(test) {
        let _ = h.join();
    }
    Ok(json!({"runId": run, "target": id, "state": "going back"}))
}

fn go_back_run(e: &Engine, p: &Project, t: &Point, run: &str) {
    let lock = project_lock(&p.id);
    let _one = lock.lock().unwrap_or_else(|x| x.into_inner());
    let fail = |phase: &str, why: String| {
        e.store.add_event("checkpoint.go-back-failed", Some(&p.id), Some(&format!("checkpoint:{}", t.id)), &format!("{}: going back failed ({phase}): {why}", p.name));
        run_update(e, run, phase, Some((false, &json!({"target": t.id, "error": why}))));
    };
    // How it is now, first: kept as broken.
    let saved = match take_locked(e, p, "before going back", true, "broken") {
        Ok(v) => v.and_then(|v| v["id"].as_str().map(String::from)),
        Err(x) => return fail("saving", x),
    };
    let was_running = e.any_running(&p.id);
    if was_running {
        run_update(e, run, "stopping", None);
        if let Err(x) = e.stop(&p.id, None) {
            return fail("stopping", x);
        }
    }
    run_update(e, run, "files", None);
    let saved_point = saved.as_deref().and_then(|s| point(e, s));
    for r in &t.repos {
        let path = PathBuf::from(r["path"].as_str().unwrap_or(""));
        let sha = r["sha"].as_str().unwrap_or("");
        // The tree it has now: the one just saved, else read again.
        let cur = saved_point.as_ref().and_then(|sp| sp.repos.iter().find(|x| x["path"] == r["path"]).and_then(|x| x["tree"].as_str().map(String::from)));
        let cur = match cur {
            Some(c) => c,
            None => match git::folder_tree(&path, MAX_FILE_MB * 1024 * 1024) {
                Ok(s) => s.tree,
                Err(x) => return fail("files", x),
            },
        };
        if let Err(x) = git::restore(&path, &cur, sha) {
            return fail("files", x);
        }
    }
    let dbs: Vec<&Value> = t.dbs.iter().filter(|d| d["error"].is_null() && d["file"].is_string()).collect();
    if !dbs.is_empty() {
        run_update(e, run, "databases", None);
        let d = db::dumper(e);
        for x in dbs {
            let kind = x["kind"].as_str().unwrap_or("");
            let file = dump_dir(e, &p.id, &t.id).join(x["file"].as_str().unwrap_or(""));
            if let Err(m) = d.restore(e, &p.id, kind, &file) {
                return fail("databases", format!("{kind}: {m}"));
            }
        }
    }
    // The trees it now holds: the next interval checkpoint compares against them.
    let trees: Map<String, Value> = t.repos.iter().map(|r| (r["rel"].as_str().unwrap_or(".").to_string(), r["tree"].clone())).collect();
    let _ = e.store.with(|c| c.execute("UPDATE checkpoint_projects SET last_trees=? WHERE project_id=?", rusqlite::params![Value::Object(trees).to_string(), p.id]));
    let mut result = json!({"target": t.id, "saved": saved, "started": was_running});
    let mut ok = true;
    if was_running {
        run_update(e, run, "starting", None);
        if let Err(x) = e.start(&p.id, None, None) {
            return fail("starting", x);
        }
        run_update(e, run, "checking", None);
        let level = wait_healthy(e, &p.id, RESTORE_WAIT);
        result["health"] = json!(level.word());
        ok = level == crate::health::Level::Healthy;
        if !ok {
            // Still red: offer the working one before.
            result["offer"] = json!(last_working(e, &p.id, Some(t.at)).map(|x| x.view()));
        }
    }
    e.store.add_event(
        "checkpoint.restored",
        Some(&p.id),
        Some(&format!("checkpoint:{}", t.id)),
        &format!("{}: back to the checkpoint of {}{}", p.name, ago_words(t.at), if ok { "" } else { "; still not healthy" }),
    );
    run_update(e, run, "done", Some((ok, &result)));
}

/// Waits until the project is healthy for a few seconds in a row, it is down, or `max` passed: its level then.
fn wait_healthy(e: &Engine, project: &str, max: Duration) -> crate::health::Level {
    use crate::health::Level;
    let end = Instant::now() + max;
    let mut healthy_at: Option<Instant> = None;
    loop {
        crate::health::tick(e);
        let l = e.health.project(project);
        match l {
            Level::Healthy => {
                let at = *healthy_at.get_or_insert_with(Instant::now);
                if at.elapsed() >= Duration::from_secs(if cfg!(test) { 1 } else { 10 }) {
                    return l;
                }
            }
            Level::Down if Instant::now() + max / 2 > end => return l,
            _ => healthy_at = None,
        }
        if Instant::now() >= end {
            return l;
        }
        std::thread::sleep(Duration::from_millis(if cfg!(test) { 200 } else { 2000 }));
    }
}

// try again -----------------------------------------------------------------------------------------------------------

/// Hands the change that broke the project (the diff from the working checkpoint to the broken one, secrets
/// redacted) and its crash report to an agent, to redo in its own worktree. `working` / `broken` default to the last
/// working checkpoint and the newest broken one after it.
pub fn try_again(e: &Engine, p: &Project, working: Option<&str>, broken: Option<&str>) -> Result<Value, String> {
    let w = target(e, p, working)?;
    let b = match broken.filter(|x| !x.is_empty()) {
        Some(id) => point(e, id).filter(|x| x.project == p.id).ok_or_else(|| format!("{} has no checkpoint {id}", p.name))?,
        None => list(e, &p.id, 200).into_iter().find(|x| x.status == "broken" && x.at > w.at).ok_or("No broken checkpoint after the working one: go back first (it keeps how it was as broken).")?,
    };
    let secrets = crate::redact::known_secrets(e);
    let clean = |t: &str| crate::redact::scrub(&crate::redact::redact(t, &secrets));
    let mut brief = format!(
        "# Try again: {}\n\nThe app stopped working. Forge went back to the last working version (checkpoint `{}`, {}). The change below \
         (working -> broken, checkpoint `{}`) is what broke it. Redo what it was meant to do in your own worktree, without the breakage. \
         The broken state stays as a hidden ref (`{}/{}`): nothing is lost.\n",
        p.name, w.id, ago_words(w.at), b.id, git::REFS, b.id
    );
    if let Some(r) = crate::health::last_crash(e, &p.id).filter(|r| r["at"].as_i64().unwrap_or(0) >= w.at) {
        brief.push_str(&format!("\n## What broke\n\n{} ({})\n", r["summary"].as_str().unwrap_or(""), r["kind"].as_str().unwrap_or("")));
        let lines: Vec<&str> = r["logTail"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !lines.is_empty() {
            brief.push_str(&format!("\nLast lines it printed:\n\n```\n{}\n```\n", clean(&lines.join("\n"))));
        }
    }
    brief.push_str("\n## The change (working -> broken)\n");
    for r in &w.repos {
        let Some(other) = b.repos.iter().find(|x| x["path"] == r["path"]) else { continue };
        let path = PathBuf::from(r["path"].as_str().unwrap_or(""));
        let (stat, patch, cut) = git::patch(&path, r["sha"].as_str().unwrap_or(""), other["sha"].as_str().unwrap_or(""), PATCH_MAX)?;
        let rel = r["rel"].as_str().unwrap_or(".");
        if rel != "." {
            brief.push_str(&format!("\n### {rel}\n"));
        }
        if patch.trim().is_empty() {
            brief.push_str("\nNo file changes (databases or keys may differ).\n");
            continue;
        }
        brief.push_str(&format!("\n```\n{}\n```\n\n```diff\n{}\n```\n", clean(&stat), clean(&patch)));
        if cut {
            brief.push_str(&format!("\n(Cut: the whole change is `git diff {} {}` in {}.)\n", r["sha"].as_str().unwrap_or(""), other["sha"].as_str().unwrap_or(""), path.display()));
        }
    }
    brief.push_str("\n## Done means\n\n- [ ] the change is redone in a worktree of its own, not in the project's folder\n- [ ] every app of the project is healthy there (Forge `status`)\n- [ ] the person is told what was wrong and what changed\n");
    let req = request_agent_task(e, p, "try again after going back", &brief);
    let run = format!("run-{}", new_id(crate::store::now()));
    let result = json!({"working": w.id, "broken": b.id, "agent": req["agent"], "job": req["job"], "brief": brief});
    e.store
        .with(|c| c.execute("INSERT INTO checkpoint_runs(id, project_id, kind, started_at, phase, done, ok, result) VALUES(?,?,?,?,?,1,1,?)", rusqlite::params![run, p.id, "try-again", crate::store::now(), "handed over", result.to_string()]))
        .map_err(|x| x.to_string())?;
    e.bump();
    Ok(json!({"runId": run, "working": w.id, "broken": b.id, "agent": req["agent"], "job": req["job"], "brief": brief}))
}

/// Hands a task (`brief`, Markdown with a `- [ ]` checklist) to an agent that does it in its own worktree: a
/// `try_again` job of the `agents` package when it is installed (`agent`: the tool that took it, `job`: the job).
/// Without it, the request is recorded (an event) and names the agent that could take it; the person copies the brief.
pub fn request_agent_task(e: &Engine, p: &Project, title: &str, brief: &str) -> Value {
    if super::installed(e, "agents") {
        let mut job = super::agents::AgentJob::new(super::agents::JobKind::TryAgain, Some(&p.id), title, brief);
        job.source = NAME.into();
        match super::agents::request_agent(e, job) {
            Ok(j) => {
                let agent = j["tool"].as_str().and_then(super::agents::launch::Tool::parse).map(|t| t.label().to_string());
                return json!({"title": title, "agent": agent, "thread": j["thread"], "job": j["id"]});
            }
            Err(x) => {
                e.store.add_event("agent.task-failed", Some(&p.id), Some("package:checkpoints"), &format!("{}: {title}: {x}", p.name));
            }
        }
    }
    let agent = crate::ext::setup::agent::preferred(e).map(|a| format!("{a:?}"));
    e.store.add_event("agent.task-requested", Some(&p.id), Some("package:checkpoints"), &format!("{}: {title} ({} lines of brief)", p.name, brief.lines().count()));
    json!({"title": title, "agent": agent, "thread": Value::Null})
}

// the loop ----------------------------------------------------------------------------------------------------------------

/// A health event: a service of the project went down. Pending checkpoints of the folder as it is are broken.
fn on_health(e: &Engine, ev: &crate::health::HealthEvent) {
    if !matches!(ev.kind, "down" | "crashed" | "crash-loop") {
        return;
    }
    let (me, pid) = (e.clone(), ev.project.clone());
    std::thread::spawn(move || {
        if super::installed(&me, NAME)
            && let Some(p) = me.store.project(&pid)
        {
            judge(&me, &p);
        }
    });
}

/// Marks the project's pending checkpoints working or broken. Working: the folder is still as the checkpoint has it
/// and every service has been healthy for `working_after_minutes` since it was taken. Broken: a service is down with
/// the folder as it has it. A pending one whose folder changed before it was judged, with a newer checkpoint after it,
/// can't be judged: unverified.
pub fn judge(e: &Engine, p: &Project) {
    judge_with(e, p, settings(e, &p.id).working_after_minutes * 60_000);
}

fn judge_with(e: &Engine, p: &Project, after: i64) {
    let pending: Vec<Point> = list(e, &p.id, 50).into_iter().filter(|x| x.status == "pending").collect();
    if pending.is_empty() {
        return;
    }
    let newest = list(e, &p.id, 1).first().map(|x| x.at).unwrap_or(0);
    let mut now_trees: HashMap<String, String> = HashMap::new();
    for (path, _) in repos(e, p) {
        if let Ok(s) = git::folder_tree(&path, MAX_FILE_MB * 1024 * 1024) {
            now_trees.insert(path.to_string_lossy().into_owned(), s.tree);
        }
    }
    let now = crate::store::now();
    let level = e.health.project(&p.id);
    let since = e.health.healthy_since(&p.id);
    for cp in pending {
        let same = !cp.repos.is_empty() && cp.repos.iter().all(|r| same_folder(r, &now_trees));
        if same && level == crate::health::Level::Down {
            set_status(e, &cp.id, "broken");
        } else if same && since.is_some_and(|s| now - s.max(cp.at) >= after) {
            set_status(e, &cp.id, "working");
            e.store.add_event("checkpoint.working", Some(&p.id), Some(&format!("checkpoint:{}", cp.id)), &format!("{}: a working version is kept", p.name));
        } else if !same && cp.at < newest {
            set_status(e, &cp.id, "unverified");
        }
    }
    e.bump();
}

/// Whether a repo's folder is still as checkpoint repo `r` has it: the same tree, or only lock files differ (a start
/// that installs dependencies writes them).
fn same_folder(r: &Value, now_trees: &HashMap<String, String>) -> bool {
    let path = r["path"].as_str().unwrap_or("");
    let (Some(now), Some(then)) = (now_trees.get(path), r["tree"].as_str()) else { return false };
    if now == then {
        return true;
    }
    git::changes(Path::new(path), then, now).is_ok_and(|ch| ch.iter().all(|c| LOCK_FILES.contains(&c.path.rsplit('/').next().unwrap_or(&c.path))))
}

/// Every minute: judges, takes the interval checkpoints that are due (only when files changed), prunes hourly.
pub fn tick(e: &Engine) {
    let now = crate::store::now();
    for p in e.store.projects() {
        let s = settings(e, &p.id);
        judge(e, &p);
        if !s.enabled {
            continue;
        }
        let (last, pruned): (Option<i64>, Option<i64>) = e.store.with(|c| c.query_row("SELECT last_at, pruned_at FROM checkpoint_projects WHERE project_id=?", [&p.id], |r| Ok((r.get(0)?, r.get(1)?)))).unwrap_or((None, None));
        // Half a minute early is on time.
        if last.is_none_or(|l| now - l >= s.every_minutes * 60_000 - 30_000) && !repos(e, &p).is_empty() {
            let _ = take(e, &p, "every few minutes", false);
        }
        if pruned.is_none_or(|x| now - x >= 3_600_000) {
            prune(e, &p, now);
        }
    }
}

/// Drops checkpoints older than `keep_days` (their refs and database copies), except the last working one and the
/// newest one.
pub fn prune(e: &Engine, p: &Project, now: i64) -> usize {
    let keep_days = settings(e, &p.id).keep_days;
    let cutoff = now - keep_days * 86_400_000;
    let keep: Vec<String> = [last_working(e, &p.id, None), list(e, &p.id, 1).into_iter().next()].into_iter().flatten().map(|x| x.id).collect();
    let old: Vec<Point> = list(e, &p.id, 10_000).into_iter().filter(|x| x.at < cutoff && !keep.contains(&x.id)).collect();
    for cp in &old {
        for r in &cp.repos {
            let _ = git::delete_ref(Path::new(r["path"].as_str().unwrap_or("")), &cp.id);
        }
        let _ = std::fs::remove_dir_all(dump_dir(e, &p.id, &cp.id));
        let _ = e.store.with(|c| c.execute("DELETE FROM checkpoint_points WHERE id=?", [&cp.id]));
    }
    let _ = e.store.with(|c| {
        c.execute("INSERT OR IGNORE INTO checkpoint_projects(project_id) VALUES(?)", [&p.id])?;
        c.execute("UPDATE checkpoint_projects SET pruned_at=? WHERE project_id=?", rusqlite::params![now, p.id])?;
        c.execute("DELETE FROM checkpoint_runs WHERE project_id=? AND started_at < ?", rusqlite::params![p.id, cutoff])
    });
    if !old.is_empty() {
        e.bump();
    }
    old.len()
}
