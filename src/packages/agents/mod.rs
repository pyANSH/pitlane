//! Package `agents` (PLAN-v5 §6, §8, §11): T3 Code and Claude Code connected in one click, agent jobs (the T3 link),
//! the agentic workflow settings, and the activity timeline.
//!
//! * [`connect`]: Settings > Agents > Connect Claude Code / Connect T3 Code, `forge connect claude|t3`.
//! * [`jobs`]: [`request_agent`], the one API other packages call to hand work to an agent.
//! * [`launch`]: the [`launch::Launcher`] trait (T3 threads, `claude -p`), mocked in tests.
//! * [`timeline`]: [`record`], who did what on a project, with the checkpoint that undoes it.
//! * [`hooks`]: hook points for checkpoints, crash reports and worktrees (other packages register the real ones).
//!
//!   GET  /api/agents                        tools found here, connected state, workflow settings
//!   GET  /api/agents/connect/:tool          what connecting would write (preview)
//!   POST /api/agents/connect/:tool          connect (the person's); backup first
//!   POST /api/agents/connect-undo {backup?} put back the newest (or that) connect backup (the person's)
//!   GET  /api/agents/jobs[?project=&status=]
//!   GET  /api/agents/jobs/:id
//!   POST /api/agents/jobs {kind, projectId?, title, brief, tool?}   (the person's; agents: MCP agent_job, which asks)
//!   POST /api/agents/jobs/:id/start {tool?} | /cancel        (the person's; `tool`: t3 | claude-code)
//!   POST /api/agents/test/:tool             proves Forge reaches T3 Code / Claude Code, starts nothing (the person's)
//!   GET  /api/agents/activity[?project=&limit=]
//!   POST /api/agents/activity/:id/undo                       (the person's)

pub mod connect;
pub mod hooks;
pub mod jobs;
pub mod launch;
pub mod timeline;
#[cfg(test)]
mod tests;

pub use jobs::{AgentJob, JobKind, request_agent};
pub use timeline::{Actor, record};

use super::{Check, Field, Kind, Migration, Package, Routed, UiHooks};
use crate::engine::Engine;
use crate::mcp::{arg, n, s, tool};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tiny_http::Method;

pub struct Agents;

pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
pub const TOOL_WORDS: &[&str] = &["t3", "claude-code", "preferred", "none"];

/// The folders connect reads: this computer's; in tests a folder inside the engine's data (never the real home).
pub fn homes(e: &Engine) -> connect::Homes {
    if cfg!(test) {
        let h = e.data.join("home");
        connect::Homes::under(&h, None, None, None)
    } else {
        let _ = e;
        connect::Homes::real()
    }
}

/// The folders a connect writes: [`homes`] plus the Claude Code homes across WSL (none in tests).
pub fn connect_homes(e: &Engine) -> connect::Homes {
    if cfg!(test) { homes(e) } else { homes(e).with_bridges(&this_exe()) }
}

/// `auto_connect` (engine start, then every minute, so a new Claude home or T3 provider home is connected soon after
/// it appears): connects Claude Code and T3 Code where Forge's entries are missing, with a backup first, and never
/// touches an entry the person changed ([`connect::auto_filter`]). Off unless `auto_connect: true`.
pub fn auto_connect(e: &Engine) -> Value {
    let on = jobs::settings(e, None).get("auto_connect").is_some_and(|v| *v == json!(true) || *v == json!("true"));
    if !on {
        return json!({"off": true});
    }
    let (h, exe) = (connect_homes(e), this_exe());
    let agents = e.data.join("agents");
    let mut out = vec![];
    for tool in ["claude-code", "t3"] {
        let Ok(mut p) = connect::plan(tool, &h, &exe) else { continue };
        let left = connect::auto_filter(&mut p, &connect::written(&agents));
        if p.changes.is_empty() {
            out.push(json!({"tool": tool, "written": [], "left": left}));
            continue;
        }
        let label = if tool == "t3" { "T3 Code" } else { "Claude Code" };
        match connect::apply(&p, &connect::backups_dir(&e.data)) {
            Ok(r) => {
                record(e, None, Actor::Automation, &format!("Connected {label} to Forge on its own (auto_connect): {} file(s) written, each backed up first", p.changes.len()), None);
                out.push(json!({"tool": tool, "written": r["written"], "backup": r["backup"], "left": left}));
            }
            Err(x) => {
                record(e, None, Actor::Automation, &format!("Couldn't connect {label} to Forge on its own: {x}"), None);
                out.push(json!({"tool": tool, "error": x, "left": left}));
            }
        }
    }
    json!({"tools": out})
}

/// This forge as the agents start it.
pub fn this_exe() -> String {
    if cfg!(test) {
        return "forge".into();
    }
    crate::update::kind::launch_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "forge".into())
}

/// `request_agent_setup`'s agent: starts a setup job for a package with `tool` (the person's "Set up with T3 Code"),
/// else with the tool chosen for setup jobs. None when no agent takes it (the window shows the checklist, the
/// "Set up with ..." buttons and "Copy brief").
pub fn request_setup(e: &Engine, p: &dyn Package, project: Option<&crate::store::Project>, brief: &str, tool: Option<launch::Tool>) -> Option<Value> {
    if !super::installed(e, "agents") {
        return None;
    }
    tool.or(jobs::route_of(&jobs::settings(e, project), JobKind::Setup).0)?;
    let text = format!(
        "Set up the Forge package `{}` ({}). Read its doc first: forge tool package_doc {{name: \"{}\"}}. Follow the checklist, save results with package_config_set and finish with done: true.\n\n{brief}",
        p.name(),
        p.title(),
        p.name()
    );
    let mut job = AgentJob::new(JobKind::Setup, project.map(|x| x.id.as_str()), &format!("Set up {}", p.title()), &text);
    job.package = Some(p.name().to_string());
    job.source = "package".into();
    job.tool = tool;
    request_agent(e, job).ok()
}

/// Whether each tool can be started here (`GET /api/agents` `reach`): `{available, how}` or `{available: false, why}`.
pub fn reach(e: &Engine) -> Value {
    let l = launch::launcher(e);
    let one = |t: launch::Tool| match l.available(e, t) {
        Ok(how) => json!({"available": true, "how": how}),
        Err(why) => json!({"available": false, "why": why}),
    };
    json!({"t3": one(launch::Tool::T3), "claude": one(launch::Tool::Claude)})
}

fn require_person() -> Result<(), (u16, String)> {
    crate::authority::require_person("do this").map_err(|x| (403, x))
}

impl Package for Agents {
    fn name(&self) -> &'static str {
        "agents"
    }
    fn title(&self) -> &'static str {
        "Agents"
    }
    fn summary(&self) -> &'static str {
        "T3 Code and Claude Code connected in one click, agentic workflow settings, and an activity timeline."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "preferred", kind: Kind::OneOf(&["t3", "claude-code", "none"]), default: "none", about: "the agent Forge hands work to" },
            Field { key: "auto_connect", kind: Kind::Bool, default: "false", about: "connect Claude Code and T3 Code to Forge on their own when Forge's entry is missing (backup first; never over your own changes)" },
            Field { key: "workflow", kind: Kind::Text, default: "", about: "notes on how agents should work in these projects" },
            Field { key: "agent_for", kind: Kind::Map, default: "{}", about: "per job kind (setup, crash_fix, qa, merge_conflict, dep_update, try_again): t3 | claude-code | preferred | none" },
            Field { key: "model_for", kind: Kind::Map, default: "{}", about: "per job kind: the model slug (empty: the tool's default)" },
            Field { key: "effort_for", kind: Kind::Map, default: "{}", about: "per job kind: low | medium | high | xhigh | max" },
            Field { key: "max_agents_per_project", kind: Kind::Int, default: "2", about: "agents running at once in one project (more wait in a queue)" },
            Field { key: "t3_provider", kind: Kind::Text, default: "", about: "T3 Code provider instance used with a model (claudeAgent, codex...)" },
            Field { key: "secrets", kind: Kind::Secrets, default: "[]", about: "vault names it uses (names only)" },
        ]
    }
    fn needs_setup(&self) -> bool {
        true
    }
    fn setup_brief(&self) -> &'static str {
        "- [ ] Find which agents are installed (T3 Code, Claude Code) and which one the person wants Forge to use.\n\
         - [ ] Connect Forge's MCP server to it and check that `packages` answers from inside a session.\n\
         - [ ] Save the choice with package_config_set {name: \"agents\", values: {preferred: ...}}.\n\
         - [ ] Finish with package_config_set {done: true}."
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration {
            id: "1",
            sql: "CREATE TABLE IF NOT EXISTS agent_jobs (id TEXT PRIMARY KEY, project_id TEXT, kind TEXT NOT NULL, tool TEXT, model TEXT, effort TEXT, title TEXT NOT NULL, brief TEXT NOT NULL, status TEXT NOT NULL, thread TEXT, link TEXT, worktree TEXT, branch TEXT, package TEXT, source TEXT NOT NULL, error TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, followed_up_at INTEGER);
                  CREATE INDEX IF NOT EXISTS agent_jobs_project ON agent_jobs(project_id, status);
                  CREATE TABLE IF NOT EXISTS agent_activity (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id TEXT, at INTEGER NOT NULL, actor_kind TEXT NOT NULL, actor TEXT NOT NULL, what TEXT NOT NULL, checkpoint TEXT, link TEXT, undone_at INTEGER);
                  CREATE INDEX IF NOT EXISTS agent_activity_project ON agent_activity(project_id, id);",
        }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["agent_jobs", "agent_activity"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["agent_jobs", "agent_job", "activity"]
    }
    fn tools(&self) -> Vec<Value> {
        let pid = s("Forge project id");
        vec![
            tool("agent_jobs", "Agent jobs Forge handed to T3 Code or Claude Code (setup, crash_fix, qa, merge_conflict, dep_update, try_again): status (queued, starting, running, waiting, done, failed, cancelled, manual), thread link, branch.", json!({"projectId": pid.clone(), "status": s("only jobs in this status")}), &[]),
            tool(
                "agent_job",
                "Hand a job to another agent (T3 Code thread or Claude Code session, as the person's workflow settings pick for the kind). Asks the person. Jobs that change code (crash_fix, dep_update, try_again) work on their own branch; agents never merge into a base branch or deploy to production. Never put a secret value in the brief.",
                json!({"kind": s("setup | crash_fix | qa | merge_conflict | dep_update | try_again"), "projectId": pid.clone(), "title": s("one line"), "brief": s("what to do and what done looks like"), "worktree": s("base branch for its own worktree (optional)")}),
                &["kind", "title", "brief"],
            ),
            tool("activity", "A project's activity timeline: who (you, an agent, automation) did what and when, and whether it can be undone from a checkpoint (the person undoes it in the window).", json!({"projectId": pid, "limit": n("rows, default 50")}), &[]),
        ]
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        Some(match name {
            "agent_jobs" => Ok(json!({"jobs": jobs::list(e, arg(a, "projectId"), arg(a, "status"), 100)})),
            "agent_job" => (|| {
                let kind = arg(a, "kind").and_then(JobKind::parse).ok_or_else(|| format!("`kind` is one of {}", jobs::KINDS.join(", ")))?;
                let mut job = AgentJob::new(kind, arg(a, "projectId"), arg(a, "title").unwrap_or(kind.label()), arg(a, "brief").ok_or("`brief` is required")?);
                job.worktree = arg(a, "worktree").map(String::from);
                job.source = if crate::authority::is_person() { "person".into() } else { "agent".into() };
                request_agent(e, job)
            })(),
            "activity" => {
                let limit = a.get("limit").and_then(|v| v.as_u64()).unwrap_or(50).min(500) as usize;
                Ok(json!({"activity": timeline::list(e, arg(a, "projectId"), limit)}))
            }
            _ => return None,
        })
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "agents", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
        use Method::*;
        let bad = |x: String| (400, x);
        let qs = |k: &str| q.get(k).map(String::as_str).filter(|s| !s.is_empty());
        let bs = |k: &str| b.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
        Some(match (m, seg) {
            (Get, ["api", "agents"]) => {
                let h = homes(e);
                Ok(json!({
                    "detected": launch::detected(&h.home),
                    "reach": reach(e),
                    "connect": connect::status(&h),
                    "settings": Value::Object(jobs::settings(e, None)),
                    "kinds": jobs::KINDS,
                    "efforts": EFFORTS,
                    "tools": TOOL_WORDS,
                    "lastBackup": connect::latest_backup(&e.data),
                }))
            }
            (Get, ["api", "agents", "connect", t]) => connect::plan(t, &connect_homes(e), &this_exe()).map(|p| json!(p)).map_err(bad),
            (Post, ["api", "agents", "connect", t]) => require_person().and_then(|_| {
                let p = connect::plan(t, &connect_homes(e), &this_exe()).map_err(bad)?;
                let r = connect::apply(&p, &connect::backups_dir(&e.data)).map_err(bad)?;
                let label = if p.tool == "t3" { "T3 Code" } else { "Claude Code" };
                record(e, None, Actor::Person, &format!("Connected {label} to Forge ({} file(s) written)", p.changes.len()), None);
                Ok(r)
            }),
            (Post, ["api", "agents", "connect-undo"]) => require_person().and_then(|_| {
                let dir = match bs("backup") {
                    Some(d) => std::path::PathBuf::from(d),
                    None => connect::latest_backup(&e.data).ok_or((404, "No connect backup to put back.".to_string()))?,
                };
                if !dir.starts_with(connect::backups_dir(&e.data)) {
                    return Err((400, "not a Forge connect backup".into()));
                }
                let r = connect::undo(&dir).map_err(bad)?;
                let _ = std::fs::rename(&dir, dir.with_extension("undone"));
                record(e, None, Actor::Person, "Put back the agent config from before a connect", None);
                Ok(r)
            }),
            (Get, ["api", "agents", "jobs"]) => Ok(json!({"jobs": jobs::list(e, qs("project"), qs("status"), 200)})),
            (Get, ["api", "agents", "jobs", id]) => jobs::get(e, id).ok_or((404, format!("no job {id}"))),
            (Post, ["api", "agents", "jobs"]) => require_person().and_then(|_| {
                let kind = bs("kind").and_then(JobKind::parse).ok_or_else(|| (400, format!("`kind` is one of {}", jobs::KINDS.join(", "))))?;
                let mut job = AgentJob::new(kind, bs("projectId"), bs("title").unwrap_or(kind.label()), bs("brief").unwrap_or(""));
                job.worktree = bs("worktree").map(String::from);
                job.tool = bs("tool").map(|t| launch::Tool::parse(t).ok_or_else(|| (400, "`tool` is t3 or claude-code".to_string()))).transpose()?;
                request_agent(e, job).map_err(bad)
            }),
            (Post, ["api", "agents", "jobs", id, "start"]) => require_person().and_then(|_| {
                let tool = bs("tool").map(|t| launch::Tool::parse(t).ok_or_else(|| (400, "`tool` is t3 or claude-code".to_string()))).transpose()?;
                jobs::start(e, id, tool).map_err(bad)
            }),
            (Post, ["api", "agents", "test", t]) => require_person().and_then(|_| {
                let tool = launch::Tool::parse(t).ok_or_else(|| (404, "`tool` is t3 or claude-code".to_string()))?;
                Ok(match launch::launcher(e).probe(e, tool) {
                    Ok(how) => json!({"tool": tool.id(), "ok": true, "text": how}),
                    Err(why) => json!({"tool": tool.id(), "ok": false, "text": why}),
                })
            }),
            (Post, ["api", "agents", "jobs", id, "cancel"]) => require_person().and_then(|_| jobs::cancel(e, id).map_err(bad)),
            (Get, ["api", "agents", "activity"]) => {
                let limit = qs("limit").and_then(|l| l.parse().ok()).unwrap_or(100usize).min(1000);
                Ok(json!({"activity": timeline::list(e, qs("project"), limit)}))
            }
            (Post, ["api", "agents", "activity", id, "undo"]) => require_person().and_then(|_| timeline::undo(e, id.parse().map_err(|_| (400, "bad id".to_string()))?).map_err(bad)),
            _ => return None,
        })
    }
    fn background(&self, e: &Engine) {
        let (me, job) = (e.clone(), super::job(e, "agents"));
        std::thread::spawn(move || {
            let mut round = 0u64;
            loop {
                // auto_connect at engine start, then every minute (new Claude / T3 provider homes).
                if round.is_multiple_of(3) {
                    auto_connect(&me);
                }
                round += 1;
                if !job.sleep(Duration::from_secs(20)) {
                    break;
                }
                jobs::tick(&me);
            }
        });
    }
    fn cli_verbs(&self) -> &'static [&'static str] {
        &["connect"]
    }
    fn cli(&self, cmd: &str, rest: &[&str]) -> Option<i32> {
        (cmd == "connect").then(|| cli_connect(rest))
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[], project_tab: Some("Activity"), settings: Some("Agents") }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["agent-activity"]
    }
    fn checks(&self, _e: &Engine, c: &Map<String, Value>) -> Vec<Check> {
        let mut out = vec![];
        let bad_words = |key: &str, ok: &dyn Fn(&str) -> bool| -> Vec<String> {
            c.get(key)
                .and_then(|v| v.as_object())
                .map(|m| m.iter().filter(|(k, v)| !jobs::KINDS.contains(&k.as_str()) || !v.as_str().is_some_and(ok)).map(|(k, v)| format!("{k}: {v}")).collect())
                .unwrap_or_default()
        };
        for (key, ok) in [("agent_for", &(|v: &str| TOOL_WORDS.contains(&v)) as &dyn Fn(&str) -> bool), ("effort_for", &|v: &str| EFFORTS.contains(&v)), ("model_for", &|v: &str| !v.trim().is_empty())] {
            let b = bad_words(key, ok);
            out.push(if b.is_empty() { Check::ok(key) } else { Check::fail(key, format!("unknown job kinds or values: {}", b.join(", "))) });
        }
        out
    }
    #[cfg(feature = "ui")]
    fn settings_ui(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::agents::settings(app, ui);
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::agents::activity_tab(app, ui, p);
    }
}

/// `forge connect claude|t3 [--yes] [--undo]`: shows what it writes, asks, writes (backup first).
fn cli_connect(rest: &[&str]) -> i32 {
    let data = crate::platform::data_dir();
    if rest.contains(&"--undo") {
        return match connect::latest_backup(&data).ok_or("No connect backup to put back.".to_string()).and_then(|d| connect::undo(&d).inspect(|_| {
            let _ = std::fs::rename(&d, d.with_extension("undone"));
        })) {
            Ok(v) => {
                println!("Put back: {}", v["restored"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default());
                0
            }
            Err(x) => {
                eprintln!("forge: {x}");
                1
            }
        };
    }
    let Some(t) = rest.iter().find(|x| !x.starts_with("--")) else {
        eprintln!("usage: forge connect claude|t3 [--yes] | forge connect --undo");
        return 1;
    };
    let plan = match connect::plan(t, &connect::Homes::real().with_bridges(&this_exe()), &this_exe()) {
        Ok(p) => p,
        Err(x) => {
            eprintln!("forge: {x}");
            return 1;
        }
    };
    for n in &plan.notes {
        println!("· {n}");
    }
    if plan.changes.is_empty() {
        println!("Nothing to write: already connected.");
        return 0;
    }
    for c in &plan.changes {
        println!("\n{} ({})\n  {}", c.what, c.path.display(), c.after.replace('\n', "\n  "));
    }
    if !rest.contains(&"--yes") {
        print!("\nWrite these {} change(s)? Each file is backed up first. [y/N] ", plan.changes.len());
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            println!("Nothing written.");
            return 0;
        }
    }
    match connect::apply(&plan, &connect::backups_dir(&data)) {
        Ok(v) => {
            println!("Connected. Backup: {} (forge connect --undo puts it back).", v["backup"].as_str().unwrap_or(""));
            0
        }
        Err(x) => {
            eprintln!("forge: {x}");
            1
        }
    }
}
