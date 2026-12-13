//! Packages (PLAN-v5 §0): every feature beyond the core is a package the person installs or leaves out. Phase A:
//! first-party packages compiled in, one Rust module each (`src/packages/<name>/mod.rs`), behind the [`Package`]
//! trait. A package is off until installed: its HTTP routes, MCP tools (`tools/list` and `more`), background jobs,
//! CLI verbs and window pages are only there while it is installed. How to write one: docs/PACKAGES.md.
//!
//! State: table `packages` (one row per installed package, migration `core-packages`); each package's own tables
//! come from its own migrations, recorded in `_migrations` as `pkg:<name>:<id>` (run on install and at engine start
//! while installed; never part of `ext::SCHEMAS`). Config: Markdown files with YAML front matter (`config`), global
//! at `<data>/packages/<name>.md`, per project at `<repo>/.forge/<name>.md`.
//!
//!   GET  /api/packages                         every package with its state
//!   GET  /api/packages/:name                   one package, its PACKAGE.md and its global config
//!   GET  /api/packages/:name/config[?project=] its config file (front matter and body)
//!   POST /api/packages/:name/install {project?}     the person's (agents: MCP package_install, which asks)
//!   POST /api/packages/:name/uninstall {delete?}    the person's (agents: MCP package_uninstall, which asks)
//!   PUT  /api/packages/:name/config {project?, values, log?, done?}   the person's (agents: package_config_set)
//!   POST /api/packages/:name/check {project?}  runs its checks and sets its status (the person's)
//!   POST /api/packages/:name/setup/agent {tool} starts T3 Code / Claude Code on its open setup (the person's)
//!
//! MCP (core): `packages`, `package_install`, `package_uninstall` (both ask the person), `package_config_get`,
//! `package_config_set`, `package_doc`. CLI: `forge package list|search|install|uninstall|config`.
//! Registry (packages found on GitHub, mocked for now): `registry`.

pub mod config;
pub mod frontmatter;
pub mod registry;
pub mod setup;
#[cfg(test)]
mod tests;

// First-party packages, one folder each (parallel work never touches another package's files).
pub mod agents;
pub mod automation;
pub mod checkpoints;
pub mod cleanup;
pub mod databases;
pub mod deploy;
pub mod git;
pub mod git_insights;
pub mod local_domains;
pub mod phone;
pub mod pipelines;
pub mod security;
pub mod share;
pub mod team;
pub mod worktrees;

use crate::engine::Engine;
use crate::mcp::{arg, b, s, tool};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex;
use tiny_http::Method;

pub type Routed = crate::ext::Routed;

// the trait ----------------------------------------------------------------------------------------------------------

/// The type of a config front-matter key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Int,
    Bool,
    /// A list of plain values.
    List,
    /// A map (`{ dev: develop }`).
    Map,
    /// One of these words.
    OneOf(&'static [&'static str]),
    /// Vault names only (`[GITHUB_TOKEN]`), never values.
    Secrets,
}

/// One front-matter key of a package's config: its type, its default (an inline YAML value, `""` for none) and one
/// line about it (shown in PACKAGE.md, `package_doc` and the window).
#[derive(Clone, Copy, Debug)]
pub struct Field {
    pub key: &'static str,
    pub kind: Kind,
    pub default: &'static str,
    pub about: &'static str,
}

/// A migration of a package's own tables. `id` names it forever (recorded as `pkg:<package>:<id>`); append only.
/// It runs once, on install (or at engine start while installed), so write it as `CREATE TABLE IF NOT EXISTS`.
#[derive(Clone, Copy, Debug)]
pub struct Migration {
    pub id: &'static str,
    pub sql: &'static str,
}

/// A sidebar page a package adds (`id` is what `Package::page` is called with).
#[derive(Clone, Copy, Debug)]
pub struct PageHook {
    pub id: &'static str,
    pub title: &'static str,
}

/// Where a package shows up in the window.
#[derive(Clone, Copy, Debug, Default)]
pub struct UiHooks {
    pub pages: &'static [PageHook],
    /// A tab on the project page, by its label.
    pub project_tab: Option<&'static str>,
    /// A section in Settings, by its title.
    pub settings: Option<&'static str>,
}

/// One check of a package (its own idea of "works"): failing ones mark it `needs-attention`.
#[derive(Clone, Debug, PartialEq)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

// Helpers for packages' `checks` (the first-party stubs have none yet).
#[allow(dead_code)]
impl Check {
    pub fn ok(name: &str) -> Check {
        Check { name: name.into(), ok: true, detail: String::new() }
    }
    pub fn fail(name: &str, detail: impl Into<String>) -> Check {
        Check { name: name.into(), ok: false, detail: detail.into() }
    }
}

/// A first-party package. Everything but `name`, `title`, `summary` and `doc` has a default (nothing).
pub trait Package: Sync + Send {
    /// Its id (`git-insights`): config file names, MCP arguments, CLI.
    fn name(&self) -> &'static str;
    /// Its everyday name (`Git insights`).
    fn title(&self) -> &'static str;
    /// One line about what it does.
    fn summary(&self) -> &'static str;
    /// PACKAGE.md: what it does, its config, its tools, its setup brief. Agents read it before touching the package.
    fn doc(&self) -> &'static str;
    /// Packages it needs installed (installed with it).
    fn needs(&self) -> &'static [&'static str] {
        &[]
    }
    /// The config version written into `version:`.
    fn version(&self) -> u32 {
        1
    }
    /// Its config front matter (beyond `package`, `version`, `status`).
    fn config(&self) -> &'static [Field] {
        &[]
    }
    /// True: installing it opens a setup (an agent, or the person by hand, follows the setup brief).
    fn needs_setup(&self) -> bool {
        false
    }
    /// The setup brief written into the config body on install: what to do and what done looks like. Lines that
    /// start with `- [ ]` are the checklist the window shows.
    fn setup_brief(&self) -> &'static str {
        ""
    }
    /// Its own tables' migrations, in order.
    fn migrations(&self) -> &'static [Migration] {
        &[]
    }
    /// Tables holding its data: emptied by `uninstall {delete: true}` (kept otherwise).
    fn tables(&self) -> &'static [&'static str] {
        &[]
    }
    /// The MCP tools it owns, by name: hidden from agents and refused while it is not installed. Tools it defines
    /// itself are also in `tools()`; a tool defined elsewhere (core's `connect`) only here.
    fn tool_names(&self) -> &'static [&'static str] {
        &[]
    }
    /// The definitions of the tools it adds (name, description, inputSchema), as `mcp::tool` makes them.
    fn tools(&self) -> Vec<Value> {
        vec![]
    }
    /// Runs one of its tools (only called while installed, after the gate).
    fn call(&self, _e: &Engine, _name: &str, _a: &Value) -> Option<Result<Value, String>> {
        None
    }
    /// Whether a route is its own: answered "not installed" while it isn't.
    fn claims_route(&self, _m: &Method, _seg: &[&str]) -> bool {
        false
    }
    /// Its HTTP routes (only called while installed).
    fn route(&self, _e: &Engine, _m: &Method, _seg: &[&str], _q: &BTreeMap<String, String>, _b: &Value) -> Routed {
        None
    }
    /// Starts its background jobs (once per engine: at engine start while installed, or at install). Each job takes
    /// `packages::job(e, name)` first and ends as soon as it is cancelled (`Job::alive`, `Job::sleep`): uninstall
    /// cancels it at once, without an engine restart, and an install again starts a new generation.
    fn background(&self, _e: &Engine) {}
    /// Its CLI verbs (`forge <verb> ...`): refused with a sentence while it is not installed.
    fn cli_verbs(&self) -> &'static [&'static str] {
        &[]
    }
    /// Verbs (among `cli_verbs`) that must never start the engine (a git hook): they run in the CLI process as they
    /// are, and check on their own whether the package is installed when an engine is up.
    fn offline_verbs(&self) -> &'static [&'static str] {
        &[]
    }
    fn cli(&self, _cmd: &str, _rest: &[&str]) -> Option<i32> {
        None
    }
    /// Where it shows up in the window.
    fn ui(&self) -> UiHooks {
        UiHooks::default()
    }
    /// Phone widgets (ids; the phone package renders them later).
    fn phone_widgets(&self) -> &'static [&'static str] {
        &[]
    }
    /// Its own checks on a config (front matter already valid). Default: none (valid config is enough).
    fn checks(&self, _e: &Engine, _config: &Map<String, Value>) -> Vec<Check> {
        vec![]
    }
    /// Draws one of its sidebar pages (`UiHooks::pages`).
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, _app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::packages::not_built_yet(ui, self.title());
    }
    /// Draws its Settings section (`UiHooks::settings`).
    #[cfg(feature = "ui")]
    fn settings_ui(&self, _app: &mut crate::ui::App, _ui: &mut eframe::egui::Ui) {}
    /// Draws its project tab (`UiHooks::project_tab`).
    #[cfg(feature = "ui")]
    fn project_tab(&self, _app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, _p: &crate::ui::Proj) {
        crate::ui::packages::not_built_yet(ui, self.title());
    }
}

/// Every first-party package, in the order the window lists them.
pub static ALL: &[&dyn Package] = &[
    &git::Git,
    &git_insights::GitInsights,
    &worktrees::Worktrees,
    &checkpoints::Checkpoints,
    &security::Security,
    &cleanup::Cleanup,
    &databases::Databases,
    &deploy::Deploy,
    &share::Share,
    &local_domains::LocalDomains,
    &agents::Agents,
    &automation::Automation,
    &team::Team,
    &pipelines::Pipelines,
    &phone::Phone,
];

/// Installed on databases from before packages (so nothing disappears on upgrade): what core had. `deploy` only
/// when the old Deploy extra was on (switched on, or it had targets or deploys).
pub const LEGACY: &[&str] = &["databases", "share", "git"];

/// Packages Forge no longer ships (`infisical`: Forge's own vault is the only place values live). A database or data
/// folder that still has one opens as if it never was: `on_open` drops its row, its migration records and its global
/// config file.
pub const RETIRED: &[&str] = &["infisical"];

pub fn get(name: &str) -> Option<&'static dyn Package> {
    ALL.iter().copied().find(|p| p.name() == name)
}

pub const STATUSES: &[&str] = &["not-set-up", "setting-up", "ready", "needs-attention"];

// installed state ---------------------------------------------------------------------------------------------------

/// Migration `core-packages`.
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS packages (
  name TEXT PRIMARY KEY,
  version INTEGER NOT NULL DEFAULT 1,
  installed_at INTEGER NOT NULL,
  setup TEXT);
";

/// Names of the installed packages.
pub fn installed_set(e: &Engine) -> HashSet<String> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT name FROM packages")?;
            st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<HashSet<_>, _>>()
        })
        .unwrap_or_default()
}

pub fn installed(e: &Engine, name: &str) -> bool {
    e.store.with(|c| c.query_row("SELECT count(*) FROM packages WHERE name=?", [name], |r| r.get::<_, i64>(0))).map(|n| n > 0).unwrap_or(false)
}

/// Store::open, the first time `core-packages` runs on a database that already had data: the legacy packages.
pub fn seed_existing(c: &rusqlite::Connection) -> rusqlite::Result<()> {
    let now = crate::store::now();
    for n in LEGACY {
        c.execute("INSERT OR IGNORE INTO packages(name, version, installed_at) VALUES(?, 1, ?)", rusqlite::params![n, now])?;
    }
    // The old Deploy extra: the person's switch, else whether it had data.
    let set: Option<bool> = c
        .query_row("SELECT value FROM settings WHERE key='extras'", [], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|v| serde_json::from_str::<Value>(&v).ok())
        .and_then(|v| v.get("deploy").and_then(|x| x.as_bool()));
    let has_data = c.query_row("SELECT (SELECT COUNT(*) FROM deploy_targets) + (SELECT COUNT(*) FROM deploys)", [], |r| r.get::<_, i64>(0)).unwrap_or(0) > 0;
    if set.unwrap_or(has_data) {
        c.execute("INSERT OR IGNORE INTO packages(name, version, installed_at) VALUES('deploy', 1, ?)", [now])?;
    }
    Ok(())
}

/// Engine::open: installed packages' migrations (a newer Forge may add one) and their missing global config files.
pub fn on_open(e: &Engine) {
    for n in RETIRED {
        let _ = e.store.with(|c| c.execute("DELETE FROM packages WHERE name=?", [n]));
        let _ = e.store.with(|c| c.execute("DELETE FROM _migrations WHERE name LIKE ?", [format!("pkg:{n}:%")]));
        let _ = std::fs::remove_file(config::global_path(e, n));
    }
    for n in installed_set(e) {
        let Some(p) = get(&n) else { continue };
        if let Err(x) = migrate(e, p) {
            e.store.add_event("package.error", None, Some(&format!("package:{n}")), &format!("{}: {x}", p.title()));
        }
        let path = config::global_path(e, p.name());
        if !path.exists() {
            let status = if p.needs_setup() { "not-set-up" } else { "ready" };
            let _ = config::write_new(&path, p, status, &config::body_for(p, false));
        }
    }
}

/// Runs a package's migrations that have not run yet (idempotent: each is recorded in `_migrations`).
pub fn migrate(e: &Engine, p: &dyn Package) -> Result<usize, String> {
    let mut n = 0;
    for m in p.migrations() {
        let key = format!("pkg:{}:{}", p.name(), m.id);
        let done = e.store.with(|c| c.query_row("SELECT count(*) FROM _migrations WHERE name=?", [&key], |r| r.get::<_, i64>(0)))? > 0;
        if done {
            continue;
        }
        e.store
            .with(|c| {
                c.execute_batch("BEGIN")?;
                let r = c.execute_batch(m.sql).and_then(|_| c.execute("INSERT INTO _migrations(name, at) VALUES(?, ?)", rusqlite::params![key, crate::store::now()]));
                c.execute_batch(if r.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
                r.map(|_| ())
            })
            .map_err(|x| format!("migration {key}: {x}"))?;
        n += 1;
    }
    Ok(n)
}

// install / uninstall -------------------------------------------------------------------------------------------------

/// Installs a package and what it needs. Writes its config (defaults, and the setup brief when it needs setup:
/// status `setting-up` and a setup request), runs its migrations, starts its background jobs when the engine's run.
pub fn install(e: &Engine, name: &str, project: Option<&str>) -> Result<Value, String> {
    let p = get(name).ok_or_else(|| unknown(name))?;
    let mut done = vec![];
    for need in order_with_needs(p)? {
        if installed(e, need.name()) {
            continue;
        }
        install_one(e, need, if need.name() == name { project } else { None })?;
        done.push(need.name());
    }
    e.bump();
    Ok(json!({"installed": done, "package": view(e, p)}))
}

/// `p` after everything it needs (needs first).
fn order_with_needs(p: &'static dyn Package) -> Result<Vec<&'static dyn Package>, String> {
    fn walk(p: &'static dyn Package, out: &mut Vec<&'static dyn Package>, path: &mut Vec<&'static str>) -> Result<(), String> {
        if out.iter().any(|x| x.name() == p.name()) {
            return Ok(());
        }
        if path.contains(&p.name()) {
            return Err(format!("packages need each other in a loop: {}", path.join(" -> ")));
        }
        path.push(p.name());
        for n in p.needs() {
            walk(get(n).ok_or_else(|| unknown(n))?, out, path)?;
        }
        path.pop();
        out.push(p);
        Ok(())
    }
    let mut out = vec![];
    walk(p, &mut out, &mut vec![])?;
    Ok(out)
}

fn install_one(e: &Engine, p: &'static dyn Package, project: Option<&str>) -> Result<(), String> {
    migrate(e, p)?;
    let status = if p.needs_setup() { "setting-up" } else { "ready" };
    let path = config::global_path(e, p.name());
    match config::read(&path)? {
        // Installed before and uninstalled without delete: its config stays, back in setup if it needs one.
        Some(mut doc) => {
            doc.front.insert("status".into(), json!(status));
            config::log_line(&mut doc, "installed again");
            config::write(&path, p, &doc)?;
        }
        None => config::write_new(&path, p, status, &config::body_for(p, true))?,
    }
    e.store
        .with(|c| c.execute("INSERT OR REPLACE INTO packages(name, version, installed_at, setup) VALUES(?, ?, ?, NULL)", rusqlite::params![p.name(), p.version(), crate::store::now()]))
        .map_err(|x| x.to_string())?;
    if p.needs_setup() {
        let proj = project.and_then(|id| e.store.project(id));
        setup::request_agent_setup(e, p, proj.as_ref(), &config::brief_text(p, proj.as_ref()));
    }
    e.store.add_event("package.installed", project, Some(&format!("package:{}", p.name())), &format!("{} package installed", p.title()));
    start_background(e, p);
    Ok(())
}

/// Removes a package: its tools, routes, pages and CLI verbs go. Its data and config stay unless `delete` (its
/// tables are emptied and its global config file removed). Refused while an installed package needs it.
pub fn uninstall(e: &Engine, name: &str, delete: bool) -> Result<Value, String> {
    let p = get(name).ok_or_else(|| unknown(name))?;
    if !installed(e, name) {
        return Err(format!("The {} package is not installed.", p.title()));
    }
    let set = installed_set(e);
    let users: Vec<&str> = ALL.iter().filter(|x| set.contains(x.name()) && x.needs().contains(&name)).map(|x| x.name()).collect();
    if !users.is_empty() {
        return Err(format!("{} is needed by {}: uninstall those first.", p.title(), users.join(", ")));
    }
    // Its data is kept in a checkpoint first (PLAN-v5 §0.2), unless the person chose to delete it.
    let kept = if delete { vec![] } else { checkpoint_before_uninstall(e, p) };
    e.store.with(|c| c.execute("DELETE FROM packages WHERE name=?", [name])).map_err(|x| x.to_string())?;
    cancel_background(e, name);
    let path = config::global_path(e, name);
    if delete {
        e.store
            .with(|c| {
                for t in p.tables() {
                    // Tables a migration never made (a package installed before its first migration ran) are skipped.
                    let there: i64 = c.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?", [t], |r| r.get(0))?;
                    if there > 0 {
                        c.execute(&format!("DELETE FROM \"{}\"", t.replace('"', "")), [])?;
                    }
                }
                Ok(())
            })
            .map_err(|x| x.to_string())?;
        let _ = std::fs::remove_file(&path);
    } else if let Some(mut doc) = config::read(&path).ok().flatten() {
        doc.front.insert("status".into(), json!("not-set-up"));
        config::log_line(&mut doc, "uninstalled (data kept)");
        let _ = config::write(&path, p, &doc);
    }
    e.store.add_event("package.uninstalled", None, Some(&format!("package:{name}")), &format!("{} package uninstalled{}", p.title(), if delete { " and its data deleted" } else { "" }));
    e.bump();
    Ok(json!({"uninstalled": name, "deleted": delete, "checkpoints": kept}))
}

/// Projects holding data of `p`: a `<repo>/.forge/<name>.md` file, or rows in one of its tables that have a
/// `project_id` / `project` column naming the project.
pub fn projects_with_data(e: &Engine, p: &dyn Package) -> Vec<crate::store::Project> {
    let cols: Vec<(String, String)> = e
        .store
        .with(|c| {
            let mut out = vec![];
            for t in p.tables() {
                let mut st = c.prepare(&format!("SELECT name FROM pragma_table_info('{}')", t.replace('\'', "")))?;
                let names: Vec<String> = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<_, _>>()?;
                if let Some(col) = ["project_id", "project"].iter().find(|x| names.iter().any(|n| n == *x)) {
                    out.push((t.to_string(), col.to_string()));
                }
            }
            Ok(out)
        })
        .unwrap_or_default();
    e.store
        .projects()
        .into_iter()
        .filter(|pr| {
            config::project_path(std::path::Path::new(&pr.path), p.name()).exists()
                || cols.iter().any(|(t, col)| e.store.with(|c| c.query_row(&format!("SELECT EXISTS(SELECT 1 FROM \"{t}\" WHERE \"{col}\"=?)"), [&pr.id], |r| r.get::<_, i64>(0))).unwrap_or(0) > 0)
        })
        .collect()
}

/// Uninstall without delete, with the checkpoints package installed: a checkpoint of every project holding the
/// package's data (its `.forge/` file is in the project's folder; its rows stay in the tables). One entry per project:
/// the checkpoint's id, or why there is none.
fn checkpoint_before_uninstall(e: &Engine, p: &dyn Package) -> Vec<Value> {
    if p.name() == "checkpoints" || !installed(e, "checkpoints") {
        return vec![];
    }
    projects_with_data(e, p)
        .into_iter()
        .map(|pr| match checkpoints::take(e, &pr, &format!("before uninstalling the {} package", p.title()), true) {
            Ok(Some(v)) => json!({"project": pr.id, "checkpoint": v["id"]}),
            Ok(None) => json!({"project": pr.id, "skipped": "nothing to keep"}),
            Err(x) => json!({"project": pr.id, "error": x}),
        })
        .collect()
}

fn unknown(name: &str) -> String {
    format!("Forge has no package named {name}; `packages` lists them.")
}

// background ----------------------------------------------------------------------------------------------------------

/// (engine data dir, package) pairs whose background jobs run; engines whose background started.
static STARTED: Mutex<Vec<(PathBuf, &'static str)>> = Mutex::new(vec![]);
static ENGINES: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);
/// (engine data dir, package) -> generation of its background jobs: uninstall moves it on, which cancels them.
static GENERATIONS: Mutex<Vec<(PathBuf, String, u64)>> = Mutex::new(vec![]);

fn generation(data: &std::path::Path, name: &str) -> u64 {
    GENERATIONS.lock().unwrap().iter().find(|(d, n, _)| d == data && n == name).map(|x| x.2).unwrap_or(0)
}

/// A package's background jobs' handle (`packages::job(e, name)` at the top of `Package::background`): alive until
/// the package is uninstalled. Installing it again starts a new generation; the old jobs never come back.
#[derive(Clone, Debug)]
pub struct Job {
    data: PathBuf,
    name: String,
    generation: u64,
}

impl Job {
    /// Whether the job should go on (its package was not uninstalled since it started).
    pub fn alive(&self) -> bool {
        generation(&self.data, &self.name) == self.generation
    }
    /// Sleeps up to `d`, waking each second to look: false (at once) when the job was cancelled meanwhile.
    pub fn sleep(&self, d: std::time::Duration) -> bool {
        let end = std::time::Instant::now() + d;
        loop {
            if !self.alive() {
                return false;
            }
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(std::time::Duration::from_secs(1)));
        }
    }
}

/// The handle for the package's jobs started now.
pub fn job(e: &Engine, name: &str) -> Job {
    Job { data: e.data.clone(), name: name.to_string(), generation: generation(&e.data, name) }
}

/// Uninstall: the package's jobs end (their `Job` is no longer alive) and an install again starts them anew.
fn cancel_background(e: &Engine, name: &str) {
    {
        let mut g = GENERATIONS.lock().unwrap();
        match g.iter_mut().find(|(d, n, _)| d == &e.data && n == name) {
            Some(x) => x.2 += 1,
            None => g.push((e.data.clone(), name.to_string(), 1)),
        }
    }
    STARTED.lock().unwrap().retain(|(d, n)| !(d == &e.data && *n == name));
}

/// The engine's background start: every installed package's jobs.
pub fn background(e: &Engine) {
    ENGINES.lock().unwrap().push(e.data.clone());
    let set = installed_set(e);
    for p in ALL.iter().filter(|p| set.contains(p.name())) {
        start_background(e, *p);
    }
}

/// Starts a package's jobs once per engine, only on an engine whose background runs (tests' engines never do).
fn start_background(e: &Engine, p: &'static dyn Package) {
    if !ENGINES.lock().unwrap().contains(&e.data) {
        return;
    }
    {
        let mut g = STARTED.lock().unwrap();
        if g.iter().any(|(d, n)| d == &e.data && *n == p.name()) {
            return;
        }
        g.push((e.data.clone(), p.name()));
    }
    p.background(e);
}

// gating --------------------------------------------------------------------------------------------------------------

/// The package that owns a tool, if any.
pub fn of_tool(tool: &str) -> Option<&'static dyn Package> {
    ALL.iter().copied().find(|p| p.tool_names().contains(&tool))
}

/// The sentence a call to a not-installed package's tool answers with; None when the tool may run.
pub fn refusal(e: &Engine, tool: &str) -> Option<String> {
    let p = of_tool(tool)?;
    (!installed(e, p.name())).then(|| not_installed(p))
}

fn not_installed(p: &dyn Package) -> String {
    format!(
        "{} is a Forge package that is not installed. Ask the person to install it (Forge > Settings > Packages), or call package_install {{name: \"{}\"}} (the person approves it).",
        p.title(),
        p.name()
    )
}

/// Every package's tool definitions (installed or not: `more` and the gate decide what an agent sees) and core's
/// package manager tools.
pub fn all_tools() -> Vec<Value> {
    let mut v = core_tools();
    v.extend(registry::tools());
    for p in ALL {
        v.extend(p.tools());
    }
    v
}

/// The core MCP tools and installed packages' own tools.
pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    if let Some(r) = core_call(e, name, a) {
        return Some(r);
    }
    let p = of_tool(name)?;
    if !installed(e, p.name()) {
        return Some(Err(not_installed(p)));
    }
    p.call(e, name, a)
}

/// Package routes: the package manager's own, then installed packages'; a route of a package that is not
/// installed answers 404 with the sentence.
pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    if let ["api", "packages", ..] = seg {
        return api(e, m, seg, q, b);
    }
    let set = installed_set(e);
    for p in ALL {
        if set.contains(p.name()) {
            if let Some(r) = p.route(e, m, seg, q, b) {
                return Some(r);
            }
        } else if p.claims_route(m, seg) {
            return Some(Err((404, not_installed(*p))));
        }
    }
    None
}

/// For `api::route`, before anything else: a route a not-installed package claims answers 404 with the sentence
/// (also the core routes a package owns, such as `/api/containers` for `databases`).
pub fn refuse_route(e: &Engine, m: &Method, seg: &[&str]) -> Option<(u16, String)> {
    let p = ALL.iter().find(|p| p.claims_route(m, seg))?;
    (!installed(e, p.name())).then(|| (404, not_installed(*p)))
}

/// `forge package ...` and installed packages' verbs. A verb of a package that is not installed prints the
/// sentence. Runs in the CLI process: asks the engine which packages are installed.
pub fn cli(cmd: &str, rest: &[&str]) -> Option<i32> {
    if cmd == "package" || cmd == "packages" {
        return Some(cli_package(rest));
    }
    let p = ALL.iter().find(|p| p.cli_verbs().contains(&cmd))?;
    if p.offline_verbs().contains(&cmd) {
        return p.cli(cmd, rest);
    }
    let c = crate::client::Client::new(crate::client::resolve_port(crate::api::PORT));
    if let Err(x) = c.ensure(crate::client::resolve_port(crate::api::PORT)) {
        eprintln!("forge: {x}");
        return Some(1);
    }
    match c.get(&format!("/api/packages/{}", p.name())) {
        Ok(v) if v["installed"] == true => p.cli(cmd, rest),
        Ok(_) => {
            eprintln!("forge: {}", not_installed(*p).replace("call package_install", "run `forge package install").replace(" {name: \"", " ").replace("\"} (the person approves it)", "` (the person approves it in the window)"));
            Some(1)
        }
        Err(x) => {
            eprintln!("forge: {x}");
            Some(1)
        }
    }
}

// views ---------------------------------------------------------------------------------------------------------------

/// A package as the window, `packages` and the CLI show it.
pub fn view(e: &Engine, p: &dyn Package) -> Value {
    let on = installed(e, p.name());
    let path = config::global_path(e, p.name());
    let mut last_log = None;
    let (status, problem) = match config::read(&path) {
        Ok(Some(doc)) => {
            last_log = config::last_log(&doc);
            (doc.front.get("status").and_then(|v| v.as_str()).unwrap_or("not-set-up").to_string(), config::validate(p, &doc.front).err())
        }
        Ok(None) => ("not-set-up".to_string(), None),
        Err(x) => ("needs-attention".to_string(), Some(vec![x])),
    };
    let ui = p.ui();
    json!({
        "name": p.name(),
        "title": p.title(),
        "summary": p.summary(),
        "needs": p.needs(),
        "version": p.version(),
        "installed": on,
        "status": if !on { "not-installed".to_string() } else if problem.is_some() { "needs-attention".to_string() } else { status },
        "problems": problem.unwrap_or_default(),
        "lastLog": last_log,
        "needsSetup": p.needs_setup(),
        "tools": p.tool_names(),
        "pages": ui.pages.iter().map(|x| json!({"id": x.id, "title": x.title})).collect::<Vec<_>>(),
        "projectTab": ui.project_tab,
        "settings": ui.settings,
        "phoneWidgets": p.phone_widgets(),
        "cliVerbs": p.cli_verbs(),
        "configPath": path,
        "setup": if on { setup::request(e, p.name()) } else { Value::Null },
        "checklist": setup::checklist(p.setup_brief()),
    })
}

pub fn list(e: &Engine) -> Value {
    json!({"packages": ALL.iter().map(|p| view(e, *p)).collect::<Vec<_>>()})
}

// HTTP ----------------------------------------------------------------------------------------------------------------

fn api(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    use Method::*;
    if let Some(r) = registry::route(e, m, seg, q, b) {
        return Some(r);
    }
    let bad = |x: String| (400, x);
    let pkg = |n: &str| get(n).ok_or_else(|| (404, unknown(n)));
    let project_of = |id: Option<&str>| -> Result<Option<crate::store::Project>, (u16, String)> {
        match id.filter(|s| !s.is_empty()) {
            Some(id) => e.project(id).map(Some).map_err(|x| (404, x)),
            None => Ok(None),
        }
    };
    let str_of = |k: &str| b.get(k).and_then(|v| v.as_str());
    Some(match (m, seg) {
        (Get, ["api", "packages"]) => Ok(list(e)),
        (Get, ["api", "packages", name]) => pkg(name).map(|p| {
            let mut v = view(e, p);
            v["doc"] = json!(p.doc());
            v["config"] = config::read(&config::global_path(e, p.name())).ok().flatten().map(|d| json!({"front": d.front, "body": d.body})).unwrap_or(Value::Null);
            v
        }),
        (Get, ["api", "packages", name, "config"]) => pkg(name).and_then(|p| config_get(e, p, project_of(q.get("project").map(|s| s.as_str()))?.as_ref()).map_err(bad)),
        (Post, ["api", "packages", name, "install"]) => install(e, name, str_of("project")).map_err(bad),
        (Post, ["api", "packages", name, "uninstall"]) => uninstall(e, name, b.get("delete").and_then(|v| v.as_bool()).unwrap_or(false)).map_err(bad),
        (Put, ["api", "packages", name, "config"]) => {
            pkg(name).and_then(|p| config_set(e, p, project_of(str_of("project"))?.as_ref(), b.get("values").unwrap_or(&json!({})), str_of("log"), b.get("done").and_then(|v| v.as_bool()).unwrap_or(false)).map_err(bad))
        }
        (Post, ["api", "packages", name, "check"]) => pkg(name).and_then(|p| check(e, p, project_of(str_of("project"))?.as_ref()).map_err(bad)),
        (Post, ["api", "packages", name, "setup", "agent"]) => pkg(name).and_then(|p| setup::start_agent(e, p, str_of("tool").unwrap_or("")).map_err(bad)),
        _ => return None,
    })
}

// the package manager's MCP tools ---------------------------------------------------------------------------------------

pub const CORE_TOOLS: &[&str] = &["packages", "package_install", "package_uninstall", "package_config_get", "package_config_set", "package_doc", "package_search"];

fn core_tools() -> Vec<Value> {
    let name = s("package name (packages lists them)");
    let pid = s("Forge project id: its per-project config (<repo>/.forge/<name>.md) instead of the global one");
    vec![
        tool("packages", "Forge's packages (features beyond the core): each with whether it is installed, its status (not-installed | not-set-up | setting-up | ready | needs-attention), what it needs, its tools, pages and an open setup request with its checklist.", json!({}), &[]),
        registry::install_tool_def(),
        tool("package_uninstall", "Uninstall a package: its tools, pages and background jobs go; its data and config stay unless delete: true. Asks the person in the Forge window.", json!({"name": name.clone(), "delete": b("also empty its tables and remove its global config file")}), &["name"]),
        tool("package_config_get", "A package's config file: front matter (validated settings; secrets are vault names only) and the Markdown body (setup brief, log).", json!({"name": name.clone(), "projectId": pid.clone()}), &["name"]),
        tool("package_config_set", "Change a package's config after setting it up: `values` are front-matter keys (validated against the package's schema; never a secret value, only vault names in `secrets`; null resets a key to its default), `log` adds one line under ## Log, done: true runs the package's checks and marks it ready (or needs-attention with what failed).", json!({"name": name.clone(), "projectId": pid, "values": {"type": "object", "description": "front-matter keys to set"}, "log": s("one line for the ## Log section: what you did and why"), "done": b("setup is finished: check and mark ready")}), &["name"]),
        tool("package_doc", "A package's PACKAGE.md: what it does, its config keys, its tools and its setup brief. Read it before touching a package.", json!({"name": name}), &["name"]),
    ]
}

fn core_call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    if !CORE_TOOLS.contains(&name) {
        return None;
    }
    let pkg = || arg(a, "name").ok_or_else(|| "`name` is required".to_string()).and_then(|n| get(n).ok_or_else(|| unknown(n)));
    let project = || -> Result<Option<crate::store::Project>, String> { arg(a, "projectId").map(|id| e.project(id)).transpose() };
    Some(match name {
        "packages" => Ok(list(e)),
        "package_install" => registry::install_call(e, a),
        "package_search" => registry::search_call(e, a),
        "package_uninstall" => pkg().and_then(|p| uninstall(e, p.name(), a.get("delete").and_then(|v| v.as_bool()).unwrap_or(false))),
        "package_config_get" => pkg().and_then(|p| config_get(e, p, project()?.as_ref())),
        "package_config_set" => pkg().and_then(|p| {
            if !installed(e, p.name()) {
                return Err(not_installed(p));
            }
            config_set(e, p, project()?.as_ref(), a.get("values").unwrap_or(&json!({})), arg(a, "log"), a.get("done").and_then(|v| v.as_bool()).unwrap_or(false))
        }),
        "package_doc" => pkg().map(|p| json!({"name": p.name(), "doc": p.doc(), "schema": config::schema_json(p)})),
        _ => return None,
    })
}

/// The approval card for `package_install` / `package_uninstall` (authority's `Rule::Package`).
pub fn gate(e: &Engine, tool: &str, a: &Value) -> crate::authority::ToolGate {
    use crate::authority::ToolGate;
    if tool == "package_install" {
        return registry::install_gate(e, a);
    }
    let Some(p) = arg(a, "name").and_then(get) else {
        return ToolGate::Refuse(arg(a, "name").map(unknown).unwrap_or_else(|| "`name` is required".into()));
    };
    let mut sp = {
        if !installed(e, p.name()) {
            return ToolGate::Refuse(format!("The {} package is not installed.", p.title()));
        }
        let delete = a.get("delete").and_then(|v| v.as_bool()).unwrap_or(false);
        let mut sp = crate::approvals::Spec::new("package", &format!("uninstall the {} package{}", p.title(), if delete { " and delete its data" } else { "" }));
        sp.lines.push(if delete { "Its tools and pages go, its tables are emptied and its config file is removed.".to_string() } else { "Its tools and pages go; its data and config stay.".to_string() });
        if !delete && p.name() != "checkpoints" && installed(e, "checkpoints") {
            let n = projects_with_data(e, p).len();
            if n > 0 {
                sp.lines.push(format!("A checkpoint of {n} project{} holding its data is taken first.", if n == 1 { "" } else { "s" }));
            }
        }
        sp
    };
    sp.target = p.name().to_string();
    ToolGate::Ask(Box::new(sp))
}

// config get / set / check ------------------------------------------------------------------------------------------------

fn config_path(e: &Engine, p: &dyn Package, project: Option<&crate::store::Project>) -> PathBuf {
    match project {
        Some(pr) => config::project_path(std::path::Path::new(&pr.path), p.name()),
        None => config::global_path(e, p.name()),
    }
}

pub fn config_get(e: &Engine, p: &dyn Package, project: Option<&crate::store::Project>) -> Result<Value, String> {
    let path = config_path(e, p, project);
    let doc = config::read(&path)?;
    let problems = doc.as_ref().map(|d| config::validate(p, &d.front).err().unwrap_or_default()).unwrap_or_default();
    Ok(json!({
        "package": p.name(),
        "path": path,
        "exists": doc.is_some(),
        "front": doc.as_ref().map(|d| Value::Object(d.front.clone())).unwrap_or_else(|| Value::Object(config::defaults(p, "not-set-up"))),
        "body": doc.map(|d| d.body).unwrap_or_default(),
        "problems": problems,
        "schema": config::schema_json(p),
    }))
}

/// Saves validated changes (`values`; null = back to the default), adds a log line, and with `done` runs the checks
/// and sets the status.
pub fn config_set(e: &Engine, p: &dyn Package, project: Option<&crate::store::Project>, values: &Value, log: Option<&str>, done: bool) -> Result<Value, String> {
    let values = values.as_object().ok_or("`values` must be an object of front-matter keys")?;
    if values.contains_key("package") || values.contains_key("version") || values.contains_key("status") {
        return Err("`package`, `version` and `status` are Forge's: set done: true to have Forge check and mark it ready".into());
    }
    let path = config_path(e, p, project);
    let mut doc = config::read(&path)?.unwrap_or_else(|| frontmatter::Doc { front: config::defaults(p, "not-set-up"), body: config::body_for(p, false) });
    let fields = p.config();
    for (k, v) in values {
        match (v, fields.iter().find(|f| f.key == k)) {
            (Value::Null, Some(f)) => {
                let d = frontmatter::parse_inline(f.default).unwrap_or(Value::Null);
                doc.front.insert(k.clone(), d);
            }
            _ => {
                doc.front.insert(k.clone(), v.clone());
            }
        }
    }
    config::validate(p, &doc.front).map_err(|x| x.join("; "))?;
    if let Some(l) = log {
        if l.contains('\n') {
            return Err("`log` is one line".into());
        }
        if config::looks_secret("log", l) {
            return Err("`log` looks like it holds a secret value: never write one; name the vault entry instead".into());
        }
        config::log_line(&mut doc, l);
    }
    let mut checks = vec![];
    if done {
        checks = p.checks(e, &doc.front);
        let ok = checks.iter().all(|c| c.ok);
        doc.front.insert("status".into(), json!(if ok { "ready" } else { "needs-attention" }));
        if ok && project.is_none() {
            setup::close(e, p.name());
        }
    }
    config::write(&path, p, &doc)?;
    e.bump();
    Ok(json!({"saved": path, "status": doc.front.get("status"), "checks": checks_json(&checks), "front": doc.front}))
}

/// Runs a package's checks on its config and sets its status (the window's "Check again").
pub fn check(e: &Engine, p: &dyn Package, project: Option<&crate::store::Project>) -> Result<Value, String> {
    let path = config_path(e, p, project);
    let mut doc = config::read(&path)?.ok_or_else(|| format!("{} has no config file yet", p.title()))?;
    let (status, checks) = match config::validate(p, &doc.front) {
        Err(x) => ("needs-attention", x.into_iter().map(|d| Check::fail("config", d)).collect::<Vec<_>>()),
        Ok(()) => {
            let c = p.checks(e, &doc.front);
            (if c.iter().all(|x| x.ok) { "ready" } else { "needs-attention" }, c)
        }
    };
    doc.front.insert("status".into(), json!(status));
    config::write(&path, p, &doc)?;
    // Ready: its setup is over, so the window's setup card (the open request) goes too, as with `done: true`.
    if status == "ready" && project.is_none() {
        setup::close(e, p.name());
    }
    e.bump();
    Ok(json!({"status": status, "checks": checks_json(&checks)}))
}

fn checks_json(c: &[Check]) -> Value {
    json!(c.iter().map(|c| json!({"name": c.name, "ok": c.ok, "detail": c.detail})).collect::<Vec<_>>())
}

// CLI -------------------------------------------------------------------------------------------------------------------

fn cli_package(rest: &[&str]) -> i32 {
    let port = crate::client::resolve_port(crate::api::PORT);
    let c = crate::client::Client::new(port);
    if let Err(x) = c.ensure(port) {
        eprintln!("forge: {x}");
        return 1;
    }
    let mcp = |name: &str, args: Value| -> Result<Value, String> {
        let r = c.send_mcp(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}), None)?;
        let res = &r["result"];
        if res["isError"] == true {
            return Err(res["content"][0]["text"].as_str().unwrap_or("failed").to_string());
        }
        Ok(res["structuredContent"].clone())
    };
    let r: Result<(), String> = match rest {
        [] | ["list"] => c.get("/api/packages").map(|v| {
            for p in v["packages"].as_array().into_iter().flatten() {
                println!("{:<14} {:<16} {}", p["name"].as_str().unwrap_or(""), p["status"].as_str().unwrap_or(""), p["summary"].as_str().unwrap_or(""));
            }
        }),
        ["install", more @ ..] => registry::cli_install(&mcp, more, std::io::IsTerminal::is_terminal(&std::io::stdin())),
        ["search", more @ ..] => registry::cli_search(&mcp, more),
        ["uninstall", name, more @ ..] => mcp("package_uninstall", json!({"name": name, "delete": more.contains(&"--delete")})).map(|v| print_pending(&v, &format!("{name} uninstalled."))),
        ["config", name, more @ ..] => {
            let project = more.iter().position(|x| *x == "--project").and_then(|i| more.get(i + 1));
            let q = project.map(|p| format!("?project={p}")).unwrap_or_default();
            c.get(&format!("/api/packages/{name}/config{q}")).map(|v| {
                println!("# {}", v["path"].as_str().unwrap_or(""));
                if let Some(f) = v["front"].as_object() {
                    print!("---\n{}---\n", frontmatter::write(f, &[]));
                }
                print!("{}", v["body"].as_str().unwrap_or(""));
            })
        }
        _ => Err("usage: forge package list | search [words] | install <name> [<name> ...] | --all [--project <id>] [--yes] | uninstall <name> [--delete] | config <name> [--project <id>]".into()),
    };
    match r {
        Ok(()) => 0,
        Err(x) => {
            eprintln!("forge: {x}");
            1
        }
    }
}

fn print_pending(v: &Value, done: &str) {
    if v["pending"] == true {
        println!("Waiting for you in the Forge window: allow it there (approval {}).", v["approvalId"].as_str().unwrap_or(""));
    } else {
        println!("{done}");
    }
}

/// Tests of features that were core before packages: the engine as an upgraded install has them (LEGACY and
/// deploy installed).
#[cfg(test)]
pub fn install_upgraded(e: &Engine) {
    for n in LEGACY.iter().chain(["deploy"].iter()) {
        install(e, n, None).unwrap();
    }
}
