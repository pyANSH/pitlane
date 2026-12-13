//! Package `cleanup` (PLAN-v5 §1, §11 "PC clean"): what takes disk and could go, per project and for the whole
//! computer (stopped containers, images nothing uses, volumes no container references, build cache, old dependency
//! volumes, node_modules / .venv / target left on the host, logs of removed projects), each with its size, removed
//! after one yes; archive a project (checkpoint, then its containers, volumes and dependencies go; one click
//! restores); a disk view per project; log retention per project (days and size) applied every hour.
//!
//! Never a volume that may hold a database without a checkpoint first ([`checkpoint_before`], the checkpoints
//! package's hook). Removal is one narrow command per item (`list`).
//!
//!   GET  /api/cleanup[?project=]               the list (sizes, risks, totals)
//!   POST /api/cleanup/run {project?, items?}   removes them (the person's; agents: MCP cleanup_run, which asks)
//!   GET  /api/projects/:id/disk                the disk view
//!   POST /api/projects/:id/archive             archive (the person's)
//!   POST /api/projects/:id/restore {start?}    restore (the person's)
//!
//! MCP `cleanup_preview` (read) and `cleanup_run` (asks the person: the card lists what goes and its size).
//! Table `cleanup_archives`. Events `cleanup.done`, `cleanup.archived`, `cleanup.restored`, `cleanup.logs`.

pub mod disk;
pub mod list;
pub mod parse;

use super::{Field, Kind, Migration, Package, PageHook, Routed, UiHooks, config};
use crate::containers::Cli;
use crate::engine::Engine;
use crate::mcp::{arg, s, tool};
use list::{Item, Known, Risk};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tiny_http::Method;

pub struct Cleanup;

pub const NAME: &str = "cleanup";

impl Package for Cleanup {
    fn name(&self) -> &'static str {
        NAME
    }
    fn title(&self) -> &'static str {
        "Cleanup"
    }
    fn summary(&self) -> &'static str {
        "Docker and project cleanup, archive a project, disk view and log retention."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "log_retention_days", kind: Kind::Int, default: "14", about: "days of logs kept" },
            Field { key: "log_max_mb", kind: Kind::Int, default: "500", about: "most megabytes of logs kept per project (oldest days go first)" },
            Field { key: "docker_prune", kind: Kind::OneOf(&["ask", "auto", "off"]), default: "ask", about: "unused Forge images and volumes: ask, remove on their own, or leave" },
            Field { key: "archive_after_days", kind: Kind::Int, default: "0", about: "archive a project untouched this long (0: never)" },
        ]
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration { id: "1", sql: "CREATE TABLE IF NOT EXISTS cleanup_archives (project_id TEXT PRIMARY KEY, at INTEGER NOT NULL, checkpoint TEXT, removed TEXT NOT NULL DEFAULT '[]', freed INTEGER NOT NULL DEFAULT 0);" }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["cleanup_archives"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["cleanup_preview", "cleanup_run"]
    }
    fn tools(&self) -> Vec<Value> {
        let pid = s("Forge project id (leave out for the whole computer)");
        vec![
            tool(
                "cleanup_preview",
                "What takes disk and could go: stopped containers, images nothing uses, volumes no container references, Docker build cache, old dependency volumes, node_modules / .venv / target left on the host, logs of removed projects. Each item: id, size, project, risk (none: nothing lost; rebuild: made again on the next start; data: may hold a database, removed only after a checkpoint) and why. Read-only.",
                json!({"projectId": pid.clone()}),
                &[],
            ),
            tool(
                "cleanup_run",
                "Remove items from cleanup_preview (ids), or every item but data ones when items is left out. Asks the person first: the card lists each item and its size. Data items need a checkpoint first and are skipped when none can be taken.",
                json!({"projectId": pid, "items": {"type": "array", "items": {"type": "string"}, "description": "item ids from cleanup_preview"}}),
                &[],
            ),
        ]
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        match name {
            "cleanup_preview" => Some(project_arg(e, a).map(|p| preview(e, e.containers.cli(), p.as_deref()))),
            "cleanup_run" => Some(project_arg(e, a).map(|p| run(e, e.containers.cli(), p.as_deref(), ids_arg(a).as_deref()))),
            _ => None,
        }
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "cleanup", ..] | ["api", "projects", _, "disk" | "archive" | "restore"])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
        route(e, m, seg, q, b)
    }
    fn background(&self, e: &Engine) {
        let (e, job) = (e.clone(), super::job(e, NAME));
        std::thread::spawn(move || housekeeping_loop(&e, &job));
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[PageHook { id: "cleanup", title: "Cleanup" }], project_tab: Some("Disk"), settings: None }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["disk"]
    }
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::cleanup::page(app, ui);
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::cleanup::disk_tab(app, ui, p);
    }
}

/// A checkpoint of `project` (its databases included, the checkpoints package) before `what` removes something that
/// may hold data; the checkpoint's id. Err (the item is kept) without a project, without the checkpoints package, or
/// with the project's checkpoints off.
pub fn checkpoint_before(e: &Engine, project: Option<&str>, what: &str) -> Result<String, String> {
    let Some(project) = project else {
        return Err("kept: it may hold a database and belongs to no project, so no checkpoint can be taken first".into());
    };
    match crate::packages::checkpoints::checkpoint_before(e, project, what)? {
        Some(cp) if cp["databases"].as_array().is_some_and(|d| d.iter().any(|x| !x["error"].is_null())) => Err(format!("kept: checkpoint {} could not copy every database", cp["id"].as_str().unwrap_or(""))),
        Some(cp) => cp["id"].as_str().map(String::from).ok_or_else(|| "kept: the checkpoint has no id".into()),
        None => Err("kept: it may hold a database, and taking a checkpoint first needs the Checkpoints package (installed, with checkpoints on for this project)".into()),
    }
}

fn project_arg(e: &Engine, a: &Value) -> Result<Option<String>, String> {
    match arg(a, "projectId") {
        Some(p) => e.project(p).map(|p| Some(p.id)),
        None => Ok(None),
    }
}

fn ids_arg(a: &Value) -> Option<Vec<String>> {
    a.get("items").and_then(|v| v.as_array()).map(|x| x.iter().filter_map(|i| i.as_str().map(String::from)).collect())
}

/// What Forge knows for the list: its projects, which run, its log folder.
pub fn known(e: &Engine) -> Known {
    let running = e.views().into_iter().filter(|v| v.running || v.services.iter().any(|s| matches!(s.state, crate::supervisor::State::Running | crate::supervisor::State::Starting))).map(|v| v.project.id).collect();
    Known { projects: e.store.projects().into_iter().map(|p| (p.id, PathBuf::from(p.path))).collect(), running, logs_dir: Some(disk::logs_dir(e)) }
}

/// The list, for the window and agents.
pub fn preview(e: &Engine, cli: &dyn Cli, project: Option<&str>) -> Value {
    let k = known(e);
    let (items, errors) = list::list(cli, &k, project);
    json!({"project": project, "items": items, "totals": list::totals(&items), "errors": errors, "archived": project.map(|p| disk::archived(e, p))})
}

/// One cleanup at a time.
static RUNNING: Mutex<()> = Mutex::new(());

/// Removes the picked items (the list made again first: only what still is there and still unused goes).
pub fn run(e: &Engine, cli: &dyn Cli, project: Option<&str>, ids: Option<&[String]>) -> Value {
    let Ok(_one) = RUNNING.try_lock() else { return json!({"error": "A cleanup is running already."}) };
    let k = known(e);
    let (items, errors) = list::list(cli, &k, project);
    let picked = list::pick(&items, ids);
    let missing: Vec<&String> = ids.into_iter().flatten().filter(|i| !items.iter().any(|x| &x.id == *i)).collect();
    let mut out = list::run(cli, &k, &picked, &|p, it| checkpoint_before(e, p, &format!("cleanup: {}", it.name)));
    out["errors"] = json!(errors);
    out["gone"] = json!(missing);
    let freed = out["freed"].as_u64().unwrap_or(0);
    let n = out["removed"].as_array().map(|a| a.len()).unwrap_or(0);
    if n > 0 {
        e.store.add_event("cleanup.done", project, Some("cleanup"), &format!("Cleanup: {n} removed, {} freed", crate::disk::gb(freed)));
        e.bump();
    }
    out
}

/// The card for an agent's `cleanup_run`: what goes and its size, the data items and that they need a checkpoint.
pub fn gate(e: &Engine, a: &Value) -> crate::authority::ToolGate {
    use crate::authority::ToolGate;
    let project = match project_arg(e, a) {
        Ok(p) => p,
        Err(x) => return ToolGate::Refuse(x),
    };
    let k = known(e);
    let (items, _) = list::list(e.containers.cli(), &k, project.as_deref());
    let ids = ids_arg(a);
    let picked = list::pick(&items, ids.as_deref());
    if picked.is_empty() {
        return ToolGate::Free;
    }
    let total: u64 = picked.iter().filter_map(|i| i.bytes).sum();
    let what = project.as_deref().and_then(|p| e.store.project(p)).map(|p| p.name).unwrap_or_else(|| "this computer".into());
    let mut sp = crate::approvals::Spec::new("cleanup", &format!("clean up {what}: {} items, {}", picked.len(), crate::disk::gb(total)));
    sp.project = project.clone();
    let mut ids_sorted: Vec<&str> = picked.iter().map(|i| i.id.as_str()).collect();
    ids_sorted.sort();
    sp.target = format!("cleanup:{}:{}", project.unwrap_or_default(), crate::packages::security::rules::fingerprint(&ids_sorted));
    for it in picked.iter().take(12) {
        sp.lines.push(line(it));
    }
    if picked.len() > 12 {
        sp.lines.push(format!("and {} more", picked.len() - 12));
    }
    if picked.iter().any(|i| i.risk == Risk::Data) {
        sp.lines.push("Items that may hold a database go only after a checkpoint of them.".into());
    }
    ToolGate::Ask(Box::new(sp))
}

pub fn line(it: &Item) -> String {
    format!("{} {} · {} · {}", it.kind, it.name, it.bytes.map(crate::disk::gb).unwrap_or_else(|| "size unknown".into()), it.why)
}

// HTTP -------------------------------------------------------------------------------------------------------------------

fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    let person = |what: &str| crate::authority::require_person(what).map_err(|x| (403, x));
    let proj = |id: &str| e.project(id).map_err(|x| (404, x));
    Some(match (m, seg) {
        (Method::Get, ["api", "cleanup"]) => (|| {
            let p = match q.get("project").filter(|x| !x.is_empty()) {
                Some(id) => Some(proj(id)?.id),
                None => None,
            };
            Ok(preview(e, e.containers.cli(), p.as_deref()))
        })(),
        (Method::Post, ["api", "cleanup", "run"]) => (|| {
            person("clean up")?;
            let p = match b["project"].as_str().filter(|x| !x.is_empty()) {
                Some(id) => Some(proj(id)?.id),
                None => None,
            };
            let v = run(e, e.containers.cli(), p.as_deref(), ids_arg(b).as_deref());
            match v["error"].as_str() {
                Some(x) => Err((409, x.to_string())),
                None => Ok(v),
            }
        })(),
        (Method::Get, ["api", "projects", id, "disk"]) => (|| {
            let p = proj(id)?;
            Ok(disk::view(e, e.containers.cli(), &p, &known(e)))
        })(),
        (Method::Post, ["api", "projects", id, "archive"]) => (|| {
            person("archive a project")?;
            let p = proj(id)?;
            disk::archive(e, e.containers.cli(), &p, &known(e)).map_err(|x| (409, x))
        })(),
        (Method::Post, ["api", "projects", id, "restore"]) => (|| {
            person("restore a project")?;
            let p = proj(id)?;
            disk::restore(e, &p, b["start"].as_bool().unwrap_or(true)).map_err(|x| (409, x))
        })(),
        _ => return None,
    })
}

// background -------------------------------------------------------------------------------------------------------------

/// Every hour: log retention; `docker_prune: auto` removes the items that lose nothing (risk none); projects
/// untouched for `archive_after_days` are archived. Ends when the package is uninstalled.
fn housekeeping_loop(e: &Engine, job: &super::Job) {
    if !job.sleep(Duration::from_secs(30)) {
        return;
    }
    while job.alive() {
        let (n, freed) = disk::apply_retention(e);
        if n > 0 {
            e.store.add_event("cleanup.logs", None, Some("cleanup"), &format!("Old logs: {n} files removed, {} freed", crate::disk::gb(freed)));
        }
        let g = config::read(&config::global_path(e, NAME)).ok().flatten().map(|d| d.front).unwrap_or_default();
        if g.get("docker_prune").and_then(|v| v.as_str()) == Some("auto") {
            let k = known(e);
            let (items, _) = list::list(e.containers.cli(), &k, None);
            let ids: Vec<String> = items.iter().filter(|i| i.risk == Risk::None).map(|i| i.id.clone()).collect();
            if !ids.is_empty() {
                run(e, e.containers.cli(), None, Some(&ids));
            }
        }
        let days = g.get("archive_after_days").and_then(|v| v.as_i64()).unwrap_or(0);
        if days > 0 {
            archive_stale(e, days);
        }
        if !job.sleep(Duration::from_secs(3600)) {
            return;
        }
    }
}

fn archive_stale(e: &Engine, days: i64) {
    let cutoff = crate::store::now() - days * 86_400_000;
    let k = known(e);
    for v in e.views() {
        let last = v.last_run.unwrap_or(0).max(v.last_touched.unwrap_or(0)).max(v.project.created_at);
        if k.running.contains(&v.project.id) || last > cutoff || !disk::archived(e, &v.project.id).is_null() {
            continue;
        }
        let _ = disk::archive(e, e.containers.cli(), &v.project, &k);
    }
}

#[cfg(test)]
mod tests;
