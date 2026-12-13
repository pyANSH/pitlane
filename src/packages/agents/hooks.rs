//! Hook points for other packages' APIs that `agents` and `automation` use but do not own: checkpoints (undo),
//! crash reports (core health) and worktrees. Each is a small trait that answers per engine: the real package when it
//! is installed there (`checkpoints::checkpoint_before` / `go_back`, `health::crash_reports`, `worktrees::core::check`
//! / `mark_ready` / `new`), else a fallback that works without it.

use crate::engine::Engine;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

/// Checkpoints (PLAN-v5 §1.1): one taken before an automatic change, restored by "Undo" on the timeline.
pub trait Checkpoints: Send + Sync {
    /// Takes a checkpoint of a project before a change; its id (kept on the timeline).
    fn take(&self, e: &Engine, project: &str, why: &str) -> Result<String, String>;
    /// Goes back to a checkpoint.
    fn restore(&self, e: &Engine, project: Option<&str>, id: &str) -> Result<Value, String>;
}

/// Crash reports (PLAN-v5 §7): what a crash_fix agent gets. Never an env value.
pub trait CrashReports: Send + Sync {
    fn report(&self, e: &Engine, project: &str, service: &str) -> Value;
}

/// Worktrees (PLAN-v5 §3): what happens when an agent finished in its own worktree / branch.
pub trait Worktrees: Send + Sync {
    /// Runs the worktree's checks; Ok(true) when they pass (or there are none).
    fn run_checks(&self, e: &Engine, project: &str, branch: &str) -> Result<bool, String>;
    /// Marks it ready to merge (the person merges; agents never merge into a base branch).
    fn mark_ready(&self, e: &Engine, project: &str, branch: &str) -> Result<(), String>;
    /// Makes an agent job's own worktree: branch `branch` from `base` (None: the environment's base), owned by
    /// `owner` (the job's thread). Ok(None) when there is no worktrees package (the brief then asks for a branch).
    fn create(&self, e: &Engine, project: &str, branch: &str, base: Option<&str>, owner: &str) -> Result<Option<Made>, String>;
    /// A worktree an agent tool made itself (T3 Code) is Forge's now: adopted at once, `owner` (its thread) filled in.
    fn claim(&self, e: &Engine, project: &str, branch: &str, owner: &str);
}

/// A worktree Forge made for an agent job.
#[derive(Clone, Debug, PartialEq)]
pub struct Made {
    pub id: String,
    /// The project's folder inside the worktree (where the agent starts).
    pub folder: PathBuf,
    pub base: String,
    /// Its instance: a Forge project with its own ports and database.
    pub instance: Option<String>,
}

/// The checkpoints package when installed; without it nothing is taken (the step is recorded without an undo).
struct PackageCheckpoints;
impl Checkpoints for PackageCheckpoints {
    fn take(&self, e: &Engine, project: &str, why: &str) -> Result<String, String> {
        if !crate::packages::installed(e, "checkpoints") {
            return Err("checkpoints are not installed".into());
        }
        let cp = crate::packages::checkpoints::checkpoint_before(e, project, why)?.ok_or("checkpoints are off for this project")?;
        cp["id"].as_str().map(String::from).ok_or_else(|| "the checkpoint has no id".into())
    }
    fn restore(&self, e: &Engine, project: Option<&str>, id: &str) -> Result<Value, String> {
        if !crate::packages::installed(e, "checkpoints") {
            return Err("Install the Checkpoints package to go back to a checkpoint.".into());
        }
        let point = crate::packages::checkpoints::point(e, id).ok_or_else(|| format!("no checkpoint {id}"))?;
        if project.is_some_and(|p| p != point.project) {
            return Err(format!("checkpoint {id} is not of this project"));
        }
        let p = e.project(&point.project)?;
        crate::packages::checkpoints::go_back(e, &p, id)
    }
}

/// Core health's crash report for the service (log tail, commits, env names; redacted) when it left one, with
/// `diagnose` (state, exit code, recent errors, redacted) either way.
struct HealthReport;
impl CrashReports for HealthReport {
    fn report(&self, e: &Engine, project: &str, service: &str) -> Value {
        let d = crate::authority::with_caller(crate::authority::Caller::agent(), || crate::mcp::call(e, "diagnose", &json!({"projectId": project, "service": service})));
        let report = crate::health::crash_reports(e, Some(project), 20).into_iter().find(|r| r["service"] == service);
        json!({"project": project, "service": service, "report": report, "diagnose": d.unwrap_or_else(|x| json!({"error": x}))})
    }
}

/// The worktrees package when installed (its checks, its "ready" mark); without it no checks run and "ready" is a
/// timeline line only.
struct PackageWorktrees;
impl PackageWorktrees {
    fn item(e: &Engine, project: &str, branch: &str) -> Option<crate::packages::worktrees::core::Item> {
        if !crate::packages::installed(e, "worktrees") {
            return None;
        }
        crate::packages::worktrees::core::items(e, Some(project)).into_iter().find(|i| i.branch.as_deref() == Some(branch) && i.merged_at.is_none())
    }
}
impl Worktrees for PackageWorktrees {
    fn run_checks(&self, e: &Engine, project: &str, branch: &str) -> Result<bool, String> {
        let Some(it) = Self::item(e, project, branch) else { return Ok(true) };
        let v = crate::packages::worktrees::core::check(e, &it.id, true, false)?;
        Ok(matches!(v["check"]["state"].as_str(), Some("passed" | "no-checks")))
    }
    fn mark_ready(&self, e: &Engine, project: &str, branch: &str) -> Result<(), String> {
        match Self::item(e, project, branch) {
            Some(it) => crate::packages::worktrees::core::mark_ready(e, &it.id),
            None => Ok(()),
        }
    }
    fn create(&self, e: &Engine, project: &str, branch: &str, base: Option<&str>, owner: &str) -> Result<Option<Made>, String> {
        use crate::packages::worktrees::core;
        if !crate::packages::installed(e, "worktrees") {
            return Ok(None);
        }
        let o = core::NewOpts { env: "dev".into(), owner: owner.into(), owner_kind: "thread".into(), base: base.map(String::from) };
        let v = core::new(e, project, branch, o)?;
        let path = PathBuf::from(v["path"].as_str().unwrap_or_default());
        let rel = crate::instances::repo_of(&e.project(project)?).map(|x| x.1).unwrap_or_else(|_| ".".into());
        Ok(Some(Made {
            id: v["id"].as_str().unwrap_or_default().to_string(),
            folder: if rel == "." { path } else { path.join(rel) },
            base: v["base"].as_str().unwrap_or_default().to_string(),
            instance: v["instance"].as_str().map(String::from),
        }))
    }
    fn claim(&self, e: &Engine, project: &str, branch: &str, owner: &str) {
        if crate::packages::installed(e, "worktrees") {
            crate::packages::worktrees::core::scan(e);
            crate::packages::worktrees::core::claim(e, project, branch, owner, "thread");
        }
    }
}

pub fn checkpoints() -> Arc<dyn Checkpoints> {
    Arc::new(PackageCheckpoints)
}
pub fn crash_reports() -> Arc<dyn CrashReports> {
    Arc::new(HealthReport)
}
pub fn worktrees() -> Arc<dyn Worktrees> {
    Arc::new(PackageWorktrees)
}
