//! Let Claude set everything up: one click hands the whole setup of this computer (or of a few projects) to Claude Code
//! in a terminal (or a T3 Code thread). The agent finds and brings in the person's projects through Forge's tools,
//! installs what they need, fixes the ones Forge can't run, asks for secret values through Forge (the person types
//! them into Forge's masked fields; the agent sees names only) and starts the projects used every day.
//!
//! Forge shows a live checklist computed from its own facts (what is installed, what runs, what is still asked for),
//! never from what the agent claims; the agent's notes only fill one line. One run at a time, kept in the store
//! setting `agentSetup` so it survives an engine restart.
//!
//! The Claude session is scoped for this run only (nothing is written into the person's ~/.claude):
//! `--strict-mcp-config --mcp-config <this Forge>` (no other MCP server; the config names the run, so Forge holds the
//! session to the run's projects and refuses every tool call once the run is over), `--settings` with only Forge's
//! reading and bookkeeping tools allowed (anything that sets or runs a command asks), a deny list (deploys, shares,
//! tunnels, Tailscale, `wsl --shutdown`, `git push`, reboots, .env-like files) and the guard-env hook (exec form, fails
//! closed), and a working folder whose CLAUDE.md holds the rules. Shell commands keep Claude's per-command approval.

use super::agent::{self, Agent, McpMode, Spawn};
use super::preflight::{self, Requirement};
use crate::engine::{Engine, ProjectView};
use crate::platform;
use crate::supervisor::State;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const KEY: &str = "agentSetup";
/// States of a run still going.
pub const ACTIVE: &[&str] = &["starting", "waiting", "copied", "working"];
pub const PHASES: &[&str] = &["hello", "find", "bring", "tools", "fix", "secrets", "start", "done", "blocked"];
pub const HELLO_WAIT_MS: u64 = 60_000;
pub const FALLBACK_MS: u64 = 180_000;
pub const QUIET_MS: u64 = 20 * 60_000;
/// No call from Claude for this long: it may be waiting at a permission prompt in its terminal.
pub const HUSH_MS: u64 = 3 * 60_000;
pub const EXPIRE_MS: u64 = 3 * 3600 * 1000;
const MAX_FIX: usize = 5;
const MAX_DAILY: usize = 5;

/// Forge tools a setup session may call without asking: reading, the run's own bookkeeping, finding and bringing in
/// projects, asking the person for a value, checking an install. Everything that sets or runs a command (add_service,
/// update_service, propose_manifest, start, make_it_work, restart, add_project...) keeps Claude's prompt.
pub const ALLOW: &[&str] = &[
    "mcp__forge__setup_progress",
    "mcp__forge__find_projects",
    "mcp__forge__bring_projects",
    "mcp__forge__requirements",
    "mcp__forge__set_env_from_user",
    "mcp__forge__env_names",
    "mcp__forge__check_install",
    "mcp__forge__list_projects",
    "mcp__forge__list_groups",
    "mcp__forge__list_workspaces",
    "mcp__forge__get_manifest",
    "mcp__forge__service_logs",
    "mcp__forge__logs_search",
    "mcp__forge__diagnose",
    "mcp__forge__code_search",
    "mcp__forge__code_outline",
    "mcp__forge__report_connections",
];

/// Shell and tool rules every setup session runs under (`--settings`). Deny wins over allow. A `*` matches any text
/// anywhere in the command (so `bash -c '... tailscale ...'` and `git -C x push` are caught too).
pub const DENY: &[&str] = &[
    "mcp__forge__deploy",
    "mcp__forge__rollback",
    "mcp__forge__share",
    "mcp__forge__close_share",
    "mcp__forge__new_project",
    "mcp__forge__stop_group",
    "mcp__forge__stop_all",
    // The forge plugin's own server (not bound to this run): the session uses only the `forge` server Forge gave it.
    "mcp__plugin_forge_forge",
    "Bash(*tailscale*)",
    "Bash(wsl*--shutdown*)",
    "Bash(wsl*--terminate*)",
    "Bash(wsl*--unregister*)",
    "Bash(wsl* -t *)",
    "Bash(*git* push*)",
    "Bash(*shutdown*)",
    "Bash(*reboot*)",
    "Bash(*poweroff*)",
    "PowerShell(*tailscale*)",
    "PowerShell(*wsl*--shutdown*)",
    "PowerShell(*wsl*--terminate*)",
    "PowerShell(*wsl*--unregister*)",
    "PowerShell(*wsl* -t *)",
    "PowerShell(*git* push*)",
    "PowerShell(*shutdown*)",
    "PowerShell(*Restart-Computer*)",
    "PowerShell(*Stop-Computer*)",
    // Values never reach Claude: the built-in file tools (Read, Grep, Glob) skip these anywhere on the disk.
    "Read(//**/.env)",
    "Read(//**/.env.local)",
    "Read(//**/.env.*.local)",
    "Read(//**/.env.development)",
    "Read(//**/.env.production)",
    "Read(//**/.env.staging)",
    "Read(//**/.env.test)",
    "Read(//**/.envrc)",
    "Read(//**/.dev.vars)",
    "Read(//**/.npmrc)",
    "Read(//**/.netrc)",
    "Read(//**/.pypirc)",
    "Read(//**/secrets.json)",
    "Read(//**/secrets.yaml)",
    "Read(//**/secrets.yml)",
    "Read(//**/secrets.toml)",
    "Read(//**/.secrets)",
    "Read(~/.aws/**)",
    "Read(~/.ssh/**)",
];

// the run ---------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Note {
    pub at: u64,
    pub phase: String,
    pub project: Option<String>,
    pub text: String,
}

/// How a project ran before the setup session first changed it (Undo puts this back).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Applied {
    pub project: String,
    /// Older runs only (a portfolio snapshot); Undo no longer uses it.
    pub snapshot: String,
    /// The project's services before.
    pub services: Vec<crate::store::Service>,
    /// The setup (manifest) that was applied before, if any.
    pub manifest: Option<String>,
    /// Its environment profiles and per-service overrides before (`profiles::snapshot`); None in older runs.
    pub env_profiles: Option<Value>,
    pub undone: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Skipped {
    pub project_id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Seen {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Counts {
    pub done: usize,
    pub total: usize,
    pub needs_you: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Run {
    /// `run-<6 hex>`: the agent echoes it in every setup_progress call.
    pub id: String,
    /// The projects this run is about; empty: the whole computer.
    pub projects: Vec<String>,
    /// claude | copy
    pub agent: String,
    /// starting | waiting | copied | working | done | stopped | closed | failed | expired
    pub state: String,
    /// What Forge says about it now (waiting for a login, quiet for a while...).
    pub message: Option<String>,
    pub how: String,
    /// When this session started (a "continue" starts a new one).
    pub started: u64,
    /// When the run first started.
    pub first_started: u64,
    pub hello_at: Option<u64>,
    pub ended: Option<u64>,
    pub last_call: Option<u64>,
    /// The agent's last phase (PHASES).
    pub phase: String,
    pub working_on: Option<String>,
    /// The agent's one-liners, newest last (50 kept), redacted.
    pub notes: Vec<Note>,
    /// Project ids in Forge when the run started: whatever comes in after is the run's.
    pub baseline: Vec<String>,
    /// Projects seen without a way to run (or crashing): the ones to fix.
    pub unknown: Vec<String>,
    /// Every missing tool seen during the run (so a tick can show what arrived).
    pub tools_seen: Vec<Seen>,
    /// The projects to start, fixed when the agent reaches that step.
    pub daily: Vec<String>,
    /// The scan's result once it finished (the scan itself lives in memory only): (found, places).
    pub found: Option<(usize, Vec<String>)>,
    /// Setups the agent applied (each after a snapshot: the person can go back).
    pub applied: Vec<Applied>,
    /// Repo files the agent says it changed.
    pub changed: Vec<String>,
    pub summary: Option<String>,
    pub counts: Counts,
    /// The celebration's numbers, kept when the run ends so they don't change later.
    #[serde(rename = "final")]
    pub final_: Option<Value>,
    pub marker: Option<String>,
    pub thread: Option<String>,
    pub link: Option<String>,
    /// The terminal installs Claude Code first.
    pub install: bool,
    /// The person asked to keep Claude Code connected to Forge afterwards.
    pub connect: bool,
    /// Values the person chose to leave for later.
    pub skipped: Vec<Skipped>,
    /// Every value Forge asked the person for during the run (so a saved one shows as saved, not as never asked).
    pub asked: Vec<Skipped>,
    /// The person closed the ended run's summary.
    pub dismissed: bool,
    pub last_slow: u64,
}

impl Run {
    pub fn machine(&self) -> bool {
        self.projects.is_empty()
    }
    pub fn active(&self) -> bool {
        ACTIVE.contains(&self.state.as_str())
    }
    /// Who does the work, for the person: "Claude", "T3 Code", "Your agent".
    pub fn who(&self) -> &'static str {
        who(&self.agent)
    }
    fn skipped(&self, project: &str, name: &str) -> bool {
        self.skipped.iter().any(|s| s.project_id == project && s.name == name)
    }
}

pub fn who(agent: &str) -> &'static str {
    match agent {
        "claude" => "Claude",
        _ => "Your agent",
    }
}

/// `who` inside a sentence ("Waiting for your agent", not "Waiting for Your agent").
pub fn mid(who: &str) -> &str {
    if who == "Your agent" { "your agent" } else { who }
}

fn lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(Default::default)
}

pub fn load(e: &Engine) -> Option<Run> {
    e.store.setting(KEY).filter(|v| v.is_object()).and_then(|v| serde_json::from_value(v).ok())
}

fn save(e: &Engine, r: &Run) {
    let _ = e.store.set_setting(KEY, &json!(r));
    // The run's own token stops counting when the run is over (R29).
    if !r.active() {
        crate::authority::drop_setup_tokens(e, &r.id);
    }
}

/// Changes the stored run under the lock. None when there is none.
fn update<T>(e: &Engine, f: impl FnOnce(&mut Run) -> T) -> Option<(Run, T)> {
    let _g = lock().lock().unwrap();
    let mut r = load(e)?;
    let before = r.clone();
    let out = f(&mut r);
    if r != before {
        save(e, &r);
    }
    Some((r, out))
}

pub fn is_active(e: &Engine) -> bool {
    load(e).is_some_and(|r| r.active())
}

fn now() -> u64 {
    crate::logs::now_ms()
}

/// The run as the UI and the agent see it (no baseline list, no file paths).
fn public(r: &Run) -> Value {
    let mut v = json!(r);
    if let Some(o) = v.as_object_mut() {
        for k in ["baseline", "marker", "lastSlow"] {
            o.remove(k);
        }
    }
    v
}

// facts -> checklist (pure) ------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Proj {
    pub id: String,
    pub name: String,
    pub ok: bool,
    pub failed: bool,
    pub url: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Secret {
    pub project_id: String,
    pub project: String,
    pub name: String,
    pub why: Option<String>,
}

/// What is true on this computer for the run, from Forge's own data.
#[derive(Clone, Debug, Default)]
pub struct Facts {
    /// "Claude", "T3 Code", "Your agent".
    pub who: String,
    pub machine: bool,
    pub hello: bool,
    pub phase: String,
    pub working_on: Option<String>,
    /// The scan of this run: (still looking, found, places with projects).
    pub scan: Option<(bool, usize, Vec<String>)>,
    /// Found and still waiting in Find projects.
    pub waiting: usize,
    pub bringing: bool,
    pub brought: usize,
    /// (label, present now)
    pub tools: Vec<(String, bool)>,
    pub fixes: Vec<Proj>,
    pub secrets: Vec<Secret>,
    /// Values the person left for later.
    pub skipped: usize,
    /// Values asked during the run that the person has since saved.
    pub given: usize,
    pub daily: Vec<Proj>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub label: String,
    /// todo | working | done | failed
    pub state: &'static str,
    pub project_id: Option<String>,
    pub url: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Item {
    pub id: &'static str,
    /// todo | working | done | needs-you | skipped | failed
    pub state: &'static str,
    pub title: String,
    pub detail: Option<String>,
    pub rows: Vec<Row>,
}

fn rank(phase: &str) -> usize {
    PHASES.iter().position(|p| *p == phase).map(|i| i + 1).unwrap_or(0)
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn and_list(v: &[String]) -> String {
    match v {
        [] => String::new(),
        [a] => a.clone(),
        [a, b] => format!("{a} and {b}"),
        [rest @ .., last] => format!("{}, and {last}", rest.join(", ")),
    }
}

/// The live checklist, in order. Projects runs leave out finding and bringing in.
pub fn checklist(f: &Facts) -> Vec<Item> {
    let past = |p: &str| rank(&f.phase) > rank(p) || f.phase == "done";
    let item = |id, state, title: String, detail: Option<String>, rows: Vec<Row>| Item { id, state, title, detail, rows };
    let who = if f.who.is_empty() { "Claude" } else { f.who.as_str() };
    let agent = if who == "Claude" { "Claude Code" } else { who };
    let mut v = vec![];
    v.push(if f.hello {
        item("connected", "done", format!("{agent} is connected"), None, vec![])
    } else {
        item("connected", "working", format!("Waiting for {} to connect", mid(agent)), (who == "Claude").then(|| "If the terminal asks you to log in or to trust a folder, answer it there.".into()), vec![])
    });
    if f.machine {
        v.push(match &f.scan {
            Some((true, n, _)) => item("found", "working", format!("Looking for your projects ({n} so far)"), None, vec![]),
            Some((false, 0, _)) => item("found", "done", "No projects in the usual folders".into(), None, vec![]),
            Some((false, n, places)) => {
                let shown: Vec<String> = places.iter().take(3).cloned().collect();
                let more = places.len().saturating_sub(3);
                let w = if more > 0 { format!("{} and {}", shown.join(", "), plural(more, "more folder", "more folders")) } else { and_list(&shown) };
                item("found", "done", format!("Found {}{}", plural(*n, "project", "projects"), if w.is_empty() { String::new() } else { format!(" in {w}") }), None, vec![])
            }
            None if past("find") => item("found", "skipped", "Find your projects".into(), None, vec![]),
            None => item("found", if f.hello && f.phase == "find" { "working" } else { "todo" }, "Find your projects".into(), None, vec![]),
        });
        let wait = (f.waiting > 0).then(|| format!("{} more you can add later", f.waiting));
        v.push(if f.bringing {
            item("brought", "working", "Bringing in your projects".into(), None, vec![])
        } else if f.brought > 0 {
            item("brought", "done", format!("Added {} to Forge", plural(f.brought, "project", "projects")), wait, vec![])
        } else if matches!(f.scan, Some((false, 0, _))) || past("bring") {
            item("brought", "skipped", "Nothing new to bring in".into(), None, vec![])
        } else {
            item("brought", "todo", "Bring in the ones you use".into(), None, vec![])
        });
    }
    // Tools
    let missing = f.tools.iter().filter(|t| !t.1).count();
    let rows: Vec<Row> = f.tools.iter().map(|(l, ok)| Row { label: l.clone(), state: if *ok { "done" } else if f.phase == "tools" { "working" } else { "todo" }, project_id: None, url: None }).collect();
    v.push(if f.tools.is_empty() {
        if past("tools") { item("tools", "done", "Nothing to install".into(), None, vec![]) } else { item("tools", "todo", "Install what's missing".into(), None, vec![]) }
    } else if missing == 0 {
        item("tools", "done", format!("Installed {}", plural(f.tools.len(), "tool", "tools")), None, rows)
    } else if f.phase == "done" {
        item("tools", "skipped", format!("{} not installed", plural(missing, "tool", "tools")), Some("Left for later".into()), rows)
    } else if f.phase == "tools" {
        item("tools", "working", "Installing tools".into(), Some(format!("{} to go", missing)), rows)
    } else {
        item("tools", "todo", format!("Install {}", plural(missing, "missing tool", "missing tools")), None, rows)
    });
    // Fixes
    let fixed = f.fixes.iter().filter(|p| p.ok).count();
    let rows: Vec<Row> = f
        .fixes
        .iter()
        .map(|p| Row {
            label: p.name.clone(),
            state: if p.ok {
                "done"
            } else if f.working_on.as_deref() == Some(p.id.as_str()) && f.phase == "fix" {
                "working"
            } else if p.failed {
                "failed"
            } else {
                "todo"
            },
            project_id: Some(p.id.clone()),
            url: p.url.clone(),
        })
        .collect();
    v.push(if f.fixes.is_empty() {
        if past("fix") { item("fixed", "done", "Every project knows how to run".into(), None, vec![]) } else { item("fixed", "todo", "Fix what Forge can't run yet".into(), None, vec![]) }
    } else if fixed == f.fixes.len() {
        item("fixed", "done", format!("Fixed {}", plural(fixed, "project", "projects")), None, rows)
    } else if f.phase == "fix" {
        let name = f.working_on.as_ref().and_then(|w| f.fixes.iter().find(|p| &p.id == w)).map(|p| p.name.clone());
        item("fixed", "working", name.map(|n| format!("Fixing {n}")).unwrap_or_else(|| "Fixing what Forge can't run".into()), Some("Forge couldn't tell how to run these".into()), rows)
    } else if past("fix") {
        item("fixed", "skipped", format!("Fixed {} of {}", fixed, f.fixes.len()), Some("The rest are left for later".into()), rows)
    } else {
        item("fixed", "todo", format!("Fix {}", plural(f.fixes.len() - fixed, "project Forge can't run", "projects Forge can't run")), None, rows)
    });
    // Values only the person knows
    let rows: Vec<Row> = f.secrets.iter().map(|s| Row { label: format!("{} · {}", s.project, s.name), state: "todo", project_id: Some(s.project_id.clone()), url: None }).collect();
    v.push(if !f.secrets.is_empty() {
        item("secrets", "needs-you", format!("{} {} you", plural(f.secrets.len(), "value", "values"), if f.secrets.len() == 1 { "needs" } else { "need" }), Some(format!("Type them here. {who} never sees them.")), rows)
    } else if f.skipped > 0 && f.given > 0 {
        item("secrets", "skipped", format!("Saved {}, {} left for later", plural(f.given, "value", "values"), f.skipped), Some("The project's Env vars tab asks for the rest".into()), vec![])
    } else if f.skipped > 0 {
        item("secrets", "skipped", format!("{} left for later", plural(f.skipped, "value", "values")), Some("The project's Env vars tab asks for them".into()), vec![])
    } else if f.given > 0 {
        item("secrets", "done", format!("Saved {}", plural(f.given, "value", "values")), Some(format!("{who} never saw {}.", if f.given == 1 { "it" } else { "them" })), vec![])
    } else if past("secrets") {
        item("secrets", "done", "No values needed from you".into(), None, vec![])
    } else {
        item("secrets", "todo", "Values only you know".into(), Some(format!("Forge asks you here; {} never sees them", mid(who))), vec![])
    });
    // Start
    let running = f.daily.iter().filter(|p| p.ok).count();
    let rows: Vec<Row> = f.daily.iter().map(|p| Row { label: p.name.clone(), state: if p.ok { "done" } else if p.failed { "failed" } else if f.phase == "start" { "working" } else { "todo" }, project_id: Some(p.id.clone()), url: p.url.clone() }).collect();
    let title = "Start the projects you use every day".to_string();
    v.push(if f.daily.is_empty() {
        if f.phase == "done" { item("started", "skipped", "Nothing to start yet".into(), None, vec![]) } else { item("started", "todo", title, None, vec![]) }
    } else if running == f.daily.len() {
        item("started", "done", format!("{} running", plural(running, "project", "projects")), None, rows)
    } else if f.phase == "start" {
        item("started", "working", title, Some(format!("{running} of {} running", f.daily.len())), rows)
    } else if f.phase == "done" {
        item("started", if f.daily.iter().any(|p| p.failed) { "failed" } else { "skipped" }, format!("{running} of {} running", f.daily.len()), None, rows)
    } else {
        item("started", "todo", title, None, rows)
    });
    v
}

fn counts(items: &[Item], needs: usize) -> Counts {
    Counts { done: items.iter().filter(|i| matches!(i.state, "done" | "skipped")).count(), total: items.len(), needs_you: needs }
}

// gathering facts ------------------------------------------------------------------------------------------------------

/// Readable name of a requirement id: `runtime:node@>=20` -> "Node.js 20".
pub fn nice_need(id: &str) -> String {
    let rest = id.split_once(':').map(|x| x.1).unwrap_or(id);
    let (name, v) = rest.split_once('@').map(|(n, v)| (n, Some(v))).unwrap_or((rest, None));
    let pretty = super::tools::get(name).map(|t| t.name.to_string()).unwrap_or_else(|| name.to_string());
    match v.map(|v| v.trim_start_matches(">=").trim_start_matches('^').trim_start_matches('~')) {
        Some(v) if !v.is_empty() => format!("{pretty} {v}"),
        _ => pretty,
    }
}

/// A requirement an install fixes (not a secret, not hardware, not a database Forge provisions itself).
fn is_tool(r: &Requirement) -> bool {
    preflight::blocking(r) && matches!(r.kind.as_str(), "runtime" | "tool" | "system-lib")
}

/// The run's projects, most recently touched first.
fn scope_of(run: &Run, views: &[ProjectView]) -> Vec<String> {
    let mut v: Vec<&ProjectView> = if run.machine() { views.iter().filter(|p| !run.baseline.contains(&p.project.id)).collect() } else { views.iter().filter(|p| run.projects.contains(&p.project.id)).collect() };
    v.sort_by_key(|p| std::cmp::Reverse(p.last_touched.unwrap_or(0)));
    v.into_iter().map(|p| p.project.id.clone()).collect()
}

fn proj(v: &ProjectView) -> Proj {
    Proj {
        id: v.project.id.clone(),
        name: v.project.name.clone(),
        ok: v.services.iter().any(|s| s.state == State::Running),
        failed: v.services.iter().any(|s| s.state == State::Crashed),
        url: v.services.iter().filter(|s| s.state == State::Running).find_map(|s| s.url.clone()),
    }
}

/// Reads Forge's data for the run; remembers what it saw (tools that were missing, projects to fix).
fn gather(e: &Engine, run: &mut Run) -> Facts {
    let views = e.views();
    let scope = scope_of(run, &views);
    let by = |id: &str| views.iter().find(|v| v.project.id == id);
    let mut missing_now: BTreeSet<String> = BTreeSet::new();
    for pid in &scope {
        let reqs = preflight::cached(e, pid).map(|x| x.0).unwrap_or_default();
        for r in reqs.iter().filter(|r| is_tool(r)) {
            missing_now.insert(r.id.clone());
            if !run.tools_seen.iter().any(|s| s.id == r.id) {
                run.tools_seen.push(Seen { id: r.id.clone(), label: nice_need(&r.id) });
            }
        }
        if let Some(v) = by(pid)
            && (v.services.is_empty() || v.services.iter().any(|s| s.state == State::Crashed))
            && !run.unknown.contains(pid)
        {
            run.unknown.push(pid.clone());
        }
    }
    let fixes: Vec<Proj> = run.unknown.iter().filter(|id| scope.contains(id)).filter_map(|id| by(id)).map(|v| Proj { ok: !v.services.is_empty() && v.services.iter().any(|s| s.state == State::Running), ..proj(v) }).collect();
    let daily_ids: Vec<String> = if !run.daily.is_empty() {
        run.daily.clone()
    } else if !run.machine() {
        scope.clone()
    } else {
        scope.iter().filter(|id| by(id).is_some_and(|v| !v.services.is_empty()) && !run.unknown.contains(id)).take(MAX_DAILY).cloned().collect()
    };
    let secrets: Vec<Secret> = e
        .pending_secrets()
        .iter()
        .filter(|x| x["projectId"].as_str().is_some_and(|p| scope.iter().any(|s| s == p)) || x["at"].as_u64().is_some_and(|at| at >= run.first_started.max(1).min(run.started)))
        .filter(|x| !run.skipped(x["projectId"].as_str().unwrap_or(""), x["name"].as_str().unwrap_or("")))
        .map(|x| {
            let pid = x["projectId"].as_str().unwrap_or("").to_string();
            Secret { project: by(&pid).map(|v| v.project.name.clone()).unwrap_or_else(|| pid.clone()), project_id: pid, name: x["name"].as_str().unwrap_or("").to_string(), why: x["why"].as_str().map(String::from) }
        })
        .collect();
    for s in &secrets {
        if !run.asked.iter().any(|a| a.project_id == s.project_id && a.name == s.name) {
            run.asked.push(Skipped { project_id: s.project_id.clone(), name: s.name.clone() });
        }
    }
    let given = run.asked.iter().filter(|a| !run.skipped(&a.project_id, &a.name) && !secrets.iter().any(|s| s.project_id == a.project_id && s.name == a.name)).count();
    let mut scan = if run.machine() { crate::bring::scan_view(e).filter(|s| s.started as u64 >= run.first_started.max(1).min(run.started)).map(|s| (s.running, s.found, s.places.iter().filter(|p| p.count > 0).map(|p| p.label.clone()).collect::<Vec<_>>())) } else { None };
    match &scan {
        Some((false, n, places)) => run.found = Some((*n, places.clone())),
        None => scan = run.found.clone().map(|(n, p)| (false, n, p)),
        _ => {}
    }
    let bringing = run.machine() && crate::bring::current_job(e).is_some_and(|j| j.started as u64 >= run.first_started.max(1).min(run.started) && !j.done && !j.undone);
    Facts {
        who: run.who().into(),
        machine: run.machine(),
        hello: run.hello_at.is_some(),
        phase: run.phase.clone(),
        working_on: run.working_on.clone(),
        scan,
        waiting: if run.machine() { crate::bring::found_count(e) } else { 0 },
        bringing,
        brought: if run.machine() { scope.len() } else { 0 },
        tools: run.tools_seen.iter().map(|s| (s.label.clone(), !missing_now.contains(&s.id))).collect(),
        fixes,
        secrets,
        skipped: run.skipped.len(),
        given,
        daily: daily_ids.iter().filter_map(|id| by(id)).map(proj).collect(),
    }
}

// the request ------------------------------------------------------------------------------------------------------------

/// What the request names besides the computer.
pub struct PromptCtx {
    pub places: Vec<String>,
    /// (id, folder) of a Projects run.
    pub projects: Vec<(String, String)>,
    pub max_fix: usize,
}

const RULES: &str = "- You never see env values. Never open, print, copy or search .env files or key files (Forge blocks it). For a
  missing setting call set_env_from_user with a one-line why; the person types it into Forge. Don't wait for it.
- Before a command that needs sudo or an admin prompt, say in one line what it does; the person types the password.
  Prefer installs that need no admin (mise, uv, Homebrew, winget, official user installers).
- Never touch Tailscale, VPNs, SSH keys or config, firewall, DNS or network settings, WSL settings (.wslconfig,
  wsl --shutdown). Never reboot or log out.
- Run projects only through Forge (start, make_it_work). No dev servers in your shell, no curl to Forge.
- One heavy thing at a time (an install, a start): this computer has limited memory.
- In the person's repos prefer Forge-side fixes (add_service, update_service, connect, propose_manifest with
  apply: true). Edit repo files only when a project can't run otherwise; never commit, push or delete files.
  Remember every file you change.
- Install only what these projects need. No editors, other agents or unrelated upgrades.
- If one thing takes more than about 10 minutes, leave it, say why, move on.
";

/// The CLAUDE.md in the setup folder: the rules, so they survive a long session.
pub fn rules_md() -> String {
    format!("# Forge setup session: rules\n\nForge (the app that runs this person's projects) started you for a setup run; the run id is in the request.\nIf setup_progress says stop, stop at once and tell the person.\n\n{RULES}")
}

/// The request. Built from names, paths and the catalogue only: never from env values, logs or typed text.
pub fn prompt(here: &agent::Here, run: &Run, ctx: &PromptCtx) -> String {
    let id = &run.id;
    let wsl = here.wsl.as_ref().map(|w| format!(", inside WSL \"{w}\": install Linux tools inside this Linux, not on Windows")).unwrap_or_default();
    let managers = if here.managers.is_empty() { "none found".to_string() } else { here.managers.join(", ") };
    let places = if ctx.places.is_empty() { "the usual ones".to_string() } else { ctx.places.join(", ") };
    let mut s = format!(
        "Forge, the app that runs this person's projects, handed you the setup of this computer. They chose \"Let Claude set everything up\": they approve your commands and type passwords and secret values, nothing else. Use Forge's tools (the \"forge\" MCP server), report to Forge as you go, and end with a short report.\n\nSetup run: {id}\nThis computer: {}, {}{wsl}.\nInstallers here: {managers}.\n",
        here.distro, here.arch
    );
    if run.machine() {
        s.push_str(&format!("Code folders Forge will look in: {places}.\n"));
    }
    s.push_str("\nRules (also in CLAUDE.md in this folder):\n");
    s.push_str(RULES);
    s.push_str(&format!("\nSteps. Call setup_progress with runId \"{id}\" at the start of each step and before each project. It answers what is left and may say stop: then stop at once and tell the person.\n1. setup_progress phase \"hello\". If you don't have the forge tools, stop and tell the person: \"Connect Forge first: in Forge, Setup > Connect Claude Code.\"\n"));
    if run.machine() {
        s.push_str("2. find_projects. Don't search the disk yourself.\n3. bring_projects with paths \"preselected\". The rest wait in Forge's Find projects list; mention it in the report.\n");
    } else {
        let list: Vec<String> = ctx.projects.iter().map(|(id, path)| format!("{id} ({path})")).collect();
        s.push_str(&format!("2. These projects are already in Forge: {}. Work only on them.\n", list.join(", ")));
    }
    s.push_str(&format!(
        "4. Tools: phase \"tools\"; install each tool setup_progress lists (Forge's suggestions first), then check_install. Skip what needs special hardware or what the person declines.\n5. Fix: for each project in todo.unknown (most recent first, at most {}): phase \"fix\" with its projectId, then requirements, get_manifest, its README and manifests (never .env), make it runnable, start it, and diagnose / service_logs if it fails.\n6. Secrets: phase \"secrets\"; for each name in todo.secrets, set_env_from_user with a short why. Never invent values or placeholders.\n7. Start: phase \"start\", then make_it_work for each project in todo.daily, one at a time. If one fails, try one fix, else leave it for later.\n8. setup_progress phase \"done\" with summary (up to 6 lines) and changed (every file you edited). Then tell the person what runs and where (localhost links), what is left for them, and every file you changed.\n",
        ctx.max_fix
    ));
    s
}

/// Claude Code settings for this session only (`--settings`): Forge's reading and bookkeeping tools allowed (the rest
/// ask), the risky ones, machine-wide commands and .env-like files denied, the folders it may read (`dirs`, as settings
/// rather than `--add-dir`: no folder name ever reaches a command line), and the guard-env hook in exec form (no shell,
/// so no quoting on any OS) that blocks the call when it fails or times out. `exe` is this forge executable.
pub fn claude_settings(exe: &Path, port: u16, dirs: &[String]) -> Value {
    json!({
        "permissions": {"allow": ALLOW, "deny": DENY, "additionalDirectories": dirs},
        "hooks": {"PreToolUse": [{
            "matcher": "Read|Grep|Glob|Bash|PowerShell|Edit|Write|MultiEdit|NotebookEdit",
            "hooks": [{"type": "command", "command": exe.to_string_lossy(), "args": ["hook", "guard-env", "--setup", "--port", port.to_string()], "timeout": 10, "onFailure": "block"}]
        }]}
    })
}

// routes -----------------------------------------------------------------------------------------------------------------

/// What the welcome's agent card needs to pick its words.
pub fn ready(e: &Engine) -> Value {
    let a = agent::agents(e, false);
    json!({
        "claude": a.claude.is_some(),
        "claudeFrom": a.claude_from,
        "forgeConnected": a.forge_mcp,
        "terminal": a.terminal,
        "installer": agent::installer(),
        "installLine": agent::claude_install_line(),
        "preferred": a.preferred,
        "os": platform::OS,
        // Where Claude's window opens: this WSL, or the distro Claude Code was found in (Forge on Windows).
        "wsl": platform::in_wsl().then(|| std::env::var("WSL_DISTRO_NAME").ok()).flatten().or(a.claude_wsl.clone()),
        // Native Windows Claude Code runs its commands in Git Bash (Claude in WSL has its Linux shell).
        "git": !cfg!(windows) || a.claude_wsl.is_some() || platform::which("git").is_some(),
    })
}

fn bad(m: impl Into<String>) -> (u16, String) {
    (400, m.into())
}

fn exe() -> PathBuf {
    crate::update::kind::launch_path().unwrap_or_else(|_| PathBuf::from("forge"))
}

/// POST /api/setup/agent-setup: `{agent?, installClaude?, connect?, projects?, remember?, print?, continue?}`.
pub fn start(e: &Engine, b: &Value) -> Result<Value, (u16, String)> {
    let flag = |k: &str| b[k].as_bool().unwrap_or(false);
    let mut ids: Vec<String> = vec![];
    for x in b["projects"].as_array().into_iter().flatten().filter_map(|v| v.as_str()) {
        let p = e.project(x).map_err(|m| (404, m))?;
        if !ids.contains(&p.id) {
            ids.push(p.id);
        }
    }
    let busy = |r: &Run| (409, format!("{} is already setting things up. Follow it from the Projects page, or stop it first.", r.who()));
    let existing = load(e);
    // "Ask Claude to continue": the same run, a new session.
    let resume = flag("continue").then(|| existing.clone()).flatten().filter(|r| !r.active() && r.state != "done");
    if let Some(r) = existing.as_ref().filter(|r| r.active())
        && !flag("print")
    {
        return Err(busy(r));
    }
    let agent = match b["agent"].as_str().filter(|x| !x.is_empty()) {
        Some(x) => Agent::parse(x).ok_or_else(|| bad(format!("unknown agent {x}: claude or copy")))?,
        None => match resume.as_ref().and_then(|r| Agent::parse(&r.agent)).or_else(|| agent::preferred(e)) {
            Some(a) => a,
            None if flag("print") => Agent::Copy,
            None => return Err(bad("pick Claude Code, T3 Code or Copy")),
        },
    };
    let here = agent::here();
    let places: Vec<String> = crate::bring::look_in_home(e, false, &platform::home()).into_iter().filter(|p| p.checked).map(|p| p.path).collect();
    // "Copy the request" while a run waits: the same run id.
    let live = existing.clone().filter(|r| r.active() && flag("print"));
    let t = now();
    let mut run = match resume.clone().or(live.clone()) {
        Some(mut r) => {
            if live.is_none() {
                // A new session of an ended run: its own clock, greeting and ending.
                r.first_started = if r.first_started == 0 { r.started } else { r.first_started };
                r.started = t;
                r.hello_at = None;
                r.last_call = None;
                r.final_ = None;
                r.summary = None;
                r.dismissed = false;
                r.state = "waiting".into();
                r.message = None;
                r.ended = None;
            }
            r.agent = agent.id().into();
            r
        }
        None => Run {
            id: format!("run-{}", crate::vault::hex(&crate::vault::random_bytes::<3>())),
            projects: ids.clone(),
            agent: agent.id().into(),
            state: "waiting".into(),
            started: t,
            first_started: t,
            phase: String::new(),
            baseline: e.store.projects().into_iter().map(|p| p.id).collect(),
            ..Default::default()
        },
    };
    let ctx = PromptCtx {
        places: places.iter().map(|p| crate::bring::tilde(p)).collect(),
        projects: run.projects.iter().filter_map(|id| e.project(id).ok()).map(|p| (p.id, p.path)).collect(),
        max_fix: if run.machine() { MAX_FIX } else { run.projects.len().max(1) },
    };
    let mut text = prompt(&here, &run, &ctx);
    if resume.is_some() {
        text = format!("Continue an earlier Forge setup run: call setup_progress with runId \"{}\" first and carry on from what it lists.\n\n{text}", run.id);
    }
    // Claude may read the run's own project folders without asking; a whole-computer run gets none up front (it asks).
    let dirs: Vec<String> = ctx.projects.iter().map(|(_, p)| platform::native_path(p).to_string_lossy().into_owned()).collect();
    let settings = claude_settings(&exe(), crate::port(), &dirs);
    if flag("print") {
        return Ok(json!({"prompt": text, "settings": settings, "rules": rules_md()}));
    }
    // Who can do it.
    let a = agent::agents(e, true);
    let install = agent == Agent::Claude && a.claude.is_none();
    if install && (!flag("installClaude") || agent::installer().is_none()) {
        return Err(bad("Claude Code isn't on this computer: install it first, or let Forge install it (installClaude)"));
    }
    // The session's hook needs exec form (no shell): an older Claude Code would run Forge itself as the hook.
    if agent == Agent::Claude
        && let Some(v) = agent::claude_version_of(&a)
        && v < agent::SETUP_MIN_CLAUDE
    {
        let (x, y, z) = agent::SETUP_MIN_CLAUDE;
        return Err(bad(format!("Claude Code {}.{}.{} is too old for a setup run (it needs {x}.{y}.{z} or newer): run \"claude update\" in a terminal, then try again", v.0, v.1, v.2)));
    }
    let connect = flag("connect") && !a.forge_mcp;
    // Claimed under the lock before anything opens: a second start (the card and the CLI at once) gets 409.
    let previous = {
        let _g = lock().lock().unwrap();
        let cur = load(e);
        if let Some(r) = cur.as_ref().filter(|r| r.active()) {
            return Err(busy(r));
        }
        let mut claim = run.clone();
        claim.state = "starting".into();
        save(e, &claim);
        cur
    };
    let undo_claim = || {
        let _g = lock().lock().unwrap();
        if load(e).is_some_and(|r| r.id == run.id && r.state == "starting") {
            match &previous {
                Some(p) => save(e, p),
                None => {
                    let _ = e.store.set_setting(KEY, &Value::Null);
                }
            }
        }
    };
    let mut notes: Vec<String> = vec![];
    let desk = match agent::desk_with(&e.data, "setup", &rules_md()) {
        Ok(d) => d,
        Err(x) => {
            undo_claim();
            return Err(bad(x));
        }
    };
    let sp = agent::spawn(
        e,
        agent,
        Spawn {
            slug: "setup".into(),
            cwd: desk,
            prompt: text.clone(),
            mcp: McpMode::Strict,
            settings: Some(settings),
            add_dirs: vec![],
            install_claude: install,
            connect: install && connect,
            name: Some("Forge setup".into()),
            mcp_env: vec![
                ("FORGE_SETUP_RUN".into(), run.id.clone()),
                ("FORGE_SETUP_TOKEN".into(), crate::authority::issue_setup_token(e, &run.id)),
                ("FORGE_PORT".into(), crate::port().to_string()),
            ],
        },
    );
    let sp = match sp {
        Ok(sp) => sp,
        Err(x) => {
            undo_claim();
            return Err(bad(x));
        }
    };
    // Only now that the session is open: keep Claude Code connected (the install chain connects by itself).
    if connect && agent == Agent::Claude && a.claude.is_some() {
        match agent::connect_claude(e) {
            Ok(_) => notes.push("Claude Code is connected to Forge for every folder".into()),
            Err(x) => notes.push(format!("Couldn't connect Claude Code to Forge: {x}")),
        }
    }
    if flag("remember") && agent::preferred(e) != Some(agent) {
        let _ = e.store.set_setting("agent", &json!(agent.id()));
    }
    run.state = if sp.copied { "copied".into() } else { "waiting".into() };
    run.how = sp.how.clone();
    run.marker = sp.marker.map(|m| m.to_string_lossy().into_owned());
    run.thread = sp.thread;
    run.link = sp.link;
    run.install = install;
    run.connect = connect;
    for n in &notes {
        run.notes.push(Note { at: now(), phase: "forge".into(), project: None, text: n.clone() });
    }
    {
        let _g = lock().lock().unwrap();
        // Progress may already have arrived (a fast agent): keep what it wrote, add what the launch knows.
        let cur = load(e).filter(|r| r.id == run.id);
        let merged = match cur {
            Some(mut c) if c.state != "starting" => {
                c.how = run.how.clone();
                c.marker = run.marker.clone();
                c.thread = run.thread.clone();
                c.link = run.link.clone();
                c.install = run.install;
                c.connect = run.connect;
                c.notes.extend(run.notes.iter().filter(|n| n.phase == "forge").cloned());
                c
            }
            _ => run.clone(),
        };
        save(e, &merged);
        run = merged;
    }
    e.store.add_event("setup.agent", run.projects.first().map(String::as_str), Some(&run.id), &format!("Setup handed to {}{}", agent.label(), if run.machine() { String::new() } else { format!(" ({})", run.projects.join(", ")) }));
    e.bump();
    Ok(json!({"run": public(&run), "how": sp.how, "prompt": text, "agent": agent}))
}

/// POST /api/setup/agent-setup/stop. The agent hears "stop" on its next call (Forge can't close its terminal).
pub fn stop(e: &Engine) -> Value {
    let r = update(e, |r| {
        if r.active() {
            r.state = "stopped".into();
            r.ended = Some(now());
            r.message = Some(match r.agent.as_str() {
                "claude" => "Stopped. Forge no longer runs anything Claude asks; close its terminal window too.".into(),
                _ => "Stopped. Forge no longer runs anything for this setup; tell your agent to stop too.".into(),
            });
            true
        } else {
            false
        }
    });
    if let Some((r, true)) = &r {
        e.store.add_event("setup.agent", None, Some(&r.id), "Setup run stopped");
        e.bump();
    }
    json!({"run": r.map(|x| public(&x.0))})
}

/// GET /api/setup/agent-setup: the card's words, the run, its checklist, the values asked for, the latest notes.
pub fn view(e: &Engine) -> Value {
    let ready = ready(e);
    // Gathered under the lock on the stored run (never a stale copy saved over newer progress or a Stop).
    let Some((run, f)) = update(e, |r| gather(e, r)) else { return json!({"ready": ready, "run": null}) };
    let items = checklist(&f);
    let settled = items.iter().all(|i| matches!(i.state, "done" | "skipped" | "needs-you" | "failed"));
    let celebrate = run.state == "done" || (run.state == "closed" && settled);
    let notes: Vec<&Note> = run.notes.iter().rev().take(5).collect();
    let undo: Vec<Value> = run.applied.iter().filter(|a| !a.undone).map(|a| json!({"project": a.project, "name": e.project(&a.project).map(|p| p.name).unwrap_or_default()})).collect();
    let views = e.views();
    let running: Vec<Value> = scope_of(&run, &views).iter().filter_map(|id| views.iter().find(|v| &v.project.id == id)).filter(|v| v.running).map(|v| json!(proj(v))).collect();
    json!({
        "ready": ready,
        "run": public(&run),
        "checklist": items,
        "secrets": f.secrets,
        "skipped": run.skipped,
        "daily": f.daily,
        "running": running,
        "fixes": f.fixes,
        "notes": notes,
        "celebrate": celebrate,
        "final": run.final_.clone().unwrap_or_else(|| final_counts(e, &run, &f)),
        "applied": undo,
        "counts": counts(&items, f.secrets.len()),
    })
}

/// The celebration's numbers.
fn final_counts(e: &Engine, run: &Run, f: &Facts) -> Value {
    let views = e.views();
    let scope = scope_of(run, &views);
    let running = scope.iter().filter(|id| views.iter().any(|v| &v.project.id == *id && v.running)).count();
    let left = f.fixes.iter().filter(|p| !p.ok).count() + f.secrets.len() + f.skipped + f.daily.iter().filter(|p| p.failed).count();
    json!({"projects": scope.len(), "running": running, "fixed": f.fixes.iter().filter(|p| p.ok).count(), "left": left, "changed": run.changed.len()})
}

/// For /api/state (every change wakes the UI): small, from the stored run only.
/// An ended run stays until the person closes it (an unfinished setup is never silently forgotten).
pub fn summary(e: &Engine) -> Value {
    match load(e) {
        Some(r) if r.active() || !r.dismissed => {
            // A whole-computer run: the projects it covers (rows show "Claude is on it", not "Get it ready").
            let in_scope: Vec<String> = if r.active() && r.machine() { e.store.projects().into_iter().map(|p| p.id).filter(|id| !r.baseline.contains(id)).collect() } else { r.projects.clone() };
            let left = r.final_.as_ref().and_then(|f| f["left"].as_u64()).unwrap_or(0);
            json!({
                "id": r.id, "state": r.state, "phase": r.phase, "agent": r.agent, "projects": r.projects, "workingOn": r.working_on,
                "done": r.counts.done, "total": r.counts.total, "needsYou": r.counts.needs_you, "message": r.message, "inScope": in_scope,
                "left": left, "connect": r.connect,
            })
        }
        _ => Value::Null,
    }
}

/// POST /api/setup/agent-setup/dismiss: the person closed an ended run's summary.
pub fn dismiss(e: &Engine) -> Value {
    let r = update(e, |r| {
        if !r.active() {
            r.dismissed = true;
        }
    });
    e.bump();
    json!({"run": r.map(|x| public(&x.0))})
}

/// POST /api/setup/agent-setup/skip-value `{projectId, name}`: leave one value for later (the ask leaves the list).
pub fn skip_value(e: &Engine, b: &Value) -> Result<Value, (u16, String)> {
    let pid = b["projectId"].as_str().filter(|x| !x.is_empty()).ok_or_else(|| bad("projectId"))?;
    let name = b["name"].as_str().filter(|x| !x.is_empty()).ok_or_else(|| bad("name"))?;
    e.secret_given(pid, name);
    let _ = update(e, |r| {
        if !r.skipped(pid, name) {
            r.skipped.push(Skipped { project_id: pid.into(), name: name.into() });
        }
    });
    e.bump();
    Ok(json!({"skipped": true}))
}

/// True when a project is part of an active run (the "Claude is on it" tag, the apply gate).
pub fn in_scope(e: &Engine, project: &str) -> bool {
    load(e).filter(|r| r.active()).is_some_and(|r| covers(e, &r, project))
}

fn covers(e: &Engine, r: &Run, project: &str) -> bool {
    if r.machine() { !r.baseline.iter().any(|b| b == project) && e.store.project(project).is_some() } else { r.projects.iter().any(|p| p == project) }
}

/// The applied setup (manifest) id of a project, if any.
fn applied_manifest(e: &Engine, project: &str) -> Option<String> {
    e.store.with(|c| c.query_row("SELECT id FROM project_manifests WHERE project_id=?1 AND status='applied' ORDER BY decided_at DESC LIMIT 1", [project], |r| r.get::<_, String>(0))).ok()
}

/// Before the setup session first changes how a project runs: remember how it ran (Undo puts it back).
pub fn record_before(e: &Engine, project: &str) {
    let services = e.store.services(Some(project));
    let manifest = applied_manifest(e, project);
    let profiles = crate::ext::envplus::profiles::snapshot(e, project);
    let _ = update(e, |r| {
        if !r.applied.iter().any(|a| a.project == project && !a.undone) {
            r.applied.push(Applied { project: project.into(), services, manifest, env_profiles: Some(profiles), ..Default::default() });
        }
    });
}

/// POST /api/setup/agent-setup/undo `{project}`: the project runs as it did before the setup session changed it
/// (its services and applied setup). Files the agent edited stay as they are; nothing else (git, databases) moves.
pub fn undo(e: &Engine, b: &Value) -> Result<Value, (u16, String)> {
    let pid = b["project"].as_str().filter(|x| !x.is_empty()).ok_or_else(|| bad("project"))?;
    let run = load(e).ok_or((404, "no setup run".to_string()))?;
    let a = run.applied.iter().find(|a| a.project == pid && !a.undone).cloned().ok_or((404, "nothing to undo for this project".to_string()))?;
    let p = e.project(pid).map_err(|x| (404, x))?;
    let _ = e.stop(&p.id, None);
    for s in e.store.services(Some(&p.id)) {
        if !a.services.iter().any(|o| o.id == s.id) {
            e.store.delete_service(&s.id).map_err(|x| (500, x))?;
        }
    }
    for s in &a.services {
        e.store.upsert_service(s).map_err(|x| (500, x))?;
    }
    if let Some(snap) = &a.env_profiles {
        crate::ext::envplus::profiles::restore(e, &p.id, snap).map_err(|x| (500, x))?;
    }
    let now_s = crate::store::now();
    e.store
        .with(|c| {
            c.execute("UPDATE project_manifests SET status='superseded', decided_at=?1 WHERE project_id=?2 AND status='applied'", rusqlite::params![now_s, p.id])?;
            if let Some(m) = &a.manifest {
                c.execute("UPDATE project_manifests SET status='applied' WHERE id=?1", rusqlite::params![m])?;
            }
            Ok(())
        })
        .map_err(|x| (500, x))?;
    let _ = update(e, |r| {
        for x in r.applied.iter_mut().filter(|x| x.project == pid) {
            x.undone = true;
        }
    });
    e.store.add_event("setup.agent", Some(&p.id), Some(&run.id), &format!("{}: back to how it ran before the setup", p.name));
    e.bump();
    Ok(json!({"undone": true, "project": p.id}))
}

/// Forge tools a setup session may call at any time without touching a project.
const READ_TOOLS: &[&str] = &[
    "setup_progress", "list_projects", "list_groups", "list_workspaces", "get_manifest", "service_logs", "logs_search", "diagnose", "env_names",
    "requirements", "check_install", "code_search", "code_outline", "get_canvas", "deploy_status",
    "list_templates", "get_blueprint", "env_files", "deploy_targets",
    "database_sizes",
];
/// Tools that change how a project runs (Undo covers them). `environment_profile` only when it sets something.
/// `switch_environment` changes what runs, not how: it is neither a read nor here (Claude asks the person for it, as
/// for `start`: not in ALLOW).
const RUN_CHANGES: &[&str] = &["add_service", "update_service", "propose_manifest", "connect", "link_services", "add_environment", "environment_profile"];

/// `environment_profile` with only projectId / environment / check: a read.
fn profile_read(tool: &str, a: &Value) -> bool {
    tool == "environment_profile" && !crate::ext::envplus::PROFILE_SETTERS.iter().any(|k| a.get(*k).is_some())
}

/// Every tool call of a session Forge started for setup run `run_id` passes here first: nothing once the run is over
/// or replaced, only the run's projects, no group-wide stops, no new folders in a Projects run. Before the first change
/// to how a project runs, Forge remembers how it ran (Undo).
pub fn gate(e: &Engine, run_id: &str, tool: &str, a: &Value) -> Result<(), String> {
    if tool == "setup_progress" {
        return Ok(());
    }
    let over = "This setup run is over (stopped in Forge, or a newer one started): Forge runs nothing more for it. Stop and tell the person.".to_string();
    let r = load(e).filter(|r| r.id == run_id && r.active()).ok_or(over)?;
    let pid = a["projectId"].as_str().or_else(|| a["project"].as_str()).filter(|x| !x.is_empty());
    // The deny list is Claude Code's own rule; it is held here too, so a session that doesn't honour it (or a
    // different agent) reaches none of those tools (R29).
    if DENY.iter().filter_map(|d| d.strip_prefix("mcp__forge__")).any(|t| t == tool) {
        return Err(format!("{tool} isn't available in a setup run: leave it to the person."));
    }
    if READ_TOOLS.contains(&tool) || profile_read(tool, a) {
        return Ok(());
    }
    match tool {
        "stop_all" | "stop_group" | "start_group" => return Err("In a setup run, start and stop projects one at a time (make_it_work, stop).".into()),
        "add_project" if !r.machine() => return Err("This setup run is about the projects in its request only: don't add folders.".into()),
        _ => {}
    }
    // Every project the call names, by whichever argument names it: a deploy or a group stands for
    // its project(s), so the scope check can't be walked around with another key.
    let mut named: Vec<String> = vec![];
    for k in ["projectId", "project", "fromProjectId", "toProjectId"] {
        if let Some(x) = a[k].as_str().filter(|x| !x.is_empty()) {
            named.push(e.project(x).map(|p| p.id).unwrap_or_else(|_| x.to_string()));
        }
    }
    if let Some(sid) = a["shareId"].as_str().filter(|x| !x.is_empty()) {
        named.push(e.store.with(|c| c.query_row("SELECT s.project_id FROM shares h JOIN services s ON s.id = h.service_id WHERE h.id = ?1", [sid], |r| r.get::<_, String>(0))).ok().ok_or_else(|| format!("no share {sid} in this setup run's projects"))?);
    }
    if let Some(d) = a["deployId"].as_str().filter(|x| !x.is_empty()) {
        named.push(crate::ext::deploys::db::get(e, d).map(|d| d.project_id).ok_or_else(|| format!("no deploy {d} in this setup run's projects"))?);
    }
    if let Some(g) = a["groupId"].as_str().filter(|x| !x.is_empty()) {
        let ps = e.group_projects(g);
        if ps.is_empty() {
            return Err(format!("no group {g} in this setup run's projects"));
        }
        named.extend(ps.into_iter().map(|p| p.id));
    }
    if pid.is_none() && named.is_empty() {
        return Ok(());
    }
    for id in &named {
        if !covers(e, &r, id) {
            return Err(format!("{id} isn't part of this setup run: leave it as it is."));
        }
    }
    if let Some(p) = pid {
        let id = e.project(p).map(|x| x.id).unwrap_or_else(|_| p.to_string());
        if RUN_CHANGES.contains(&tool) && (tool != "propose_manifest" || a["apply"].as_bool() == Some(true)) {
            record_before(e, &id);
        }
    }
    Ok(())
}

// the agent's side ---------------------------------------------------------------------------------------------------------

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>()) }
}

/// Agent text shown to the person: no control characters, no vault values, clipped.
fn clean(e: &Engine, s: &str, max: usize, lines: bool) -> String {
    let s: String = s.chars().map(|c| if c == '\n' && lines { c } else if c.is_control() { ' ' } else { c }).collect();
    let s = crate::redact::redact(&s, &crate::redact::known_secrets(e));
    let s = if lines { s.lines().map(str::trim_end).filter(|l| !l.is_empty()).take(6).collect::<Vec<_>>().join("\n") } else { s.split_whitespace().collect::<Vec<_>>().join(" ") };
    clip(s.trim(), max)
}

/// A file the agent says it changed, kept when it's inside one of the run's project folders.
fn inside(path: &str, base: Option<&str>, folders: &[String]) -> Option<String> {
    let norm = |p: &str| p.replace('\\', "/").trim_end_matches('/').to_string();
    let p = norm(path);
    if p.split('/').any(|c| c == "..") || p.is_empty() {
        return None;
    }
    let abs = if p.starts_with('/') || p.get(1..2) == Some(":") { p } else { format!("{}/{p}", norm(base?)) };
    folders.iter().map(|f| norm(f)).any(|f| abs.starts_with(&format!("{f}/"))).then_some(abs)
}

/// MCP setup_progress.
pub fn progress(e: &Engine, a: &Value) -> Result<Value, String> {
    let id = a["runId"].as_str().unwrap_or("").trim();
    let over = || json!({"stop": true, "runId": id, "next": "This setup run is over (stopped in Forge, or a newer one started). Stop and tell the person."});
    let Some(cur) = load(e) else { return Ok(over()) };
    if cur.id != id || !cur.active() {
        return Ok(over());
    }
    let phase = a["phase"].as_str().unwrap_or("").trim().to_lowercase();
    if !phase.is_empty() && !PHASES.contains(&phase.as_str()) {
        return Err(format!("phase must be one of {}", PHASES.join(", ")));
    }
    let pid = a["projectId"].as_str().and_then(|p| e.project(p).ok()).map(|p| p.id);
    let note = a["note"].as_str().map(|n| clean(e, n, 200, false)).filter(|n| !n.is_empty());
    let summary = a["summary"].as_str().map(|n| clean(e, n, 600, true)).filter(|n| !n.is_empty());
    let views = e.views();
    let scope = scope_of(&cur, &views);
    let folders: Vec<String> = scope.iter().filter_map(|id| views.iter().find(|v| &v.project.id == id)).map(|v| v.project.path.clone()).collect();
    let base = pid.as_ref().and_then(|p| views.iter().find(|v| &v.project.id == p)).map(|v| v.project.path.clone());
    let changed: Vec<String> = a["changed"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).filter_map(|p| inside(p, base.as_deref(), &folders)).map(|p| clean(e, &p, 300, false)).collect();
    let t = now();
    let (run, items) = update(e, |r| {
        r.last_call = Some(t);
        if r.hello_at.is_none() && !phase.is_empty() {
            r.hello_at = Some(t);
        }
        if matches!(r.state.as_str(), "waiting" | "copied") {
            r.state = "working".into();
            r.message = None;
        }
        if !phase.is_empty() {
            r.phase = phase.clone();
        }
        if pid.is_some() {
            r.working_on = pid.clone();
        }
        if let Some(n) = &note {
            r.notes.push(Note { at: t, phase: phase.clone(), project: pid.clone(), text: n.clone() });
            let over = r.notes.len().saturating_sub(50);
            r.notes.drain(..over);
        }
        for c in &changed {
            if !r.changed.contains(c) && r.changed.len() < 100 {
                r.changed.push(c.clone());
            }
        }
        let f = gather(e, r);
        if phase == "start" && r.daily.is_empty() {
            r.daily = f.daily.iter().map(|p| p.id.clone()).collect();
        }
        if phase == "done" {
            r.summary = summary.clone().or(r.summary.take());
            r.state = "done".into();
            r.ended = Some(t);
            r.final_ = Some(final_counts(e, r, &f));
        }
        let items = checklist(&f);
        r.counts = counts(&items, f.secrets.len());
        (items, f)
    })
    .ok_or("no setup run")?;
    let (items, f) = items;
    if phase == "done" {
        e.store.add_event("setup.agent", None, Some(&run.id), &format!("Setup run finished: {}", run.summary.clone().unwrap_or_else(|| "Claude reported done".into()).lines().next().unwrap_or("")));
    }
    e.bump();
    let todo = todo(e, &run, &f);
    let next = next_step(&run, &f, &todo);
    Ok(json!({
        "stop": false,
        "runId": run.id,
        "checklist": items.iter().map(|i| json!({"id": i.id, "state": i.state, "title": i.title})).collect::<Vec<_>>(),
        "todo": todo,
        "next": next,
    }))
}

/// What is left, names only.
fn todo(e: &Engine, run: &Run, f: &Facts) -> Value {
    let views = e.views();
    let scope = scope_of(run, &views);
    let name_of = |id: &str| views.iter().find(|v| v.project.id == id).map(|v| v.project.name.clone()).unwrap_or_else(|| id.to_string());
    let mut tools: Vec<Value> = vec![];
    let mut secrets: Vec<Value> = vec![];
    let mut later: Vec<Value> = vec![];
    let asked = e.pending_secrets();
    for pid in &scope {
        let Some((reqs, _)) = preflight::cached(e, pid) else { continue };
        for r in &reqs {
            if is_tool(r) {
                match tools.iter_mut().find(|t| t["id"] == r.id.as_str()) {
                    Some(t) => {
                        if let Some(a) = t["projects"].as_array_mut() {
                            a.push(json!(pid));
                        }
                    }
                    None => {
                        let suggestions: Vec<String> = r.install.iter().filter_map(|p| p["line"].as_str().map(String::from).or_else(|| p["argv"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")))).filter(|x| !x.is_empty()).take(3).collect();
                        tools.push(json!({"id": r.id, "name": nice_need(&r.id), "projects": [pid], "suggestions": suggestions}));
                    }
                }
            } else if preflight::blocking(r) && r.kind == "secret" && run.skipped(pid, &r.name) {
                later.push(json!({"projectId": pid, "name": name_of(pid), "why": format!("the person left {} for later", r.name)}));
            } else if preflight::blocking(r) && r.kind == "secret" {
                let queued = asked.iter().any(|x| x["projectId"] == pid.as_str() && x["name"] == r.name.as_str());
                secrets.push(json!({"projectId": pid, "name": r.name, "why": "the project reads it and it has no value yet", "asked": queued}));
            } else if preflight::blocking(r) && r.kind == "hardware" {
                later.push(json!({"projectId": pid, "name": name_of(pid), "why": format!("needs {}", r.name)}));
            }
        }
    }
    let max_fix = if run.machine() { MAX_FIX } else { run.projects.len().max(1) };
    let open: Vec<&Proj> = f.fixes.iter().filter(|p| !p.ok).collect();
    let unknown: Vec<Value> = open
        .iter()
        .take(max_fix)
        .map(|p| {
            let path = views.iter().find(|v| v.project.id == p.id).map(|v| v.project.path.clone()).unwrap_or_default();
            json!({"projectId": p.id, "name": p.name, "path": path, "why": if p.failed { "it stops with an error" } else { "Forge couldn't tell how to run it" }})
        })
        .collect();
    for p in open.iter().skip(max_fix) {
        later.push(json!({"projectId": p.id, "name": p.name, "why": "over this run's limit of projects to fix"}));
    }
    let daily: Vec<Value> = f.daily.iter().map(|p| json!({"projectId": p.id, "name": p.name, "running": p.ok})).collect();
    json!({"tools": tools, "unknown": unknown, "secrets": secrets, "daily": daily, "later": later})
}

fn next_step(run: &Run, f: &Facts, todo: &Value) -> String {
    let first = |k: &str| todo[k].as_array().and_then(|a| a.first()).cloned();
    if run.machine() && f.scan.is_none() {
        return "Call find_projects.".into();
    }
    if run.machine() && f.brought == 0 && !f.bringing && !matches!(f.scan, Some((_, 0, _))) && rank(&run.phase) < rank("tools") {
        return "Call bring_projects with paths \"preselected\".".into();
    }
    if let Some(t) = first("tools") {
        return format!("Install {} (phase tools), then check_install with tool \"{}\".", t["name"].as_str().unwrap_or(""), t["id"].as_str().unwrap_or(""));
    }
    if let Some(u) = first("unknown") {
        return format!("Fix {}: setup_progress phase \"fix\" with projectId \"{}\".", u["name"].as_str().unwrap_or(""), u["projectId"].as_str().unwrap_or(""));
    }
    if let Some(s) = todo["secrets"].as_array().and_then(|a| a.iter().find(|x| x["asked"] != true)) {
        return format!("Ask for {} with set_env_from_user (projectId \"{}\").", s["name"].as_str().unwrap_or(""), s["projectId"].as_str().unwrap_or(""));
    }
    if let Some(d) = todo["daily"].as_array().and_then(|a| a.iter().find(|x| x["running"] != true)) {
        return format!("Start {} with make_it_work (phase start).", d["name"].as_str().unwrap_or(""));
    }
    "Everything is in place: call setup_progress with phase \"done\", your summary and the files you changed.".into()
}

// the poller -----------------------------------------------------------------------------------------------------------

/// One look (`now` in ms): hello timeouts, the terminal closing, T3's state, quiet agents, expiry, fresh checks of the
/// run's projects. Bumps only when something visible changed.
pub fn poll(e: &Engine, now: u64) {
    let Some(cur) = load(e).filter(|r| r.active()) else { return };
    let slow = now.saturating_sub(cur.last_slow) >= 15_000;
    // What the run's projects still need: a fresh check every 15 s for the ones missing something (installs land).
    if slow && cur.hello_at.is_some() {
        let views = e.views();
        for pid in scope_of(&cur, &views).iter().take(12) {
            if preflight::cached(e, pid).is_some_and(|(r, _)| r.iter().any(is_tool)) {
                let _ = preflight::for_project(e, pid, true);
            }
        }
    }
    let changed = update(e, |r| {
        let before = (r.state.clone(), r.message.clone(), r.counts.clone());
        if slow {
            r.last_slow = now;
        }
        let marker = r.marker.as_ref().map(PathBuf::from);
        let who = r.who();
        if now.saturating_sub(r.started) > EXPIRE_MS {
            r.state = "expired".into();
            r.ended = Some(now);
            r.message = Some(format!("This setup ran for 3 hours, so Forge stopped tracking it. If {} is still working, ask it to continue.", mid(who)));
        } else if marker.as_ref().is_some_and(|m| Path::new(&format!("{}.failed", m.to_string_lossy())).exists()) {
            r.state = "failed".into();
            r.ended = Some(now);
            r.message = Some("The Claude Code install didn't work: the terminal shows why".into());
        } else if marker.as_ref().is_some_and(|m| m.exists()) {
            r.state = "closed".into();
            r.ended = Some(now);
            r.message = Some("Claude stopped before finishing".into());
        } else if r.hello_at.is_none() {
            let waited = now.saturating_sub(r.started);
            r.message = if r.state == "copied" {
                Some("Paste the request into your agent".into())
            } else if waited > FALLBACK_MS {
                Some(format!("{who} hasn't connected yet. If the terminal asks you to log in or to trust a folder, answer it there. Don't see a terminal window? Check your taskbar or Dock. Or copy the request, or set up yourself."))
            } else if waited > HELLO_WAIT_MS {
                Some("If the terminal asks you to log in or to trust a folder, answer it there. Don't see a terminal window? Check your taskbar or Dock.".into())
            } else {
                None
            };
        } else if r.last_call.is_some_and(|c| now.saturating_sub(c) > QUIET_MS) {
            r.message = Some(quiet_message(who, true));
        } else if r.agent == "claude" && r.last_call.is_some_and(|c| now.saturating_sub(c) > HUSH_MS) {
            r.message = Some(quiet_message(who, false));
        } else if r.message.as_deref().is_some_and(|m| m == quiet_message(who, true) || m == quiet_message(who, false)) {
            r.message = None;
        }
        let f = gather(e, r);
        let items = checklist(&f);
        r.counts = counts(&items, f.secrets.len());
        if !r.active() && r.final_.is_none() {
            r.final_ = Some(final_counts(e, r, &f));
        }
        before != (r.state.clone(), r.message.clone(), r.counts.clone())
    });
    if let Some((r, true)) = changed {
        if !r.active() {
            e.store.add_event("setup.agent", None, Some(&r.id), r.message.as_deref().unwrap_or("Setup run ended"));
        }
        e.bump();
    }
}

/// What Forge says when the agent hasn't called for a while (`long`: 20 minutes, else 3).
pub fn quiet_message(who: &str, long: bool) -> String {
    match (who, long) {
        ("Claude", false) => "Claude may be waiting for your OK in its terminal window.".into(),
        ("Claude", true) => "Claude has been quiet for 20 minutes. It may be waiting for your OK in its terminal window.".into(),
        (w, _) => format!("{w} has been quiet for 20 minutes."),
    }
}

/// The poller: every 4 s while a run is going (one settings read otherwise).
pub fn background(e: &Engine) {
    let e = e.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_secs(4));
            if is_active(&e) {
                poll(&e, now());
            }
        }
    });
}

/// `forge setup --agent claude|copy [--print] [--connect] [--install] [--project <id>...]`.
pub fn cli(rest: &[&str]) -> i32 {
    let mut agent: Option<&str> = None;
    let mut projects: Vec<&str> = vec![];
    let (mut print, mut connect, mut install) = (false, false, false);
    let mut it = rest.iter();
    while let Some(x) = it.next() {
        match *x {
            "--agent" => agent = it.next().copied(),
            "--project" => projects.extend(it.next().copied()),
            "--print" => print = true,
            "--connect" => connect = true,
            "--install" => install = true,
            "--stop" => {
                let port = crate::port();
                let c = crate::client::Client::new(port);
                return match c.send("POST", "/api/setup/agent-setup/stop", &json!({})) {
                    Ok(_) => {
                        println!("stopped");
                        0
                    }
                    Err(e) => {
                        eprintln!("forge: {e}");
                        1
                    }
                };
            }
            _ => {
                eprintln!("usage: forge setup --agent claude|copy [--print] [--connect] [--install] [--project <id>...] | --stop");
                return 2;
            }
        }
    }
    let port = crate::port();
    let c = crate::client::Client::new(port);
    if let Err(e) = c.ensure(port) {
        eprintln!("forge: {e}");
        return 1;
    }
    let body = json!({"agent": agent, "projects": projects, "print": print, "connect": connect, "installClaude": install});
    match c.send("POST", "/api/setup/agent-setup", &body) {
        Ok(v) if print => {
            println!("{}\n--- session settings (--settings) ---\n{}", v["prompt"].as_str().unwrap_or(""), serde_json::to_string_pretty(&v["settings"]).unwrap_or_default());
            0
        }
        Ok(v) => {
            println!("{} (run {}). Forge's window shows the progress.", v["how"].as_str().unwrap_or("Handed over"), v["run"]["id"].as_str().unwrap_or(""));
            if v["agent"] == "copy" {
                println!("\n{}", v["prompt"].as_str().unwrap_or(""));
            }
            0
        }
        Err(e) => {
            eprintln!("forge: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here() -> agent::Here {
        agent::Here { os: super::super::tools::Os::Linux, distro: "Ubuntu 24.04".into(), arch: "x86_64", wsl: Some("Ubuntu".into()), managers: vec!["apt-get", "mise"] }
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-as-{tag}-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// An engine with two projects: `shop` (runs with node, reads STRIPE_KEY) and `tools` (nothing Forge can run).
    fn engine(tag: &str) -> (PathBuf, Engine) {
        let t = tmp(tag);
        let shop = t.join("projects").join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        std::fs::write(shop.join("package.json"), r#"{"scripts":{"dev":"vite"},"devDependencies":{"vite":"^5"}}"#).unwrap();
        std::fs::write(shop.join(".env.example"), "STRIPE_KEY=\n").unwrap();
        std::fs::write(shop.join(".env"), concat!("STRIPE_KEY=sk_", "live_PLANTED0123456789\n")).unwrap();
        let tools = t.join("projects").join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        std::fs::write(tools.join("notes.txt"), "hello").unwrap();
        let e = Engine::open(t.join("d")).unwrap();
        crate::api::as_window(|| e.patch_settings(&json!({"projectFolders": {"personal": t.join("projects").to_string_lossy()}}))).unwrap();
        (t, e)
    }

    #[test]
    fn prompt_machine_has_steps_and_rules() {
        // SAFETY: tests only read this variable back to prove it's absent.
        unsafe { std::env::set_var("FORGE_TEST_SECRET", "hunter2") };
        let (t, e) = engine("pm");
        e.add_project(&t.join("projects").join("shop").to_string_lossy()).unwrap();
        let _ = e.vault.set("project:shop", "dev", "STRIPE_KEY", concat!("sk_", "live_PLANTED0123456789"));
        let v = start(&e, &json!({"print": true})).unwrap();
        let p = v["prompt"].as_str().unwrap();
        let run = Run { id: "run-abc123".into(), ..Default::default() };
        let p2 = prompt(&here(), &run, &PromptCtx { places: vec!["~/code".into()], projects: vec![], max_fix: 5 });
        for s in [p, p2.as_str()] {
            for want in ["find_projects", "bring_projects", "set_env_from_user", "check_install", "make_it_work", "Tailscale", "sudo", "never commit", "setup_progress"] {
                assert!(s.contains(want), "{want} in {s}");
            }
            assert!(!s.contains("hunter2") && !s.contains("sk_live_PLANTED"), "{s}");
        }
        assert!(p2.matches("run-abc123").count() >= 2);
        assert!(p2.contains("inside WSL") && p2.contains("~/code"));
        assert!(rules_md().contains("Never touch Tailscale") && rules_md().contains("setup_progress says stop"));
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn prompt_projects_kind_and_size() {
        let run = Run { id: "run-000001".into(), projects: vec!["a".into(), "b".into()], ..Default::default() };
        let ctx = PromptCtx { places: vec![], projects: vec![("a".into(), "/home/me/code/a".into()), ("b".into(), "/home/me/code/b".into())], max_fix: 2 };
        let p = prompt(&here(), &run, &ctx);
        assert!(p.contains("a (/home/me/code/a)") && p.contains("b (/home/me/code/b)"), "{p}");
        assert!(!p.contains("find_projects") && !p.contains("bring_projects"));
        assert!(p.contains("at most 2"));
        // 20 projects of a Projects run, and a Machine run with 70 places: both stay under 4 KB.
        let many: Vec<(String, String)> = (0..20).map(|i| (format!("project-{i:02}"), format!("/home/someone/projects/work/project-{i:02}"))).collect();
        let run = Run { id: "run-000001".into(), projects: many.iter().map(|x| x.0.clone()).collect(), ..Default::default() };
        let p = prompt(&here(), &run, &PromptCtx { places: vec![], projects: many, max_fix: 20 });
        assert!(p.len() < 4096, "{} bytes", p.len());
        let run = Run { id: "run-000001".into(), ..Default::default() };
        let p = prompt(&here(), &run, &PromptCtx { places: vec!["~/projects".into(), "~/code".into(), "~/src".into()], projects: vec![], max_fix: 5 });
        assert!(p.len() < 4096, "{} bytes", p.len());
    }

    #[test]
    fn claude_settings_shape() {
        let v = claude_settings(Path::new("/opt/My Apps/forge"), 7487, &["/home/me/code/a&calc".to_string()]);
        let allow: Vec<&str> = v["permissions"]["allow"].as_array().unwrap().iter().filter_map(|x| x.as_str()).collect();
        // Never the whole server: anything that sets or runs a command asks.
        assert!(!allow.contains(&"mcp__forge") && allow.contains(&"mcp__forge__setup_progress"));
        for never in ["add_service", "update_service", "propose_manifest", "start", "make_it_work", "restart", "add_project", "stop", "stop_group"] {
            assert!(!allow.contains(&format!("mcp__forge__{never}").as_str()), "{never}");
        }
        let deny: Vec<&str> = v["permissions"]["deny"].as_array().unwrap().iter().filter_map(|x| x.as_str()).collect();
        for want in ["mcp__forge__deploy", "mcp__forge__share", "mcp__plugin_forge_forge", "Bash(*tailscale*)", "Bash(wsl*--shutdown*)", "Bash(*git* push*)", "PowerShell(*Restart-Computer*)", "PowerShell(*wsl*--shutdown*)", "Read(//**/.env)", "Read(//**/.envrc)"] {
            assert!(deny.contains(&want), "{want}");
        }
        // Folders as settings, never on a command line.
        assert_eq!(v["permissions"]["additionalDirectories"][0], "/home/me/code/a&calc");
        // The hook: exec form (no shell on any OS), fails closed, sees PowerShell, knows the port.
        let h = &v["hooks"]["PreToolUse"][0]["hooks"][0];
        assert_eq!(h["command"], "/opt/My Apps/forge");
        assert_eq!(h["args"], json!(["hook", "guard-env", "--setup", "--port", "7487"]));
        assert_eq!(h["onFailure"], "block");
        let m = v["hooks"]["PreToolUse"][0]["matcher"].as_str().unwrap();
        assert!(m.contains("Bash") && m.contains("PowerShell"));
    }

    #[test]
    fn script_install_chain() {
        let d = tmp("sc");
        let marker = d.join("setup-1.exited");
        let req = d.join("setup-1.md");
        let extra: Vec<String> = ["--settings", "/x/s.json", "-n", "Forge setup", "--strict-mcp-config", "--add-dir", "/home/me/code", "--add-dir", "/home/me/pro jects"].iter().map(|s| s.to_string()).collect();
        let mcp = d.join("forge-mcp.json");
        let l = agent::Launch { cwd: &d, claude: None, mcp: Some(&mcp), extra: &extra, marker: &marker, install: true, connect: Some("/opt/forge") };
        let sh = agent::sh_launch(&l, &req);
        for want in [agent::INSTALL_SH, "command -v claude", "$HOME/.local/bin/claude", ".exited.failed", "--strict-mcp-config", "--mcp-config", "--settings", "\"$(cat '", "mcp add --scope user forge -- '/opt/forge' mcp"] {
            assert!(sh.contains(want), "{want} in {sh}");
        }
        assert_eq!(sh.matches("'--add-dir'").count(), 2);
        let run = sh.lines().find(|l| l.contains("--mcp-config")).unwrap();
        assert!(run.find("$(cat").unwrap() < run.find("--mcp-config").unwrap(), "the request goes first: {run}");
        #[cfg(unix)]
        {
            let f = d.join("t.sh");
            std::fs::write(&f, &sh).unwrap();
            assert!(std::process::Command::new("sh").arg("-n").arg(&f).status().unwrap().success(), "sh -n: {sh}");
        }
        let plain = agent::sh_launch(&agent::Launch { install: false, claude: Some(Path::new("/c/claude")), connect: None, ..l }, &req);
        assert!(!plain.contains(agent::INSTALL_SH) && plain.contains("'--strict-mcp-config'"));
        let ps = agent::ps1_launch(&agent::Launch { cwd: Path::new("C:\\Users\\me\\setup"), claude: None, mcp: Some(Path::new("C:\\m.json")), extra: &extra, marker: Path::new("C:\\x.exited"), install: true, connect: None }, "Read REQUEST-1.md in this folder and do what it asks.");
        for want in [agent::INSTALL_PS1, "-LiteralPath", "Read REQUEST-1.md", "Get-Command claude", ".exited.failed", "'--strict-mcp-config'"] {
            assert!(ps.contains(want), "{want} in {ps}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    fn facts() -> Facts {
        Facts { machine: true, hello: true, phase: "tools".into(), ..Default::default() }
    }

    #[test]
    fn checklist_from_facts() {
        // nothing yet
        let f = Facts { machine: true, ..Default::default() };
        let c = checklist(&f);
        assert_eq!(c.iter().map(|i| i.id).collect::<Vec<_>>(), ["connected", "found", "brought", "tools", "fixed", "secrets", "started"]);
        assert_eq!(c[0].state, "working");
        assert!(c[1..].iter().all(|i| i.state == "todo"), "{c:?}");
        // tools half
        let f = Facts { scan: Some((false, 43, vec!["~/code".into(), "~/projects/work".into()])), brought: 12, waiting: 31, tools: vec![("Docker".into(), true), ("Node.js 20".into(), false)], ..facts() };
        let c = checklist(&f);
        assert_eq!(c[1].title, "Found 43 projects in ~/code and ~/projects/work");
        assert_eq!((c[2].state, c[2].title.as_str(), c[2].detail.as_deref()), ("done", "Added 12 projects to Forge", Some("31 more you can add later")));
        assert_eq!(c[3].state, "working");
        assert_eq!(c[3].rows.iter().map(|r| r.state).collect::<Vec<_>>(), ["done", "working"]);
        // values pending: needs you
        let f = Facts { phase: "secrets".into(), tools: vec![("Docker".into(), true)], secrets: vec![Secret { project_id: "pay".into(), project: "payments".into(), name: "STRIPE_KEY".into(), why: None }], ..facts() };
        let c = checklist(&f);
        let s = c.iter().find(|i| i.id == "secrets").unwrap();
        assert_eq!((s.state, s.title.as_str()), ("needs-you", "1 value needs you"));
        assert_eq!(s.rows[0].label, "payments · STRIPE_KEY");
        assert_eq!(c.iter().find(|i| i.id == "tools").unwrap().state, "done");
        // the value saved while the agent is still on that step: ticked at once, never back to an empty circle
        let f = Facts { phase: "secrets".into(), given: 1, ..facts() };
        let s = checklist(&f).into_iter().find(|i| i.id == "secrets").unwrap();
        assert_eq!((s.state, s.title.as_str(), s.detail.as_deref()), ("done", "Saved 1 value", Some("Claude never saw it.")));
        let f = Facts { phase: "done".into(), given: 2, ..facts() };
        let s = checklist(&f).into_iter().find(|i| i.id == "secrets").unwrap();
        assert_eq!((s.state, s.title.as_str()), ("done", "Saved 2 values"));
        let f = Facts { phase: "start".into(), given: 2, skipped: 1, ..facts() };
        let s = checklist(&f).into_iter().find(|i| i.id == "secrets").unwrap();
        assert_eq!((s.state, s.title.as_str()), ("skipped", "Saved 2 values, 1 left for later"));
        // a generic agent reads lower case inside a sentence
        let f = Facts { who: "Your agent".into(), hello: false, ..facts() };
        let c = checklist(&f);
        assert_eq!(c[0].title, "Waiting for your agent to connect");
        assert_eq!(c.iter().find(|i| i.id == "secrets").unwrap().detail.as_deref(), Some("Forge asks you here; your agent never sees them"));
        assert_eq!(mid("Claude"), "Claude");
        // all done
        let ok = |id: &str| Proj { id: id.into(), name: id.into(), ok: true, failed: false, url: Some("http://localhost:3000".into()) };
        let f = Facts { phase: "done".into(), scan: Some((false, 3, vec![])), brought: 3, fixes: vec![ok("infra")], daily: vec![ok("shop"), ok("api")], ..facts() };
        let c = checklist(&f);
        assert!(c.iter().all(|i| matches!(i.state, "done" | "skipped")), "{c:?}");
        assert_eq!(c.iter().find(|i| i.id == "started").unwrap().title, "2 projects running");
        // done with things left: nothing reads as still to do
        let f = Facts { phase: "done".into(), tools: vec![("Python 3.11".into(), false)], daily: vec![Proj { ok: false, ..ok("shop") }], ..facts() };
        let c = checklist(&f);
        assert!(c.iter().all(|i| i.state != "todo" && i.state != "working"), "{c:?}");
        assert_eq!(c.iter().find(|i| i.id == "tools").unwrap().title, "1 tool not installed");
        // projects kind: no finding or bringing in
        let f = Facts { machine: false, ..facts() };
        assert!(checklist(&f).iter().all(|i| i.id != "found" && i.id != "brought"));
        assert_eq!(counts(&checklist(&f), 0).total, 5);
    }

    #[test]
    fn one_run_at_a_time_and_progress_flow() {
        let (t, e) = engine("flow");
        let shop = e.add_project(&t.join("projects").join("shop").to_string_lossy()).unwrap();
        let _ = e.vault.set(&format!("project:{}", shop.id), "dev", "STRIPE_KEY", concat!("sk_", "live_PLANTED0123456789"));
        // T3 needs Forge connected; Claude missing needs the installer flag (both checked before anything opens).
        let v = start(&e, &json!({"agent": "copy"})).unwrap();
        let id = v["run"]["id"].as_str().unwrap().to_string();
        assert_eq!(v["run"]["state"], "copied");
        assert!(v["prompt"].as_str().unwrap().contains(&id));
        let again = start(&e, &json!({"agent": "copy"})).unwrap_err();
        assert_eq!(again.0, 409);
        assert!(again.1.contains("already setting things up") && !again.1.contains(&id), "{}", again.1);
        assert!(is_active(&e));
        // a new project arrives during the run: it is the run's
        let tools = e.add_project(&t.join("projects").join("tools").to_string_lossy()).unwrap();
        assert!(in_scope(&e, &tools.id) && !in_scope(&e, &shop.id));
        // wrong run id: stop
        let r = progress(&e, &json!({"runId": "run-nope", "phase": "hello"})).unwrap();
        assert_eq!(r["stop"], true);
        // hello
        let r = progress(&e, &json!({"runId": id, "phase": "hello", "note": format!("Starting {}", "x".repeat(300))})).unwrap();
        assert_eq!(r["stop"], false);
        let run = load(&e).unwrap();
        assert!(run.hello_at.is_some() && run.state == "working");
        assert!(run.notes[0].text.chars().count() <= 200);
        assert!(r["next"].as_str().unwrap().contains("find_projects"), "{r}");
        // a vault value in a note comes back redacted; files outside the run's folders are dropped
        progress(&e, &json!({"runId": id, "phase": "fix", "projectId": tools.id, "note": concat!("key is sk_", "live_PLANTED0123456789 ok"), "changed": [format!("{}/Makefile", tools.path), "/etc/hosts", "../escape", "README.md", format!("{}/x", shop.path)]})).unwrap();
        let v = view(&e);
        let all = v.to_string();
        assert!(!all.contains("sk_live_PLANTED"), "{all}");
        let run = load(&e).unwrap();
        assert_eq!(run.changed, vec![format!("{}/Makefile", tools.path.replace('\\', "/")), format!("{}/README.md", tools.path.replace('\\', "/"))]);
        assert_eq!(run.working_on.as_deref(), Some(tools.id.as_str()));
        assert!(v["checklist"].as_array().unwrap().iter().any(|i| i["id"] == "fixed" && i["rows"].as_array().is_some_and(|r| r.iter().any(|x| x["projectId"] == tools.id.as_str()))), "{v}");
        // a value asked for: names only, in the view and in the answer
        crate::mcp::handle(&e, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "set_env_from_user", "arguments": {"projectId": tools.id, "name": "API_TOKEN", "why": "for the deploy script"}}}));
        let r = progress(&e, &json!({"runId": id, "phase": "secrets"})).unwrap();
        assert!(r.to_string().contains("\"secrets\""));
        let v = view(&e);
        assert_eq!(v["secrets"][0]["name"], "API_TOKEN");
        assert_eq!(v["counts"]["needsYou"], 1);
        assert!(!v.to_string().contains("sk_live_PLANTED") && !r.to_string().contains("sk_live_PLANTED"));
        // the person saves it while the agent is still on that step: ticked straight away
        e.secret_given(&tools.id, "API_TOKEN");
        let v = view(&e);
        let s = v["checklist"].as_array().unwrap().iter().find(|i| i["id"] == "secrets").unwrap().clone();
        assert_eq!((s["state"].as_str(), s["title"].as_str()), (Some("done"), Some("Saved 1 value")), "{s}");
        assert_eq!(v["counts"]["needsYou"], 0);
        // done
        let r = progress(&e, &json!({"runId": id, "phase": "done", "summary": "shop runs\ntools needs API_TOKEN"})).unwrap();
        assert_eq!(r["stop"], false);
        let v = view(&e);
        assert_eq!(v["celebrate"], true);
        assert_eq!(v["run"]["state"], "done");
        assert!(v["run"].get("baseline").is_none());
        assert!(!is_active(&e));
        // after the end: stop
        assert_eq!(progress(&e, &json!({"runId": id, "phase": "tools"})).unwrap()["stop"], true);
        // a new run, stopped from Forge
        let v = start(&e, &json!({"agent": "copy", "projects": [shop.id]})).unwrap();
        let id2 = v["run"]["id"].as_str().unwrap().to_string();
        assert!(!v["prompt"].as_str().unwrap().contains("find_projects"));
        assert_eq!(stop(&e)["run"]["state"], "stopped");
        assert_eq!(progress(&e, &json!({"runId": id2, "phase": "hello"})).unwrap()["stop"], true);
        assert_eq!(start(&e, &json!({"agent": "copy", "projects": ["nope"]})).unwrap_err().0, 404);
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn poll_timeouts() {
        let (t, e) = engine("poll");
        let v = start(&e, &json!({"agent": "copy"})).unwrap();
        let started = v["run"]["started"].as_u64().unwrap();
        // pretend it's a terminal run
        let marker = t.join("m.exited");
        update(&e, |r| {
            r.state = "waiting".into();
            r.marker = Some(marker.to_string_lossy().into_owned());
        });
        update(&e, |r| r.agent = "claude".into());
        poll(&e, started + 61_000);
        assert!(load(&e).unwrap().message.unwrap().contains("log in"));
        poll(&e, started + 181_000);
        assert!(load(&e).unwrap().message.unwrap().contains("set up yourself"));
        std::fs::write(&marker, "").unwrap();
        poll(&e, started + 200_000);
        assert_eq!(load(&e).unwrap().state, "closed");
        // the install failed
        update(&e, |r| r.state = "waiting".into());
        std::fs::write(format!("{}.failed", marker.to_string_lossy()), "").unwrap();
        poll(&e, started + 210_000);
        assert_eq!(load(&e).unwrap().state, "failed");
        // quiet: a hint after 3 minutes, gone when Claude calls again
        let _ = std::fs::remove_file(format!("{}.failed", marker.to_string_lossy()));
        let _ = std::fs::remove_file(&marker);
        update(&e, |r| {
            r.state = "working".into();
            r.hello_at = Some(started + 5_000);
            r.last_call = Some(started + 220_000);
            r.marker = None;
        });
        poll(&e, started + 220_000 + HUSH_MS + 1);
        assert!(load(&e).unwrap().message.unwrap().contains("waiting for your OK"));
        update(&e, |r| r.last_call = Some(started + 600_000));
        poll(&e, started + 600_001);
        assert_eq!(load(&e).unwrap().message, None);
        // three hours
        poll(&e, started + EXPIRE_MS + 1);
        let run = load(&e).unwrap();
        assert_eq!(run.state, "expired");
        assert!(run.message.unwrap().contains("stopped tracking"));
        assert!(run.final_.is_some());
        // continue the same run: a fresh session clock, greeting and ending
        let v = start(&e, &json!({"agent": "copy", "continue": true})).unwrap();
        assert_eq!(v["run"]["state"], "copied");
        assert!(v["prompt"].as_str().unwrap().starts_with("Continue an earlier Forge setup run"));
        let run = load(&e).unwrap();
        assert!(run.started > started && run.first_started == started && run.hello_at.is_none() && run.final_.is_none() && run.summary.is_none());
        poll(&e, run.started + 4_000);
        assert_eq!(load(&e).unwrap().state, "copied", "not expired at once");
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn pending_secrets_queue() {
        let (t, e) = engine("sec");
        let shop = e.add_project(&t.join("projects").join("shop").to_string_lossy()).unwrap();
        let tools = e.add_project(&t.join("projects").join("tools").to_string_lossy()).unwrap();
        e.ask_secret(&shop.id, "STRIPE_KEY", Some("checkout"));
        e.ask_secret(&tools.id, "STRIPE_KEY", None);
        e.ask_secret(&shop.id, "STRIPE_KEY", Some("checkout again"));
        assert_eq!(e.pending_secrets().len(), 2);
        assert_eq!(e.store.setting("pendingSecret").unwrap()["projectId"], shop.id.as_str());
        // the shop's value is set: the other project's ask stays
        e.vault.set(&format!("project:{}", shop.id), "dev", "STRIPE_KEY", concat!("sk_", "live_PLANTED0123456789")).unwrap();
        e.secret_given(&shop.id, "STRIPE_KEY");
        let q = e.pending_secrets();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0]["projectId"], tools.id.as_str());
        assert_eq!(e.store.setting("pendingSecret").unwrap()["projectId"], tools.id.as_str());
        assert!(!json!(q).to_string().contains("sk_live_PLANTED"));
        let _ = std::fs::remove_dir_all(t);
    }

    /// "Not now" (`DELETE /api/projects/:id/asks`): every ask of that project goes, the other project's stay.
    #[test]
    fn not_now_clears_one_projects_asks() {
        let (t, e) = engine("notnow");
        let shop = e.add_project(&t.join("projects").join("shop").to_string_lossy()).unwrap();
        let tools = e.add_project(&t.join("projects").join("tools").to_string_lossy()).unwrap();
        for k in ["A", "B", "C"] {
            e.ask_secret(&shop.id, k, None);
        }
        e.ask_secret(&tools.id, "TOKEN", None);
        let before = e.store.setting("pendingSecrets");
        let v = crate::api::route(&e, &tiny_http::Method::Delete, &["api", "projects", &shop.id, "asks"], &Default::default(), &Value::Null).unwrap();
        assert_eq!(v["removed"], 3);
        let q = e.pending_secrets();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0]["projectId"], tools.id.as_str());
        assert_ne!(e.store.setting("pendingSecrets"), before);
        assert_eq!(e.dismiss_secret_asks(&shop.id), 0, "nothing left to clear");
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn apply_gate() {
        let (t, e) = engine("gate");
        let shop = e.add_project(&t.join("projects").join("shop").to_string_lossy()).unwrap();
        let m = json!({"version": 2, "summary": "One web app.", "services": [{"name": "web", "command": "npm run dev", "framework": "vite", "port": 5198, "scaling": {"horizontal": true, "reason": "static"}}]});
        // no run: proposed only
        let v = super::super::call(&e, "propose_manifest", &json!({"projectId": shop.id, "manifest": m, "apply": true})).unwrap().unwrap();
        assert_eq!(v["applied"], false, "{v}");
        // a run about another project: proposed only
        let tools = e.add_project(&t.join("projects").join("tools").to_string_lossy()).unwrap();
        start(&e, &json!({"agent": "copy", "projects": [tools.id]})).unwrap();
        let v = super::super::call(&e, "propose_manifest", &json!({"projectId": shop.id, "manifest": m, "apply": true})).unwrap().unwrap();
        assert_eq!(v["applied"], false);
        stop(&e);
        // the run's own project: how it ran is remembered, then applied
        let before = e.store.services(Some(&shop.id));
        start(&e, &json!({"agent": "copy", "projects": [shop.id]})).unwrap();
        let v = super::super::call(&e, "propose_manifest", &json!({"projectId": shop.id, "manifest": m, "apply": true})).unwrap().unwrap();
        assert_eq!(v["applied"], true, "{v}");
        assert_eq!(e.store.services(Some(&shop.id)).iter().find(|s| s.name == "web").unwrap().port, Some(5198));
        let run = load(&e).unwrap();
        assert_eq!(run.applied.len(), 1);
        assert_eq!(run.applied[0].services, before);
        assert_eq!(view(&e)["applied"][0]["project"], shop.id.as_str());
        // Undo: the services Claude's setup added go, the earlier ones come back (no git, no databases, no stash)
        assert_eq!(undo(&e, &json!({"project": shop.id})).unwrap()["undone"], true);
        assert_eq!(e.store.services(Some(&shop.id)), before);
        assert!(view(&e)["applied"].as_array().unwrap().is_empty());
        assert_eq!(undo(&e, &json!({"project": shop.id})).unwrap_err().0, 404);
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn undo_puts_environment_profiles_back() {
        let (t, e) = engine("undoprof");
        let shop = e.add_project(&t.join("projects").join("shop").to_string_lossy()).unwrap();
        e.add_service(&shop.id, "api", "sleep 30", ".", None).unwrap();
        let p = e.project(&shop.id).unwrap();
        crate::ext::envplus::profiles::set(&e, &p, "dev", &json!({"hooks": [{"name": "seed", "service": "api", "command": "y"}], "services": {"api": {"port": 4100}}}), true).unwrap();
        let before = crate::ext::envplus::profiles::snapshot(&e, &shop.id);
        start(&e, &json!({"agent": "copy", "projects": [shop.id]})).unwrap();
        let call = |a: Value| {
            gate(&e, &load(&e).unwrap().id, "environment_profile", &a).unwrap();
            crate::ext::envplus::call(&e, "environment_profile", &a).unwrap().unwrap()
        };
        // A read records nothing; a change records how it was first.
        call(json!({"projectId": shop.id, "environment": "dev"}));
        assert!(load(&e).unwrap().applied.is_empty());
        call(json!({"projectId": shop.id, "environment": "dev", "hooks": [{"name": "migrate", "service": "api", "command": "x"}], "services": {"api": {"enabled": false, "port": null}}}));
        assert_ne!(crate::ext::envplus::profiles::snapshot(&e, &shop.id), before);
        undo(&e, &json!({"project": shop.id})).unwrap();
        assert_eq!(crate::ext::envplus::profiles::snapshot(&e, &shop.id), before, "rows changed or made by the run are back as they were");
        // Undo never makes an environment less protected: staging raised by the run stays production.
        stop(&e);
        start(&e, &json!({"agent": "copy", "projects": [shop.id]})).unwrap();
        call(json!({"projectId": shop.id, "environment": "staging", "safety": "production"}));
        undo(&e, &json!({"project": shop.id})).unwrap();
        assert_eq!(crate::ext::envplus::profiles::safety(&e, &shop.id, "staging"), crate::ext::envplus::profiles::Safety::Production);
        assert_eq!(crate::ext::envplus::profiles::profile(&e, &shop.id, "dev").hooks[0].name, "seed", "the rest is back");
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn session_gate() {
        let (t, e) = engine("sgate");
        let shop = e.add_project(&t.join("projects").join("shop").to_string_lossy()).unwrap();
        let tools = e.add_project(&t.join("projects").join("tools").to_string_lossy()).unwrap();
        let id = start(&e, &json!({"agent": "copy", "projects": [shop.id]})).unwrap()["run"]["id"].as_str().unwrap().to_string();
        let call = |run: &str, name: &str, args: Value| crate::mcp::handle_as(&e, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}), Some(run)).unwrap()["result"].clone();
        // reading is fine; the run's project is fine; another project, group stops, new folders are not
        assert!(call(&id, "list_projects", json!({}))["isError"].is_null());
        let r = call(&id, "add_service", json!({"projectId": tools.id, "name": "x", "command": "printenv"}));
        assert_eq!(r["isError"], true, "{r}");
        assert!(r["content"][0]["text"].as_str().unwrap().contains("isn't part of this setup run"));
        assert_eq!(call(&id, "stop_group", json!({"groupId": "g"}))["isError"], true);
        assert_eq!(call(&id, "add_project", json!({"path": "/tmp"}))["isError"], true);
        // The server holds the deny list itself, and a second project can't carry a call past the scope check.
        assert!(gate(&e, &id, "deploy", &json!({"projectId": shop.id})).unwrap_err().contains("isn't available"));
        assert!(gate(&e, &id, "close_share", &json!({"shareId": "nope"})).unwrap_err().contains("isn't available"));
        assert!(gate(&e, &id, "link_services", &json!({"projectId": shop.id, "toProjectId": tools.id})).unwrap_err().contains("isn't part"));
        assert!(gate(&e, &id, "update_service", &json!({"projectId": shop.id, "service": "web", "command": "npm run dev"})).is_ok());
        assert_eq!(load(&e).unwrap().applied.len(), 1, "the first change remembers how it ran");
        // a wrong or ended run: every tool refused, setup_progress still answers stop
        assert_eq!(call("run-other", "list_projects", json!({}))["isError"], true);
        stop(&e);
        let r = call(&id, "start", json!({"projectId": shop.id}));
        assert!(r["content"][0]["text"].as_str().unwrap().contains("over"), "{r}");
        assert_eq!(call(&id, "setup_progress", json!({"runId": id}))["structuredContent"]["stop"], true);
        // without a session id (the person's own Claude): no gate
        assert!(crate::mcp::handle(&e, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_projects", "arguments": {}}})).unwrap()["result"]["isError"].is_null());
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn view_keeps_newer_progress_and_values_can_wait() {
        let (t, e) = engine("view");
        let shop = e.add_project(&t.join("projects").join("shop").to_string_lossy()).unwrap();
        let id = start(&e, &json!({"agent": "copy", "projects": [shop.id]})).unwrap()["run"]["id"].as_str().unwrap().to_string();
        progress(&e, &json!({"runId": id, "phase": "done"})).unwrap();
        // the view saves under the lock: it never brings back "working"
        assert_eq!(view(&e)["run"]["state"], "done");
        assert_eq!(load(&e).unwrap().state, "done");
        // an ended run stays on the Projects page until closed
        assert_eq!(summary(&e)["state"], "done");
        dismiss(&e);
        assert!(summary(&e).is_null());
        // skip a value: out of the list, counted as left for later
        let _ = update(&e, |r| {
            r.state = "working".into();
            r.dismissed = false;
        });
        e.ask_secret(&shop.id, "STRIPE_KEY", Some("checkout"));
        assert_eq!(view(&e)["secrets"].as_array().unwrap().len(), 1);
        skip_value(&e, &json!({"projectId": shop.id, "name": "STRIPE_KEY"})).unwrap();
        let v = view(&e);
        assert!(v["secrets"].as_array().unwrap().is_empty());
        assert!(v["checklist"].as_array().unwrap().iter().any(|i| i["id"] == "secrets" && i["state"] == "skipped"), "{v}");
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn changed_paths_stay_inside() {
        let f = vec!["/home/me/code/shop".to_string()];
        assert_eq!(inside("/home/me/code/shop/src/a.ts", None, &f).as_deref(), Some("/home/me/code/shop/src/a.ts"));
        assert_eq!(inside("src/a.ts", Some("/home/me/code/shop"), &f).as_deref(), Some("/home/me/code/shop/src/a.ts"));
        assert!(inside("src/a.ts", None, &f).is_none());
        assert!(inside("/home/me/code/shop2/x", None, &f).is_none());
        assert!(inside("/home/me/code/shop/../x", None, &f).is_none());
        assert!(inside("/home/me/.ssh/config", None, &f).is_none());
    }

    #[test]
    fn nice_names() {
        assert_eq!(nice_need("runtime:node@>=20"), "Node.js 20");
        assert_eq!(nice_need("tool:docker"), "Docker");
        // npm's claude.cmd: cmd.exe would run what follows `&` or expand `%VAR%`.
        assert!(agent::is_batch(Path::new("C:/Users/a/AppData/Roaming/npm/claude.CMD")) && !agent::is_batch(Path::new("/home/a/.local/bin/claude")));
        for bad in ["C:/code/a&calc", "%USERPROFILE%", "a|b", "x^y", "q\"z"] {
            assert!(!agent::cmd_safe(bad), "{bad}");
        }
        assert!(agent::cmd_safe("C:/Users/me/AppData/Roaming/Forge/agent/setup-1.settings.json"));
        assert_eq!(agent::parse_version("2.1.318 (Claude Code)\n"), Some((2, 1, 318)));
        assert!(agent::parse_version("2.1.200 (Claude Code)").unwrap() < agent::SETUP_MIN_CLAUDE);
        assert_eq!(agent::parse_version("no version"), None);
    }
}
