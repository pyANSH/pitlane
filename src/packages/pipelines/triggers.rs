//! What starts a pipeline on its own: `push` (the HEAD of the project's branch moved), `worktree` (it has more git
//! worktrees than before) and `schedule` (once a day at "HH:MM", local time). `manual` is the window's Run button
//! and the `pipeline_run` tool. One background thread looks every [`EVERY`] while the package is installed.

use super::file;
use crate::engine::Engine;
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

pub const EVERY: Duration = Duration::from_secs(30);

/// What the loop remembers per project.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct Seen {
    pub head: Option<String>,
    pub worktrees: Option<usize>,
    /// pipeline name -> the local day (days since 1970) it last ran on its schedule.
    pub scheduled: HashMap<String, i64>,
}

/// The HEAD moved since the last look (the first look only remembers it).
pub fn head_moved(last: Option<&str>, now: &str) -> bool {
    last.is_some_and(|l| l != now && !now.is_empty())
}

/// More worktrees than at the last look (the first look only remembers the count).
pub fn worktrees_grew(last: Option<usize>, now: usize) -> bool {
    last.is_some_and(|l| now > l)
}

/// A schedule at `at` (minutes after midnight) is due now (`now`, local minutes after midnight, on local day `day`):
/// at or up to an hour after its time, once a day.
pub fn schedule_due(at: u32, now: u32, day: i64, last_day: Option<i64>) -> bool {
    now >= at && now < at + 60 && last_day != Some(day)
}

/// Local time now: (days since 1970, minutes after midnight).
pub fn local_now() -> (i64, u32) {
    let secs = crate::store::now().div_euclid(1000) + utc_offset_secs();
    (secs.div_euclid(86_400), (secs.rem_euclid(86_400) / 60) as u32)
}

/// This computer's offset from UTC now (seconds, daylight saving included), on every system.
pub fn utc_offset_secs() -> i64 {
    crate::tz::local_now().offset
}

fn git(repo: &Path, args: &[&str]) -> Option<String> {
    let mut c = std::process::Command::new("git");
    c.arg("-C").arg(repo).args(args);
    let (code, out) = crate::supervisor::run_capture(&mut c, Duration::from_secs(10)).ok()?;
    (code == 0).then(|| out.trim().to_string())
}

/// The commit the project's branch is at now.
pub fn head(repo: &Path) -> Option<String> {
    git(repo, &["rev-parse", "HEAD"]).filter(|h| h.len() >= 7 && h.chars().all(|c| c.is_ascii_hexdigit()))
}

/// How many worktrees the repo has (the main one counts).
pub fn worktree_count(porcelain: &str) -> usize {
    porcelain.lines().filter(|l| l.starts_with("worktree ")).count()
}

/// One look at every project with a pipeline file: runs what is due. Returns (project, pipeline, trigger) started.
pub fn tick(e: &Engine, seen: &mut HashMap<String, Seen>) -> Vec<(String, String, String)> {
    let mut started = vec![];
    let (day, minute) = local_now();
    for p in e.store.projects() {
        let repo = Path::new(&p.path);
        let Ok(Some((_, f))) = file::read(repo) else { continue };
        let want = |t: &str| f.pipelines.iter().any(|pl| pl.triggers.iter().any(|x| x == t));
        let s = seen.entry(p.id.clone()).or_default();
        let mut fire: Vec<(String, &str)> = vec![];
        if want("push")
            && let Some(h) = head(repo)
        {
            if head_moved(s.head.as_deref(), &h) {
                fire.extend(f.pipelines.iter().filter(|pl| pl.triggers.iter().any(|t| t == "push")).map(|pl| (pl.name.clone(), "push")));
            }
            s.head = Some(h);
        }
        if want("worktree")
            && let Some(out) = git(repo, &["worktree", "list", "--porcelain"])
        {
            let n = worktree_count(&out);
            if worktrees_grew(s.worktrees, n) {
                fire.extend(f.pipelines.iter().filter(|pl| pl.triggers.iter().any(|t| t == "worktree")).map(|pl| (pl.name.clone(), "worktree")));
            }
            s.worktrees = Some(n);
        }
        for pl in f.pipelines.iter().filter(|pl| pl.triggers.iter().any(|t| t == "schedule")) {
            let Some(at) = pl.schedule.as_deref().and_then(file::parse_hhmm) else { continue };
            if schedule_due(at, minute, day, s.scheduled.get(&pl.name).copied()) {
                s.scheduled.insert(pl.name.clone(), day);
                fire.push((pl.name.clone(), "schedule"));
            }
        }
        // One run at a time per project: the first due pipeline runs, the rest wait for their next trigger.
        if let Some((name, trigger)) = fire.into_iter().next()
            && let Some(pl) = f.get(&name)
        {
            match super::run::start(e, &p, pl, trigger) {
                Ok(_) => started.push((p.id.clone(), name, trigger.to_string())),
                Err(x) => {
                    e.store.add_event("pipeline.skipped", Some(&p.id), Some(&format!("pipeline:{name}")), &format!("Pipeline {name} not started on {trigger}: {x}"));
                }
            }
        }
    }
    started
}

/// The background loop: ends when the package is uninstalled (`job` cancelled).
pub fn spawn(e: &Engine, job: crate::packages::Job) {
    let e = e.clone();
    std::thread::spawn(move || {
        let mut seen: HashMap<String, Seen> = HashMap::new();
        while job.alive() {
            tick(&e, &mut seen);
            if !job.sleep(EVERY) {
                return;
            }
        }
    });
}
