//! Package `pipelines` (PLAN-v5 §9): a project's pipelines in `.forge/pipeline.yml` (steps: scan, install, test,
//! security, qa-agent, build, checkpoint, merge, deploy; triggers: push, worktree, schedule, manual), run by Forge in
//! the project's runner, with a run history and logs. Agents read the file and propose changes (`pipeline_propose`):
//! the person sees the diff in the project's Pipeline tab and accepts it. Running asks the person (`pipeline_run`).
//!
//!   GET  /api/projects/:id/pipeline                  {path, exists, text, file, problems, proposals}
//!   PUT  /api/projects/:id/pipeline {file | text}    saves from the editor (checked)
//!   POST /api/projects/:id/pipeline/run {pipeline?}  starts a run -> {run}
//!   GET  /api/projects/:id/pipeline/runs             {runs: [...]} newest first, with steps
//!   GET  /api/projects/:id/pipeline/runs/:run        one run, with the tail of its log
//!   POST /api/projects/:id/pipeline/proposals/:pid/accept | reject
//!
//! All routes are the person's (the window's); agents use the MCP tools.

pub mod file;
pub mod run;
pub mod triggers;
#[cfg(test)]
mod tests;

use super::{Check, Field, Kind, Migration, Package, Routed, UiHooks};
use crate::authority::ToolGate;
use crate::engine::Engine;
use crate::mcp::{arg, n, s, tool};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use tiny_http::Method;

pub struct Pipelines;

const TABLES: &[&str] = &["pipeline_runs", "pipeline_steps", "pipeline_proposals"];

impl Package for Pipelines {
    fn name(&self) -> &'static str {
        "pipelines"
    }
    fn title(&self) -> &'static str {
        "Pipelines"
    }
    fn summary(&self) -> &'static str {
        "AI-configurable pipelines: build, test and release steps an agent sets up and Forge runs."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn needs(&self) -> &'static [&'static str] {
        &["agents"]
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "runner", kind: Kind::OneOf(&["local", "container"]), default: "container", about: "where command steps run: the project's running container when it has one (else this computer), or always this computer" },
            Field { key: "pipelines", kind: Kind::List, default: "[]", about: "projects (ids) whose .forge/pipeline.yml the setup wrote or checked" },
        ]
    }
    fn needs_setup(&self) -> bool {
        true
    }
    fn setup_brief(&self) -> &'static str {
        "- [ ] Read the project's existing CI files (GitHub Actions, GitLab CI, Bitbucket Pipelines) and the scripts it has.\n\
         - [ ] Write its pipelines with pipeline_propose {projectId, yaml, why} (format: package_doc pipelines); the person accepts the diff in the project's Pipeline tab.\n\
         - [ ] Finish with package_config_set {values: {pipelines: [<project id>]}, done: true}: done means each listed project's .forge/pipeline.yml reads without problems."
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration {
            id: "1",
            sql: "CREATE TABLE IF NOT EXISTS pipeline_runs (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, pipeline TEXT NOT NULL, trigger TEXT NOT NULL,
                    status TEXT NOT NULL, started_at INTEGER NOT NULL, finished_at INTEGER, error TEXT);
                  CREATE INDEX IF NOT EXISTS pipeline_runs_project ON pipeline_runs(project_id, started_at);
                  CREATE TABLE IF NOT EXISTS pipeline_steps (
                    run_id TEXT NOT NULL, idx INTEGER NOT NULL, kind TEXT NOT NULL, status TEXT NOT NULL,
                    started_at INTEGER, finished_at INTEGER, summary TEXT, PRIMARY KEY(run_id, idx));
                  CREATE TABLE IF NOT EXISTS pipeline_proposals (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, yaml TEXT NOT NULL, why TEXT NOT NULL DEFAULT '',
                    created_at INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'pending');",
        }]
    }
    fn tables(&self) -> &'static [&'static str] {
        TABLES
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["pipeline_get", "pipeline_propose", "pipeline_run", "pipeline_runs"]
    }
    fn tools(&self) -> Vec<Value> {
        let pid = s("Forge project id");
        vec![
            tool("pipeline_get", "A project's pipelines (.forge/pipeline.yml): the file's text, its pipelines and steps, any problems reading it, open proposals and the last runs. Read it (and package_doc pipelines for the format) before proposing a change.", json!({"projectId": pid.clone()}), &["projectId"]),
            tool(
                "pipeline_propose",
                "Propose a new .forge/pipeline.yml for a project (the whole file). Forge checks it and shows the person the diff in the project's Pipeline tab; it is written only when they accept. Steps: scan, install, test, security, qa-agent, build, checkpoint, merge, deploy; triggers: push, worktree, schedule (with schedule: \"HH:MM\"), manual. Never a secret value in it.",
                json!({"projectId": pid.clone(), "yaml": s("the whole new file"), "why": s("one or two lines for the person: what changes and why")}),
                &["projectId", "yaml"],
            ),
            tool("pipeline_run", "Run one of a project's pipelines now (asks the person first). Starts in the background and returns the run id: follow it with pipeline_runs.", json!({"projectId": pid.clone(), "pipeline": s("pipeline name (default: the first that runs by hand)")}), &["projectId"]),
            tool("pipeline_runs", "A project's pipeline runs, newest first: status, trigger, each step's result and one line about it.", json!({"projectId": pid, "limit": n("how many (default 10, at most 50)")}), &["projectId"]),
        ]
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        let project = || arg(a, "projectId").ok_or_else(|| "`projectId` is required".to_string()).and_then(|id| e.project(id));
        Some(match name {
            "pipeline_get" => project().map(|p| view(e, &p)),
            "pipeline_propose" => project().and_then(|p| propose(e, &p, arg(a, "yaml").unwrap_or(""), arg(a, "why").unwrap_or(""))),
            "pipeline_run" => project().and_then(|p| start_run(e, &p, arg(a, "pipeline"), "manual")),
            "pipeline_runs" => project().map(|p| json!({"runs": run::history(e, &p.id, a.get("limit").and_then(|v| v.as_u64()).unwrap_or(10).clamp(1, 50) as usize)})),
            _ => return None,
        })
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "projects", _, "pipeline", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, b: &Value) -> Routed {
        let ["api", "projects", id, "pipeline", rest @ ..] = seg else { return None };
        use Method::*;
        let p = match e.project(id) {
            Ok(p) => p,
            Err(x) => return Some(Err((404, x))),
        };
        let bad = |x: String| (400, x);
        Some(match (m, rest) {
            (Get, []) => Ok(view(e, &p)),
            (Put, []) => save(e, &p, b).map_err(bad),
            (Post, ["run"]) => start_run(e, &p, b.get("pipeline").and_then(|v| v.as_str()), "manual").map_err(|x| (409, x)),
            (Get, ["runs"]) => Ok(json!({"runs": run::history(e, &p.id, 30)})),
            (Get, ["runs", r]) => run::one(e, &p.id, r, 400).ok_or_else(|| (404, format!("no run {r}"))),
            (Post, ["proposals", pid, "accept"]) => accept(e, &p, pid).map_err(bad),
            (Post, ["proposals", pid, "reject"]) => reject(e, &p, pid).map_err(bad),
            _ => return None,
        })
    }
    fn background(&self, e: &Engine) {
        run::recover(e);
        triggers::spawn(e, super::job(e, "pipelines"));
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[], project_tab: Some("Pipeline"), settings: None }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["pipeline-runs"]
    }
    fn checks(&self, e: &Engine, config: &Map<String, Value>) -> Vec<Check> {
        let ids: Vec<String> = config.get("pipelines").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let mut out = vec![];
        for id in ids {
            let name = format!("pipeline file of {id}");
            match e.project(&id) {
                Err(x) => out.push(Check::fail(&name, x)),
                Ok(p) => match file::read(Path::new(&p.path)) {
                    Ok(Some(_)) => out.push(Check::ok(&name)),
                    Ok(None) => out.push(Check::fail(&name, format!("{} has no {}: propose one with pipeline_propose and have the person accept it", p.name, file::PATH))),
                    Err((_, x)) => out.push(Check::fail(&name, x.join("; "))),
                },
            }
        }
        out
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::pipelines::tab(app, ui, p);
    }
}

/// The `runner` setting (`container` | `local`).
pub fn runner_setting(e: &Engine) -> String {
    super::config::read(&super::config::global_path(e, "pipelines")).ok().flatten().and_then(|d| d.front.get("runner").and_then(|v| v.as_str()).map(String::from)).unwrap_or_else(|| "container".into())
}

/// Every project's pipeline runs that finished since `since_ms` (the phone's widget and the daily digest):
/// `{project, projectName, pipeline, status, finishedAt, error}`, newest first. Empty while not installed.
// Read by the phone package (its pipeline-runs widget and the daily digest).
#[allow(dead_code)]
pub fn recent_runs(e: &Engine, since_ms: i64) -> Vec<Value> {
    if !super::installed(e, "pipelines") {
        return vec![];
    }
    run::recent(e, since_ms)
}

// the file and its proposals ------------------------------------------------------------------------------------------

fn view(e: &Engine, p: &crate::store::Project) -> Value {
    let repo = Path::new(&p.path);
    let (exists, text, f, problems) = match file::read(repo) {
        Ok(Some((t, f))) => (true, t, Some(f), vec![]),
        Ok(None) => (false, String::new(), None, vec![]),
        Err((t, x)) => (true, t, None, x),
    };
    json!({
        "projectId": p.id,
        "path": repo.join(file::PATH),
        "exists": exists,
        "text": text,
        "file": f,
        "problems": problems,
        "starter": file::starter(),
        "kinds": file::KINDS,
        "triggers": file::TRIGGERS,
        "defaults": file::COMMAND_KINDS.iter().map(|k| (k.to_string(), json!(file::default_command(repo, k)))).collect::<Map<String, Value>>(),
        "proposals": proposals(e, &p.id),
        "runs": run::history(e, &p.id, 5),
    })
}

/// The editor's save: `{file}` (as `pipeline_get` gives it) or `{text}`.
fn save(e: &Engine, p: &crate::store::Project, b: &Value) -> Result<Value, String> {
    let repo = Path::new(&p.path);
    let text = match (b.get("file"), b.get("text").and_then(|v| v.as_str())) {
        (Some(f), _) if !f.is_null() => file::save(repo, &file::from_json(f).map_err(|x| x.join("; "))?)?,
        (_, Some(t)) => {
            file::parse(t).map_err(|x| x.join("; "))?;
            file::save_text(repo, t)?;
            t.to_string()
        }
        _ => return Err("send `file` (the pipelines) or `text` (the whole file)".into()),
    };
    e.store.add_event("pipeline.saved", Some(&p.id), Some("pipeline"), &format!("Pipelines of {} saved", p.name));
    e.bump();
    Ok(json!({"saved": repo.join(file::PATH), "text": text}))
}

pub fn proposals(e: &Engine, project: &str) -> Vec<Value> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT id, yaml, why, created_at FROM pipeline_proposals WHERE project_id=? AND state='pending' ORDER BY created_at DESC")?;
            st.query_map([project], |r| Ok(json!({"id": r.get::<_, String>(0)?, "yaml": r.get::<_, String>(1)?, "why": r.get::<_, String>(2)?, "createdAt": r.get::<_, i64>(3)?})))?.collect()
        })
        .unwrap_or_default()
}

fn propose(e: &Engine, p: &crate::store::Project, yaml: &str, why: &str) -> Result<Value, String> {
    if yaml.trim().is_empty() {
        return Err("`yaml` is the whole new .forge/pipeline.yml".into());
    }
    if yaml.len() > 64 * 1024 {
        return Err("the file is too long (64 KB at most)".into());
    }
    let f = file::parse(yaml).map_err(|x| format!("the proposal does not read: {}", x.join("; ")))?;
    if why.contains('\n') && why.lines().count() > 6 {
        return Err("`why` is one or two lines".into());
    }
    if super::config::looks_secret("why", why) {
        return Err("`why` looks like it holds a secret value".into());
    }
    let id = format!("prop-{}-{}", crate::store::now(), crate::vault::hex(&crate::vault::random_bytes::<3>()));
    // One open proposal per project: a newer one replaces the older.
    e.store
        .with(|c| {
            c.execute("UPDATE pipeline_proposals SET state='replaced' WHERE project_id=? AND state='pending'", [&p.id])?;
            c.execute("INSERT INTO pipeline_proposals(id, project_id, yaml, why, created_at) VALUES(?, ?, ?, ?, ?)", rusqlite::params![id, p.id, yaml, why, crate::store::now()])
        })
        .map_err(|x| x.to_string())?;
    e.store.add_event("pipeline.proposed", Some(&p.id), Some("pipeline"), &format!("An agent proposed new pipelines for {}", p.name));
    e.bump();
    Ok(json!({"proposal": id, "pipelines": f.names(), "next": "The person reviews the diff in the project's Pipeline tab in Forge and accepts or rejects it. pipeline_get shows whether it is still open."}))
}

fn take_proposal(e: &Engine, project: &str, id: &str) -> Result<String, String> {
    e.store
        .with(|c| c.query_row("SELECT yaml FROM pipeline_proposals WHERE id=? AND project_id=? AND state='pending'", [id, project], |r| r.get::<_, String>(0)))
        .map_err(|_| format!("no open proposal {id}"))
}

fn set_proposal(e: &Engine, id: &str, state: &str) {
    let _ = e.store.with(|c| c.execute("UPDATE pipeline_proposals SET state=? WHERE id=?", [state, id]));
}

/// Accept: the proposed text is written as it was proposed (checked again).
pub fn accept(e: &Engine, p: &crate::store::Project, id: &str) -> Result<Value, String> {
    let yaml = take_proposal(e, &p.id, id)?;
    file::parse(&yaml).map_err(|x| x.join("; "))?;
    file::save_text(Path::new(&p.path), &yaml)?;
    set_proposal(e, id, "accepted");
    e.store.add_event("pipeline.accepted", Some(&p.id), Some("pipeline"), &format!("Proposed pipelines of {} accepted", p.name));
    e.bump();
    Ok(json!({"accepted": id}))
}

pub fn reject(e: &Engine, p: &crate::store::Project, id: &str) -> Result<Value, String> {
    take_proposal(e, &p.id, id)?;
    set_proposal(e, id, "rejected");
    e.bump();
    Ok(json!({"rejected": id}))
}

fn start_run(e: &Engine, p: &crate::store::Project, name: Option<&str>, trigger: &str) -> Result<Value, String> {
    let f = match file::read(Path::new(&p.path)) {
        Ok(Some((_, f))) => f,
        Ok(None) => return Err(format!("{} has no {} yet", p.name, file::PATH)),
        Err((_, x)) => return Err(format!("{} does not read: {}", file::PATH, x.join("; "))),
    };
    let pl = f.pick(name)?;
    let id = run::start(e, p, pl, trigger)?;
    Ok(json!({"run": id, "pipeline": pl.name, "steps": run::step_lines(pl)}))
}

/// `pipeline_run`'s gate (`authority::Rule::PipelineRun`): asks the person, listing the steps; merge and deploy
/// called out.
pub fn gate(e: &Engine, a: &Value) -> ToolGate {
    let Some(p) = arg(a, "projectId").and_then(|id| e.project(id).ok()) else {
        return ToolGate::Refuse(match arg(a, "projectId") {
            Some(id) => format!("no project `{id}`"),
            None => "`projectId` is required".into(),
        });
    };
    let f = match file::read(Path::new(&p.path)) {
        Ok(Some((_, f))) => f,
        Ok(None) => return ToolGate::Refuse(format!("{} has no {} yet: propose one with pipeline_propose", p.name, file::PATH)),
        Err((_, x)) => return ToolGate::Refuse(format!("{} does not read: {}", file::PATH, x.join("; "))),
    };
    let pl = match f.pick(arg(a, "pipeline")) {
        Ok(pl) => pl,
        Err(x) => return ToolGate::Refuse(x),
    };
    let mut sp = crate::approvals::Spec::new("pipeline", &format!("run the {} pipeline of {}", pl.name, p.name));
    sp.project = Some(p.id.clone());
    sp.target = pl.name.clone();
    sp.lines = run::step_lines(pl);
    for (k, words) in [("merge", "It merges into a base branch."), ("deploy", "It deploys.")] {
        if pl.steps.iter().any(|s| s.kind == k) {
            sp.lines.push(words.into());
        }
    }
    ToolGate::Ask(Box::new(sp))
}
