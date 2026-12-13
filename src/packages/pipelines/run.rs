//! Running a pipeline: its steps in order, each through a [`StepRunner`], recorded in `pipeline_runs` /
//! `pipeline_steps`, its output in `<data>/pipelines/<project>/<run>.log`. The first failed step stops the run
//! unless it says `continue_on_error`.
//!
//! Steps that belong to other packages go through small provider functions (below) that call that package; while
//! it is not installed the step is **skipped** with a sentence, never failed:
//!
//! | step | provider | package |
//! | --- | --- | --- |
//! | scan, security | [`security_scan`] | `security` |
//! | qa-agent | [`qa_review`] | `agents` |
//! | checkpoint | [`checkpoint`] | `checkpoints` |
//! | merge | [`merge`] | `worktrees` |
//! | deploy | `ext::deploys::pipeline::start` | `deploy` (fails with a sentence when not installed) |

use super::file::{self, Pipeline, Step};
use crate::engine::Engine;
use crate::store::Project;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

/// How a step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Failed,
    Skipped,
}

impl Outcome {
    pub fn word(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::Failed => "failed",
            Outcome::Skipped => "skipped",
        }
    }
}

/// What a step did: how it ended and one short line about it (its full output is in the run's log).
#[derive(Clone, Debug, PartialEq)]
pub struct StepResult {
    pub outcome: Outcome,
    pub summary: String,
}

impl StepResult {
    pub fn ok(s: impl Into<String>) -> Self {
        StepResult { outcome: Outcome::Ok, summary: s.into() }
    }
    pub fn failed(s: impl Into<String>) -> Self {
        StepResult { outcome: Outcome::Failed, summary: s.into() }
    }
    pub fn skipped(s: impl Into<String>) -> Self {
        StepResult { outcome: Outcome::Skipped, summary: s.into() }
    }
}

/// Where a step runs. The real one ([`ProjectRunner`]) runs commands in the project's container or on this computer;
/// tests use a fake.
pub trait StepRunner: Send + Sync {
    /// Runs one step; writes what it prints to `log`.
    fn run(&self, e: &Engine, p: &Project, step: &Step, log: &mut dyn Write) -> StepResult;
}

// the run ---------------------------------------------------------------------------------------------------------------

pub fn log_path(e: &Engine, project: &str, run: &str) -> PathBuf {
    e.data.join("pipelines").join(crate::store::slug(project)).join(format!("{}.log", crate::store::slug(run)))
}

/// A new run row (`queued`) with one `pending` step row per step. Returns its id.
pub fn create(e: &Engine, p: &Project, pl: &Pipeline, trigger: &str) -> Result<String, String> {
    let id = format!("run-{}-{}", crate::store::now(), crate::vault::hex(&crate::vault::random_bytes::<3>()));
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO pipeline_runs(id, project_id, pipeline, trigger, status, started_at) VALUES(?, ?, ?, ?, 'queued', ?)",
                rusqlite::params![id, p.id, pl.name, trigger, crate::store::now()],
            )?;
            for (i, s) in pl.steps.iter().enumerate() {
                c.execute("INSERT INTO pipeline_steps(run_id, idx, kind, status) VALUES(?, ?, ?, 'pending')", rusqlite::params![id, i as i64, s.kind])?;
            }
            Ok(())
        })
        .map_err(|x| x.to_string())?;
    Ok(id)
}

/// Whether a run of this project is queued or running now (one at a time per project).
pub fn busy(e: &Engine, project: &str) -> Option<String> {
    e.store.with(|c| c.query_row("SELECT id FROM pipeline_runs WHERE project_id=? AND status IN ('queued','running') LIMIT 1", [project], |r| r.get::<_, String>(0))).ok()
}

/// Runs the steps of `run` now, in this thread. Returns the run's final status (`ok` | `failed`).
pub fn execute(e: &Engine, p: &Project, pl: &Pipeline, run: &str, runner: &dyn StepRunner) -> String {
    let path = log_path(e, &p.id, run);
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let file: Box<dyn Write> = match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(f) => Box::new(f),
        Err(_) => Box::new(std::io::sink()),
    };
    // What is stored is redacted as it is written: no vault value (the ones commands get included) reaches the file.
    let mut log = Redacting::new(file, crate::redact::known_secrets(e));
    set_run(e, run, "running", None);
    let _ = writeln!(log, "== Forge pipeline `{}` on {} ({} steps)", pl.name, p.name, pl.steps.len());
    let mut failed: Option<String> = None;
    for (i, s) in pl.steps.iter().enumerate() {
        if failed.is_some() {
            set_step(e, run, i, "cancelled", None, None, "not run: an earlier step failed");
            continue;
        }
        let started = crate::store::now();
        set_step(e, run, i, "running", Some(started), None, "");
        let _ = writeln!(log, "\n== step {} · {}", i + 1, s.kind);
        let r = runner.run(e, p, s, &mut log);
        log.finish();
        let _ = writeln!(log, "== {} · {}", r.outcome.word(), r.summary);
        set_step(e, run, i, r.outcome.word(), Some(started), Some(crate::store::now()), &r.summary);
        if r.outcome == Outcome::Failed && !s.continue_on_error {
            failed = Some(format!("step {} ({}) failed: {}", i + 1, s.kind, r.summary));
        }
    }
    let status = if failed.is_some() { "failed" } else { "ok" };
    set_run(e, run, status, failed.as_deref());
    let _ = writeln!(log, "\n== pipeline {status}");
    log.finish();
    e.store.add_event(
        if status == "ok" { "pipeline.ok" } else { "pipeline.failed" },
        Some(&p.id),
        Some(&format!("pipeline:{}", pl.name)),
        &match &failed {
            None => format!("Pipeline {} passed", pl.name),
            Some(f) => format!("Pipeline {}: {f}", pl.name),
        },
    );
    prune(e, &p.id);
    e.bump();
    status.into()
}

/// Starts a run in the background (the real runner). Refused while another run of the project is going.
pub fn start(e: &Engine, p: &Project, pl: &Pipeline, trigger: &str) -> Result<String, String> {
    if let Some(r) = busy(e, &p.id) {
        return Err(format!("a pipeline of {} is running now ({r}); wait for it to finish", p.name));
    }
    let id = create(e, p, pl, trigger)?;
    e.bump();
    let (e2, p2, pl2, id2) = (e.clone(), p.clone(), pl.clone(), id.clone());
    std::thread::spawn(move || {
        execute(&e2, &p2, &pl2, &id2, &ProjectRunner);
    });
    Ok(id)
}

/// Runs left over from an engine that stopped mid-run: marked cancelled.
pub fn recover(e: &Engine) {
    let _ = e.store.with(|c| {
        c.execute("UPDATE pipeline_steps SET status='cancelled' WHERE status IN ('pending','running') AND run_id IN (SELECT id FROM pipeline_runs WHERE status IN ('queued','running'))", [])?;
        c.execute("UPDATE pipeline_runs SET status='cancelled', error='Forge stopped during the run', finished_at=? WHERE status IN ('queued','running')", [crate::store::now()])
    });
}

fn set_run(e: &Engine, run: &str, status: &str, error: Option<&str>) {
    let done = matches!(status, "ok" | "failed" | "cancelled").then(crate::store::now);
    let _ = e.store.with(|c| c.execute("UPDATE pipeline_runs SET status=?, error=?, finished_at=? WHERE id=?", rusqlite::params![status, error, done, run]));
    e.bump();
}

fn set_step(e: &Engine, run: &str, idx: usize, status: &str, started: Option<i64>, finished: Option<i64>, summary: &str) {
    let summary = crate::logs::clip(summary, 300).into_owned();
    let _ = e.store.with(|c| {
        c.execute(
            "UPDATE pipeline_steps SET status=?, started_at=COALESCE(?, started_at), finished_at=?, summary=? WHERE run_id=? AND idx=?",
            rusqlite::params![status, started, finished, summary, run, idx as i64],
        )
    });
}

/// Keeps the newest `KEEP` runs of a project (rows and logs).
const KEEP: i64 = 50;

fn prune(e: &Engine, project: &str) {
    let old: Vec<String> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT id FROM pipeline_runs WHERE project_id=? ORDER BY started_at DESC LIMIT -1 OFFSET ?")?;
            st.query_map(rusqlite::params![project, KEEP], |r| r.get(0))?.collect()
        })
        .unwrap_or_default();
    for id in old {
        let _ = e.store.with(|c| {
            c.execute("DELETE FROM pipeline_steps WHERE run_id=?", [&id])?;
            c.execute("DELETE FROM pipeline_runs WHERE id=?", [&id])
        });
        let _ = std::fs::remove_file(log_path(e, project, &id));
    }
}

// history ----------------------------------------------------------------------------------------------------------------

/// A project's runs, newest first, each with its steps.
pub fn history(e: &Engine, project: &str, limit: usize) -> Vec<Value> {
    let runs: Vec<Value> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT id, pipeline, trigger, status, started_at, finished_at, error FROM pipeline_runs WHERE project_id=? ORDER BY started_at DESC, id DESC LIMIT ?")?;
            st.query_map(rusqlite::params![project, limit as i64], |r| {
                Ok(json!({"id": r.get::<_, String>(0)?, "pipeline": r.get::<_, String>(1)?, "trigger": r.get::<_, String>(2)?, "status": r.get::<_, String>(3)?,
                    "startedAt": r.get::<_, i64>(4)?, "finishedAt": r.get::<_, Option<i64>>(5)?, "error": r.get::<_, Option<String>>(6)?}))
            })?
            .collect()
        })
        .unwrap_or_default();
    runs.into_iter()
        .map(|mut r| {
            r["steps"] = json!(steps(e, r["id"].as_str().unwrap_or("")));
            r
        })
        .collect()
}

pub fn steps(e: &Engine, run: &str) -> Vec<Value> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT idx, kind, status, started_at, finished_at, summary FROM pipeline_steps WHERE run_id=? ORDER BY idx")?;
            st.query_map([run], |r| {
                Ok(json!({"idx": r.get::<_, i64>(0)?, "kind": r.get::<_, String>(1)?, "status": r.get::<_, String>(2)?, "startedAt": r.get::<_, Option<i64>>(3)?,
                    "finishedAt": r.get::<_, Option<i64>>(4)?, "summary": r.get::<_, Option<String>>(5)?.unwrap_or_default()}))
            })?
            .collect()
        })
        .unwrap_or_default()
}

/// One run with its steps and the last `tail` lines of its log (redacted: no value of the vault, no token shape).
pub fn one(e: &Engine, project: &str, run: &str, tail: usize) -> Option<Value> {
    let mut v = history(e, project, KEEP as usize).into_iter().find(|r| r["id"] == run)?;
    let text = std::fs::read_to_string(log_path(e, project, run)).unwrap_or_default();
    let secrets = crate::redact::known_secrets(e);
    let lines: Vec<String> = text.lines().rev().take(tail).map(|l| crate::redact::redact(l, &secrets)).collect::<Vec<_>>().into_iter().rev().collect();
    v["log"] = json!(lines);
    Some(v)
}

// the real runner -------------------------------------------------------------------------------------------------------

/// A log writer that hides secrets before they are stored: whole lines go through `redact::redact` (vault values in
/// their usual forms, secret shapes), so a value split across two reads is still found. A line longer than 64 KB is
/// written in pieces; `finish` writes what is left (a last line without a newline).
pub struct Redacting<W: Write> {
    inner: W,
    secrets: Vec<(String, String)>,
    buf: Vec<u8>,
}

impl<W: Write> Redacting<W> {
    pub fn new(inner: W, secrets: Vec<(String, String)>) -> Self {
        Redacting { inner, secrets, buf: vec![] }
    }
    fn emit(&mut self, upto: usize) {
        let chunk: Vec<u8> = self.buf.drain(..upto).collect();
        let text = crate::redact::redact(&String::from_utf8_lossy(&chunk), &self.secrets);
        let _ = self.inner.write_all(text.as_bytes());
    }
    /// Writes the part line held back and flushes.
    pub fn finish(&mut self) {
        if !self.buf.is_empty() {
            let n = self.buf.len();
            self.emit(n);
        }
        let _ = self.inner.flush();
    }
}

impl<W: Write> Write for Redacting<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(data);
        if let Some(i) = self.buf.iter().rposition(|b| *b == b'\n') {
            self.emit(i + 1);
        } else if self.buf.len() > 64 * 1024 {
            let n = self.buf.len();
            self.emit(n);
        }
        Ok(data.len())
    }
    /// Only whole lines are written: a value cut at a read's end is held until its line is complete.
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write> Drop for Redacting<W> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Commands run in the project's container when one of its services runs in a container that is up (`docker exec`
/// in the repo mount), else in the project folder on this computer. They get the vault values of the step's
/// `environment` (default: the project's) in their process environment, read the way a service start reads them
/// (`envplus::layered_values`: group, then project layer, each environment's bases first), never in their command
/// line; the stored log is redacted (`Redacting`).
pub struct ProjectRunner;

impl StepRunner for ProjectRunner {
    fn run(&self, e: &Engine, p: &Project, step: &Step, log: &mut dyn Write) -> StepResult {
        let repo = Path::new(&p.path);
        let timeout = Duration::from_secs(step.timeout.unwrap_or(match step.kind.as_str() {
            "install" | "build" => 1800,
            _ => 900,
        }));
        match step.kind.as_str() {
            "install" | "test" | "build" => match file::command_for(repo, step) {
                Some(cmd) => run_command(e, p, step, &cmd, timeout, log),
                None => StepResult::skipped(format!("no {} command: Forge found nothing to run here (set `command:` on the step)", step.kind)),
            },
            "scan" | "security" if step.command.is_some() => run_command(e, p, step, step.command.as_deref().unwrap_or(""), timeout, log),
            "scan" | "security" => security_scan(e, p, &step.kind),
            "qa-agent" => qa_review(e, p),
            "checkpoint" => checkpoint(e, p),
            "merge" => merge(e, p),
            "deploy" => deploy(e, p, step, timeout, log),
            other => StepResult::failed(format!("unknown step kind {other}")),
        }
    }
}

/// The container a project's commands run in: one of its services set to the `container` runner whose container
/// is running. None: on this computer.
fn container_of(e: &Engine, p: &Project) -> Option<(String, String)> {
    let bin = crate::containers::engine()?;
    for s in e.store.services(Some(&p.id)) {
        if crate::ext::devtools::runner::runner_of(e, &s.id) != "container" {
            continue;
        }
        let name = crate::ext::devtools::runner::container_name(&p.id, &s.name);
        let up = std::process::Command::new(&bin).args(["inspect", "-f", "{{.State.Running}}", &name]).output().ok().is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "true");
        if up {
            return Some((bin, name));
        }
    }
    None
}

/// What a command step gets in its environment: the vault values of `step.environment` (default: the project's
/// run environment), read like a service start reads them, with FORGE_ENV / FORGE_ENV_SAFETY. A production
/// environment is refused: those values reach a process only from a start in the window.
pub fn step_env(e: &Engine, p: &Project, step: &Step) -> Result<(String, BTreeMap<String, String>), String> {
    let env = e.start_env(p, step.environment.as_deref());
    let safety = crate::ext::envplus::profiles::safety(e, &p.id, &env);
    if safety == crate::ext::envplus::profiles::Safety::Production {
        return Err(format!("environment {} is production: a pipeline command never gets its values (start it from the window)", e.env_label(p, &env)));
    }
    let mut vals = crate::ext::envplus::layered_values(e, p, "", &env)?;
    vals.insert("FORGE_ENV".into(), env.clone());
    vals.insert("FORGE_ENV_SAFETY".into(), safety.as_str().to_string());
    Ok((env, vals))
}

fn run_command(e: &Engine, p: &Project, step: &Step, cmd: &str, timeout: Duration, log: &mut dyn Write) -> StepResult {
    let repo = Path::new(&p.path);
    let (env, vals) = match step_env(e, p, step) {
        Ok(x) => x,
        Err(x) => return StepResult::failed(x),
    };
    let names = if vals.len() > 2 { format!(", {} vault values of {}", vals.len() - 2, e.env_label(p, &env)) } else { String::new() };
    let use_container = super::runner_setting(e) == "container";
    let mut command = match use_container.then(|| container_of(e, p)).flatten() {
        Some((bin, name)) => {
            let _ = writeln!(log, "$ {cmd}   (in container {name}{names})");
            let mut c = std::process::Command::new(bin);
            c.args(["exec", "-w", crate::ext::devtools::runner::MOUNT]);
            // `-e NAME` alone: docker takes the value from its own environment, so it never shows in a command line.
            for k in vals.keys() {
                c.args(["-e", k]);
            }
            c.args([name.as_str(), "sh", "-c", cmd]);
            c
        }
        None => {
            let _ = writeln!(log, "$ {cmd}   (on this computer, in {}{names})", p.path);
            match crate::platform::shell_for(cmd, repo) {
                Ok(mut c) => {
                    c.current_dir(repo);
                    c
                }
                Err(x) => return StepResult::failed(x),
            }
        }
    };
    command.envs(&vals);
    match run_logged(command, timeout, log) {
        Ok(0) => StepResult::ok(format!("`{}` passed", short(cmd))),
        Ok(code) => StepResult::failed(format!("`{}` exited with {code}", short(cmd))),
        Err(x) => StepResult::failed(x),
    }
}

fn short(cmd: &str) -> String {
    crate::logs::clip(cmd, 80).into_owned()
}

/// Runs a command with its output going into the log as it prints; kills it after `timeout`.
pub fn run_logged(mut c: std::process::Command, timeout: Duration, log: &mut dyn Write) -> Result<i32, String> {
    let tmp = std::env::temp_dir().join(format!("forge-pipeline-{}.out", crate::vault::hex(&crate::vault::random_bytes::<6>())));
    let out = std::fs::File::create(&tmp).map_err(|x| x.to_string())?;
    let err = out.try_clone().map_err(|x| x.to_string())?;
    c.stdin(Stdio::null()).stdout(out).stderr(err);
    let mut child = c.spawn().map_err(|x| format!("could not start it: {x}"))?;
    let started = Instant::now();
    // The output file read as it grows: each read picks up where the last stopped.
    let mut reader = std::fs::File::open(&tmp).ok();
    let mut copy = |log: &mut dyn Write| {
        use std::io::Read;
        if let Some(r) = reader.as_mut() {
            let mut buf = vec![];
            if r.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                let _ = log.write_all(&buf);
                let _ = log.flush();
            }
        }
    };
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st.code().unwrap_or(-1)),
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(format!("stopped after {} s (the step's timeout)", timeout.as_secs()));
            }
            Ok(None) => {
                copy(log);
                std::thread::sleep(Duration::from_millis(250));
            }
            Err(x) => break Err(x.to_string()),
        }
    };
    copy(log);
    let _ = std::fs::remove_file(&tmp);
    code
}

// providers (other packages) -----------------------------------------------------------------------------------------

/// `scan` / `security`: the `security` package's gate on the project (secrets in files and Forge configs, committed
/// dotenv files; `scan` also the git history). Fails on findings at or above its `block_at`. Skipped while the
/// package is not installed.
pub fn security_scan(e: &Engine, p: &Project, kind: &str) -> StepResult {
    if !crate::packages::installed(e, "security") {
        return StepResult::skipped(format!("{kind}: the security package is not installed"));
    }
    match crate::packages::security::gate(e, &p.id, if kind == "scan" { "push" } else { "pipeline" }) {
        Ok(()) => StepResult::ok(format!("{kind}: nothing at or above the security package's block level")),
        Err(f) => StepResult::failed(format!("{kind}: {}", crate::packages::security::gate_words(&f))),
    }
}

/// The worktree (of the `worktrees` package) a project is: an instance made for a worktree.
fn worktree_of(e: &Engine, p: &Project) -> Option<crate::packages::worktrees::core::Item> {
    if !crate::packages::installed(e, "worktrees") {
        return None;
    }
    let parent = crate::instances::get(e, &p.id).map(|i| i.parent).unwrap_or_else(|| p.id.clone());
    crate::packages::worktrees::core::items(e, Some(&parent)).into_iter().find(|w| w.instance.as_deref() == Some(p.id.as_str()) && w.merged_at.is_none())
}

/// `qa-agent`: hands a QA review to an agent (a `qa` job of the `agents` package: T3 / Claude Code per its
/// workflow settings). Of the worktree when the run is one's, else of the project. Doesn't wait for the review.
pub fn qa_review(e: &Engine, p: &Project) -> StepResult {
    if !crate::packages::installed(e, "agents") {
        return StepResult::skipped("qa-agent: the agents package is not installed");
    }
    if let Some(w) = worktree_of(e, p) {
        return match crate::packages::worktrees::core::check(e, &w.id, false, true) {
            Ok(v) if v["handoff"]["job"].is_string() => StepResult::ok(format!("qa-agent: review of {} handed to an agent (job {})", w.branch.as_deref().unwrap_or(&w.id), v["handoff"]["job"].as_str().unwrap_or(""))),
            Ok(v) => StepResult::failed(format!("qa-agent: {}", v["handoff"]["error"].as_str().unwrap_or("the agent job wasn't made"))),
            Err(x) => StepResult::failed(format!("qa-agent: {x}")),
        };
    }
    use crate::packages::agents::{AgentJob, JobKind, request_agent};
    let brief = format!(
        "QA review of {} (a pipeline step).\n- [ ] Read the latest changes (git log, git diff of the last commits)\n- [ ] Run the project's tests\n- [ ] Start it with Forge (start, service_logs) and try what changed\n- [ ] Report what is wrong, or say it looks ready",
        p.name
    );
    let mut job = AgentJob::new(JobKind::Qa, Some(&p.id), &format!("QA review of {}", p.name), &brief);
    job.source = "pipelines".into();
    match request_agent(e, job) {
        Ok(j) => StepResult::ok(format!("qa-agent: handed to an agent (job {}, {})", j["id"].as_str().unwrap_or(""), j["status"].as_str().unwrap_or(""))),
        Err(x) => StepResult::failed(format!("qa-agent: {x}")),
    }
}

/// `checkpoint`: a checkpoint of the project (the `checkpoints` package).
pub fn checkpoint(e: &Engine, p: &Project) -> StepResult {
    if !crate::packages::installed(e, "checkpoints") {
        return StepResult::skipped("checkpoint: the checkpoints package is not installed");
    }
    match crate::packages::checkpoints::checkpoint_before(e, &p.id, "pipeline") {
        Ok(Some(cp)) => StepResult::ok(format!("checkpoint {} ({})", cp["id"].as_str().unwrap_or(""), cp["summary"].as_str().unwrap_or(""))),
        Ok(None) => StepResult::skipped("checkpoint: checkpoints are off for this project"),
        Err(x) => StepResult::failed(format!("checkpoint: {x}")),
    }
}

/// `merge`: merges the run's worktree into its base (the `worktrees` package, its `merge_mode`). The person approved
/// the run; a project that is not a worktree has nothing to merge (skipped).
pub fn merge(e: &Engine, p: &Project) -> StepResult {
    if !crate::packages::installed(e, "worktrees") {
        return StepResult::skipped("merge: the worktrees package is not installed");
    }
    let Some(w) = worktree_of(e, p) else { return StepResult::skipped("merge: this run is not of a worktree") };
    use crate::packages::worktrees::core as wt;
    let mode = wt::settings(e, e.store.project(&w.project).as_ref()).merge_mode;
    match wt::merge(e, std::slice::from_ref(&w.id), &wt::MergeOpts { mode, hand_conflicts: true, cleanup: false }) {
        Ok(v) if v["error"].is_null() => StepResult::ok(format!("merged {} into {}", w.branch.as_deref().unwrap_or(&w.id), w.base.as_deref().unwrap_or("its base"))),
        Ok(v) => StepResult::failed(format!("merge: {}", v["error"].as_str().unwrap_or("stopped"))),
        Err(x) => StepResult::failed(format!("merge: {x}")),
    }
}

/// `deploy`: a deploy through the `deploy` package, followed until it is healthy, failed or rolled back.
fn deploy(e: &Engine, p: &Project, step: &Step, timeout: Duration, log: &mut dyn Write) -> StepResult {
    if !crate::packages::installed(e, "deploy") {
        return StepResult::failed("deploy: the deploy package is not installed (Settings > Packages)");
    }
    let target = step.target.clone().or_else(|| crate::ext::deploys::with_default_target(e, &p.id, &json!({}))["target"].as_str().map(String::from));
    let Some(target) = target else {
        return StepResult::failed("deploy: no target (set `target:` on the step, or a default target on the project's Deploy tab)");
    };
    let i = crate::ext::deploys::pipeline::StartInput { target: target.clone(), service: None, platform: None, health_path: None, who: "pipeline".into() };
    let d = match crate::ext::deploys::pipeline::start(e, &p.id, i) {
        Ok(d) => d,
        Err(x) => return StepResult::failed(format!("deploy: {x}")),
    };
    let _ = writeln!(log, "deploy {} to {target} started", d.id);
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(2));
        let Some(now) = crate::ext::deploys::db::get(e, &d.id) else { return StepResult::failed("deploy: its record is gone") };
        match now.status.as_str() {
            "healthy" => return StepResult::ok(format!("deployed to {target}")),
            "failed" | "rolled-back" | "cancelled" => return StepResult::failed(format!("deploy {}: {}", now.status, now.error.unwrap_or_default())),
            _ if started.elapsed() > timeout => return StepResult::failed("deploy: still going after the step's timeout (it goes on; see the Deploy tab)"),
            _ => {}
        }
    }
}

/// Runs to show on the phone and in the daily digest: every project's runs that finished since `since_ms`.
pub fn recent(e: &Engine, since_ms: i64) -> Vec<Value> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT r.project_id, COALESCE(p.name, r.project_id), r.pipeline, r.status, r.finished_at, r.error FROM pipeline_runs r LEFT JOIN projects p ON p.id = r.project_id WHERE r.finished_at >= ? ORDER BY r.finished_at DESC LIMIT 200")?;
            st.query_map([since_ms], |r| {
                Ok(json!({"project": r.get::<_, String>(0)?, "projectName": r.get::<_, String>(1)?, "pipeline": r.get::<_, String>(2)?, "status": r.get::<_, String>(3)?, "finishedAt": r.get::<_, Option<i64>>(4)?, "error": r.get::<_, Option<String>>(5)?}))
            })?
            .collect()
        })
        .unwrap_or_default()
}

/// The steps of a pipeline as the approval card and the window list them.
pub fn step_lines(pl: &Pipeline) -> Vec<String> {
    pl.steps
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let mut l = format!("{}. {}", i + 1, s.kind);
            if let Some(c) = &s.command {
                l.push_str(&format!(": {}", short(c)));
            }
            if let Some(t) = &s.target {
                l.push_str(&format!(" to {t}"));
            }
            if s.continue_on_error {
                l.push_str(" (keeps going if it fails)");
            }
            l
        })
        .collect()
}
