//! Agent jobs (PLAN-v5 §6 "T3 link", §8 "Agentic workflow setup"): every package hands work to an agent through
//! [`request_agent`]. Which tool takes which kind of job, with which model and effort, and how many agents may run
//! at once per project come from the package's config (`packages/agents.md`, a project's `.forge/agents.md` on top).
//! Table `agent_jobs`; a background round (every 20 s) follows running threads and starts queued jobs when a slot is
//! free.
//!
//! Limits every brief carries ([`RULES`]): agents never see secret values, never merge into a base branch, never
//! deploy to production. The brief itself is scrubbed of anything that looks like a secret before it leaves Forge.

use super::hooks;
use super::launch::{self, LaunchReq, RunState, Tool};
use super::timeline::{self, Actor};
use crate::engine::Engine;
use serde_json::{Map, Value, json};
use std::path::PathBuf;

/// What a job is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Setup,
    CrashFix,
    Qa,
    MergeConflict,
    DepUpdate,
    TryAgain,
}

pub const KINDS: &[&str] = &["setup", "crash_fix", "qa", "merge_conflict", "dep_update", "try_again"];

impl JobKind {
    pub fn parse(s: &str) -> Option<JobKind> {
        Some(match s {
            "setup" => JobKind::Setup,
            "crash_fix" => JobKind::CrashFix,
            "qa" => JobKind::Qa,
            "merge_conflict" => JobKind::MergeConflict,
            "dep_update" => JobKind::DepUpdate,
            "try_again" => JobKind::TryAgain,
            _ => return None,
        })
    }
    pub fn id(self) -> &'static str {
        match self {
            JobKind::Setup => "setup",
            JobKind::CrashFix => "crash_fix",
            JobKind::Qa => "qa",
            JobKind::MergeConflict => "merge_conflict",
            JobKind::DepUpdate => "dep_update",
            JobKind::TryAgain => "try_again",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            JobKind::Setup => "set up",
            JobKind::CrashFix => "fix a crash",
            JobKind::Qa => "review (QA)",
            JobKind::MergeConflict => "solve a merge conflict",
            JobKind::DepUpdate => "update dependencies",
            JobKind::TryAgain => "try again",
        }
    }
    /// Jobs that change code work in their own worktree, never on the base branch.
    pub fn own_worktree(self) -> bool {
        matches!(self, JobKind::CrashFix | JobKind::DepUpdate | JobKind::TryAgain)
    }
}

/// A job another package hands to an agent.
#[derive(Clone, Debug)]
pub struct AgentJob {
    pub kind: JobKind,
    /// The project it is about (None: Forge-wide, such as a package's global setup).
    pub project: Option<String>,
    pub title: String,
    /// What to do and what done looks like. Never a secret value (scrubbed anyway).
    pub brief: String,
    /// Run in a new worktree from this base (branch, tag or commit); None: in the project folder (or, for a kind
    /// that changes code, a worktree from the project's current branch).
    pub worktree: Option<String>,
    pub branch: Option<String>,
    /// The package whose setup this is (its setup request gets the thread).
    pub package: Option<String>,
    /// Who asked: `person`, `agent`, `automation` or a package name.
    pub source: String,
    /// The tool the person picked ("Set up with T3 Code"); None: the workflow settings pick.
    pub tool: Option<Tool>,
}

impl AgentJob {
    pub fn new(kind: JobKind, project: Option<&str>, title: &str, brief: &str) -> AgentJob {
        AgentJob { kind, project: project.map(String::from), title: title.into(), brief: brief.into(), worktree: None, branch: None, package: None, source: "person".into(), tool: None }
    }
}

/// The limits every brief ends with.
pub const RULES: &str = "\n\n## Rules (from Forge)\n\
- You never see secret values. Never open, print or copy env files or key files; ask the person for a value with the forge tool set_env_from_user (you only ever see names).\n\
- Never merge into a base branch (main, develop, the environment branches): leave your branch ready and say so; the person merges.\n\
- Never deploy to production.\n\
- Run and watch apps through Forge's MCP tools (start, restart, service_logs, diagnose), not in a shell.\n";

/// `n` random bytes as hex (ids, file names).
pub fn rand_hex(n: usize) -> String {
    let b: [u8; 16] = crate::vault::random_bytes();
    b[..n.min(16)].iter().map(|x| format!("{x:02x}")).collect()
}

pub const ACTIVE: &[&str] = &["starting", "running", "waiting"];

/// The workflow settings in effect for a project: the global config with the project's file on top.
pub fn settings(e: &Engine, project: Option<&crate::store::Project>) -> Map<String, Value> {
    let p = super::Agents;
    let mut m = super::super::config::defaults(&p, "ready");
    if let Ok(Some(d)) = super::super::config::read(&super::super::config::global_path(e, "agents")) {
        m.extend(d.front);
    }
    if let Some(pr) = project
        && let Ok(Some(d)) = super::super::config::read(&super::super::config::project_path(std::path::Path::new(&pr.path), "agents"))
    {
        m.extend(d.front);
    }
    m
}

/// Which tool, model and effort a kind of job gets.
pub fn route_of(s: &Map<String, Value>, kind: JobKind) -> (Option<Tool>, Option<String>, Option<String>) {
    let word = |k: &str| s.get(k).and_then(|m| m.get(kind.id())).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()).map(String::from);
    let preferred = s.get("preferred").and_then(|v| v.as_str()).unwrap_or("none").to_string();
    let tool = match word("agent_for").as_deref() {
        None | Some("preferred") => Tool::parse(&preferred),
        Some(x) => Tool::parse(x),
    };
    (tool, word("model_for"), word("effort_for"))
}

pub fn max_agents(s: &Map<String, Value>) -> i64 {
    s.get("max_agents_per_project").and_then(|v| v.as_i64()).filter(|n| *n > 0).unwrap_or(2)
}

fn active_count(e: &Engine, project: Option<&str>) -> i64 {
    let q = format!("SELECT COUNT(*) FROM agent_jobs WHERE status IN ('{}') AND (project_id IS ?1)", ACTIVE.join("','"));
    e.store.with(|c| c.query_row(&q, [project], |r| r.get(0))).unwrap_or(0)
}

/// The folder an agent works in: the project's, or (Forge-wide jobs) Forge's own agents folder.
fn work_dir(e: &Engine, project: Option<&crate::store::Project>) -> PathBuf {
    match project {
        Some(p) => crate::platform::native_path(&p.path),
        None => {
            let d = e.data.join("agents").join("workspace");
            let _ = std::fs::create_dir_all(&d);
            d
        }
    }
}

/// A branch name for a job's worktree.
pub fn branch_for(kind: JobKind, title: &str, id: &str) -> String {
    let slug: String = title.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let slug: Vec<&str> = slug.split('-').filter(|s| !s.is_empty()).take(5).collect();
    format!("forge/{}-{}-{}", kind.id().replace('_', "-"), slug.join("-"), id.trim_start_matches("aj-"))
}

/// The project's current branch (for a worktree base); None outside git.
fn current_branch(dir: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("git").args(["rev-parse", "--abbrev-ref", "HEAD"]).current_dir(dir).output().ok()?;
    let b = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !b.is_empty() && b != "HEAD").then_some(b)
}

/// Hands a job to an agent. Records it (and the timeline line), then starts the agent the workflow settings pick
/// for its kind; queued when the project already has its limit of agents running; `manual` (the brief to copy)
/// when no agent tool is chosen. Needs the agents package installed.
pub fn request_agent(e: &Engine, job: AgentJob) -> Result<Value, String> {
    if !super::super::installed(e, "agents") {
        return Err("The Agents package is not installed: install it in Forge > Settings > Packages.".into());
    }
    let project = job.project.as_deref().map(|id| e.project(id)).transpose()?;
    let s = settings(e, project.as_ref());
    let (routed, mut model, effort) = route_of(&s, job.kind);
    let tool = job.tool.or(routed);
    // A model is chosen for the routed tool: another tool picked by the person runs with its own default.
    if job.tool.is_some() && job.tool != routed {
        model = None;
    }
    let id = format!("aj-{}", rand_hex(4));
    let pid = project.as_ref().map(|p| p.id.clone());
    let (worktree, branch) = if job.kind.own_worktree() || job.worktree.is_some() {
        let base = job.worktree.clone().or_else(|| project.as_ref().and_then(|p| current_branch(&crate::platform::native_path(&p.path))));
        let br = job.branch.clone().unwrap_or_else(|| branch_for(job.kind, &job.title, &id));
        (base, Some(br))
    } else {
        (None, None)
    };
    let brief = format!("{}{}", job.brief.trim_end(), RULES);
    let brief = crate::redact::scrub(&crate::redact::redact(&brief, &crate::redact::known_secrets(e)));
    let status = match tool {
        None => "manual",
        Some(_) if active_count(e, pid.as_deref()) >= max_agents(&s) => "queued",
        Some(_) => "starting",
    };
    let now = crate::store::now();
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO agent_jobs(id,project_id,kind,tool,model,effort,title,brief,status,worktree,branch,package,source,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                rusqlite::params![id, pid, job.kind.id(), tool.map(|t| t.id()), model, effort, job.title, brief, status, worktree, branch, job.package, job.source, now, now],
            )
        })
        .map_err(|x| x.to_string())?;
    let actor = match job.source.as_str() {
        "person" => Actor::Person,
        "agent" => Actor::Agent("agent".into()),
        _ => Actor::Automation,
    };
    let what = match (tool, status) {
        (None, _) => format!("Wrote a brief to {}: {} (no agent tool chosen: copy it from the Activity tab)", job.kind.label(), job.title),
        (Some(t), "queued") => format!("Queued for {}: {} (the project's agent limit is reached)", t.label(), job.title),
        (Some(t), _) => format!("Asked {} to {}: {}", t.label(), job.kind.label(), job.title),
    };
    timeline::record_with_link(e, pid.as_deref(), actor, &what, None, Some(&format!("job:{id}")));
    if status == "starting" {
        dispatch(e, &id);
    }
    e.bump();
    get(e, &id).ok_or_else(|| "the job vanished".into())
}

/// Starts a recorded job's agent (in a thread; inline in tests).
pub fn dispatch(e: &Engine, id: &str) {
    let (me, id) = (e.clone(), id.to_string());
    let run = move || start_now(&me, &id);
    if cfg!(test) {
        run();
    } else {
        std::thread::spawn(run);
    }
}

/// The thread of the newest agent job of `project` on `branch` (worktree adoption: its owner).
pub fn thread_for_branch(e: &Engine, project: &str, branch: &str) -> Option<String> {
    use rusqlite::OptionalExtension;
    if !super::super::installed(e, "agents") {
        return None;
    }
    e.store
        .with(|c| c.query_row("SELECT thread FROM agent_jobs WHERE project_id=? AND branch=? AND thread IS NOT NULL ORDER BY created_at DESC, rowid DESC LIMIT 1", [project, branch], |r| r.get(0)).optional())
        .ok()
        .flatten()
}

/// What a Claude Code job reads first when Forge made its worktree.
pub fn worktree_note(m: &hooks::Made, branch: &str) -> String {
    let inst = m.instance.as_deref().map(|i| format!(" Its Forge project id is `{i}` (its own ports and database): use that id with start, restart and service_logs.")).unwrap_or_default();
    format!(
        "## Where you work (from Forge)
Forge made a worktree for this job: `{}`, on branch `{branch}` (from `{}`). You start in it. Commit there; don't switch branches and don't touch the main checkout.{inst}

",
        m.folder.display(),
        m.base
    )
}

/// What a Claude Code job reads first when Forge couldn't make its worktree: make one, never work on the checkout.
pub fn branch_note(branch: &str, base: Option<&str>, why: &str) -> String {
    let slug = branch.rsplit('/').next().unwrap_or(branch);
    let from = base.map(|b| format!(" {b}")).unwrap_or_default();
    format!(
        "## Your branch (from Forge)
Forge couldn't make a worktree for this job ({why}). Before you change anything, make your own and work only there: `git worktree add -b {branch} ../{slug}{from}`, then cd into it and commit there. Never switch the branch of this folder: the person works in it.

"
    )
}

fn start_now(e: &Engine, id: &str) {
    let Some(j) = get(e, id) else { return };
    let project = j["projectId"].as_str().and_then(|p| e.project(p).ok());
    let mut req = LaunchReq {
        job: id.to_string(),
        tool: j["tool"].as_str().and_then(Tool::parse),
        dir: work_dir(e, project.as_ref()),
        title: j["title"].as_str().unwrap_or("").to_string(),
        brief: j["brief"].as_str().unwrap_or("").to_string(),
        model: j["model"].as_str().map(String::from),
        effort: j["effort"].as_str().map(String::from),
        provider: settings(e, project.as_ref()).get("t3_provider").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from),
        worktree: j["worktree"].as_str().map(String::from),
        branch: j["branch"].as_str().map(String::from),
    };
    let pid = j["projectId"].as_str();
    // Claude Code works in its own Forge worktree (T3 Code makes its worktree itself, from --worktree / --branch).
    if req.tool == Some(Tool::Claude)
        && let (Some(p), Some(branch)) = (pid, req.branch.clone())
    {
        let base = req.worktree.clone();
        let note = match hooks::worktrees().create(e, p, &branch, base.as_deref(), &format!("claude:{id}")) {
            Ok(Some(m)) => {
                req.dir = m.folder.clone();
                timeline::record_with_link(e, pid, Actor::Automation, &format!("Made worktree {branch} for: {}", req.title), None, Some(&format!("worktree:{}", m.id)));
                worktree_note(&m, &branch)
            }
            Ok(None) => branch_note(&branch, base.as_deref(), "the Worktrees package isn't installed"),
            Err(x) => {
                timeline::record_with_link(e, pid, Actor::Automation, &format!("Couldn't make a worktree for {}: {x}", req.title), None, Some(&format!("job:{id}")));
                branch_note(&branch, base.as_deref(), &x)
            }
        };
        req.brief = format!("{note}{}", req.brief);
    }
    match launch::launcher(e).launch(e, &req) {
        Ok(l) => {
            set(e, id, "running", Some(&l.thread), l.link.as_deref(), None);
            if req.tool == Some(Tool::T3)
                && let (Some(p), Some(b)) = (pid, req.branch.as_deref())
            {
                hooks::worktrees().claim(e, p, b, &l.thread);
            }
            let shown = l.link.clone().unwrap_or_else(|| l.thread.clone());
            if let Some(pkg) = j["package"].as_str() {
                let _ = crate::packages::setup::set_thread(e, pkg, &shown);
            }
            let who = req.tool.map(|t| t.label()).unwrap_or("agent");
            timeline::record_with_link(e, pid, Actor::Agent(who.into()), &format!("Started on: {}", req.title), None, Some(&shown));
        }
        Err(x) => {
            set(e, id, "failed", None, None, Some(&x));
            timeline::record_with_link(e, pid, Actor::Automation, &format!("Couldn't start an agent for {}: {x}", req.title), None, Some(&format!("job:{id}")));
        }
    }
}

fn set(e: &Engine, id: &str, status: &str, thread: Option<&str>, link: Option<&str>, error: Option<&str>) {
    let _ = e.store.with(|c| {
        c.execute(
            "UPDATE agent_jobs SET status=?, thread=COALESCE(?,thread), link=COALESCE(?,link), error=?, updated_at=? WHERE id=?",
            rusqlite::params![status, thread, link, error, crate::store::now(), id],
        )
    });
    e.bump();
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Value> {
    Ok(json!({
        "id": r.get::<_, String>(0)?,
        "projectId": r.get::<_, Option<String>>(1)?,
        "kind": r.get::<_, String>(2)?,
        "tool": r.get::<_, Option<String>>(3)?,
        "model": r.get::<_, Option<String>>(4)?,
        "effort": r.get::<_, Option<String>>(5)?,
        "title": r.get::<_, String>(6)?,
        "brief": r.get::<_, String>(7)?,
        "status": r.get::<_, String>(8)?,
        "thread": r.get::<_, Option<String>>(9)?,
        "link": r.get::<_, Option<String>>(10)?,
        "worktree": r.get::<_, Option<String>>(11)?,
        "branch": r.get::<_, Option<String>>(12)?,
        "package": r.get::<_, Option<String>>(13)?,
        "source": r.get::<_, String>(14)?,
        "error": r.get::<_, Option<String>>(15)?,
        "createdAt": r.get::<_, i64>(16)?,
        "updatedAt": r.get::<_, i64>(17)?,
        "followedUp": r.get::<_, Option<i64>>(18)?.is_some(),
    }))
}

const COLS: &str = "id,project_id,kind,tool,model,effort,title,brief,status,thread,link,worktree,branch,package,source,error,created_at,updated_at,followed_up_at";

pub fn get(e: &Engine, id: &str) -> Option<Value> {
    use rusqlite::OptionalExtension;
    e.store.with(|c| c.query_row(&format!("SELECT {COLS} FROM agent_jobs WHERE id=?"), [id], row).optional()).ok().flatten()
}

/// Jobs, newest first; of one project, and/or in one status.
pub fn list(e: &Engine, project: Option<&str>, status: Option<&str>, limit: usize) -> Vec<Value> {
    e.store
        .with(|c| {
            let mut st = c.prepare(&format!("SELECT {COLS} FROM agent_jobs WHERE (?1 IS NULL OR project_id=?1) AND (?2 IS NULL OR status=?2) ORDER BY created_at DESC, rowid DESC LIMIT ?3"))?;
            st.query_map(rusqlite::params![project, status, limit as i64], row)?.collect()
        })
        .unwrap_or_default()
}

/// The newest job of a package's setup since `since` (ms): the agent on it, for the setup card.
pub fn latest_for_package(e: &Engine, package: &str, since: i64) -> Option<Value> {
    use rusqlite::OptionalExtension;
    e.store
        .with(|c| c.query_row(&format!("SELECT {COLS} FROM agent_jobs WHERE package=? AND created_at>=? ORDER BY created_at DESC, rowid DESC LIMIT 1"), rusqlite::params![package, since], row).optional())
        .ok()
        .flatten()
}

/// Marks a finished job as followed up (automation ran its checks).
pub fn mark_followed_up(e: &Engine, id: &str) {
    let _ = e.store.with(|c| c.execute("UPDATE agent_jobs SET followed_up_at=? WHERE id=?", rusqlite::params![crate::store::now(), id]));
}

/// Stops a job (the person's).
pub fn cancel(e: &Engine, id: &str) -> Result<Value, String> {
    let j = get(e, id).ok_or_else(|| format!("no job {id}"))?;
    if let (Some(t), Some(th)) = (j["tool"].as_str().and_then(Tool::parse), j["thread"].as_str()) {
        launch::launcher(e).cancel(e, t, th);
    }
    set(e, id, "cancelled", None, None, None);
    timeline::record(e, j["projectId"].as_str(), Actor::of_caller(), &format!("Stopped the agent job: {}", j["title"].as_str().unwrap_or("")), None);
    get(e, id).ok_or_else(|| "gone".into())
}

/// Starts a queued, manual or failed job now (the person's "Start" / "Try again"), within the limit. `pick`: the tool
/// the person picked ("Start in T3 Code"); None: the job's own, else the workflow settings'.
pub fn start(e: &Engine, id: &str, pick: Option<Tool>) -> Result<Value, String> {
    let j = get(e, id).ok_or_else(|| format!("no job {id}"))?;
    if ACTIVE.contains(&j["status"].as_str().unwrap_or("")) {
        return Ok(j);
    }
    let project = j["projectId"].as_str().and_then(|p| e.project(p).ok());
    let s = settings(e, project.as_ref());
    let kind = j["kind"].as_str().and_then(JobKind::parse).unwrap_or(JobKind::Setup);
    let had = j["tool"].as_str().and_then(Tool::parse);
    let tool = pick.or(had).or(route_of(&s, kind).0).ok_or("No agent tool is chosen: pick one in Settings > Agents.")?;
    if active_count(e, j["projectId"].as_str()) >= max_agents(&s) {
        return Err(format!("This project already has {} agent(s) running, its limit.", max_agents(&s)));
    }
    // Another tool than the one the model was chosen for: its own default model.
    let model = if had == Some(tool) || (had.is_none() && route_of(&s, kind).0 == Some(tool)) { j["model"].as_str().map(String::from).or(route_of(&s, kind).1) } else { None };
    let _ = e.store.with(|c| c.execute("UPDATE agent_jobs SET tool=?, model=?, status='starting', error=NULL, updated_at=? WHERE id=?", rusqlite::params![tool.id(), model, crate::store::now(), id]));
    dispatch(e, id);
    get(e, id).ok_or_else(|| "gone".into())
}

/// One round: follow every running thread, then start queued jobs where a slot is free.
pub fn tick(e: &Engine) {
    let l = launch::launcher(e);
    for j in list(e, None, None, 200).into_iter().filter(|j| ACTIVE[1..].contains(&j["status"].as_str().unwrap_or(""))) {
        let (Some(tool), Some(th)) = (j["tool"].as_str().and_then(Tool::parse), j["thread"].as_str()) else { continue };
        let Some(st) = l.status(e, tool, th) else { continue };
        if st.word() != j["status"].as_str().unwrap_or("") {
            let id = j["id"].as_str().unwrap_or("");
            set(e, id, st.word(), None, None, None);
            if matches!(st, RunState::Done | RunState::Failed | RunState::Waiting) {
                let what = match st {
                    RunState::Done => format!("Finished: {}", j["title"].as_str().unwrap_or("")),
                    RunState::Failed => format!("Stopped with an error: {}", j["title"].as_str().unwrap_or("")),
                    _ => format!("Waiting for your answer: {}", j["title"].as_str().unwrap_or("")),
                };
                let link = j["link"].as_str().or(j["thread"].as_str());
                timeline::record_with_link(e, j["projectId"].as_str(), Actor::Agent(tool.label().into()), &what, None, link);
                // A package's setup thread that ended: check the package now rather than wait for the person to
                // press "Check again" (the agent may have left everything right but not said `done`).
                if !matches!(st, RunState::Waiting)
                    && let Some(p) = j["package"].as_str().and_then(crate::packages::get)
                    && crate::packages::installed(e, p.name())
                {
                    let project = j["projectId"].as_str().and_then(|x| e.project(x).ok());
                    let _ = crate::packages::check(e, p, project.as_ref());
                }
            }
        }
    }
    for j in list(e, None, Some("queued"), 200).into_iter().rev() {
        let project = j["projectId"].as_str().and_then(|p| e.project(p).ok());
        if active_count(e, j["projectId"].as_str()) < max_agents(&settings(e, project.as_ref())) {
            let id = j["id"].as_str().unwrap_or("").to_string();
            let _ = e.store.with(|c| c.execute("UPDATE agent_jobs SET status='starting', updated_at=? WHERE id=?", rusqlite::params![crate::store::now(), id]));
            dispatch(e, &id);
        }
    }
}

/// The approval card for MCP `agent_job` (an agent asking Forge to start another agent).
pub fn gate(e: &Engine, a: &Value) -> crate::authority::ToolGate {
    use crate::authority::ToolGate;
    let arg = |k: &str| a.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    let Some(kind) = arg("kind").and_then(JobKind::parse) else {
        return ToolGate::Refuse(format!("`kind` is one of {}", KINDS.join(", ")));
    };
    let project = match arg("projectId").map(|p| e.project(p)) {
        Some(Ok(p)) => Some(p),
        Some(Err(x)) => return ToolGate::Refuse(x),
        None => None,
    };
    let s = settings(e, project.as_ref());
    let tool = route_of(&s, kind).0;
    let where_ = project.as_ref().map(|p| p.name.clone()).unwrap_or_else(|| "Forge".into());
    let mut sp = crate::approvals::Spec::new("agent", &format!("start {} to {} in {where_}", tool.map(|t| t.label()).unwrap_or("an agent"), kind.label()));
    sp.project = project.as_ref().map(|p| p.id.clone());
    sp.target = kind.id().to_string();
    if let Some(t) = arg("title") {
        sp.lines.push(t.to_string());
    }
    if let Some(b) = arg("brief") {
        sp.lines.push(b.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(160).collect());
    }
    if kind.own_worktree() {
        sp.lines.push("It works on its own branch; you merge it.".into());
    }
    ToolGate::Ask(Box::new(sp))
}
