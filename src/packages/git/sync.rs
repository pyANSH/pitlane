//! Sync per project (PLAN-v5 §2.3): the repos of a project with every branch's ahead / behind its upstream, fetch
//! (also on a timer, `background`), pull (fast-forward only unless the person picks rebase or merge), push (never
//! forced), publish a local repo to GitHub, GitLab or Bitbucket, and pull / merge requests with their checks.
//!
//! Every git Forge runs here gets `safe_git_args` (no hooks, fsmonitor or programs named by the repo's config) and an
//! SSH that never prompts.

use super::accounts::{self, Account};
use super::hosts::{HostKind, Http, NewPr};
use crate::engine::Engine;
use crate::ext::git::rules::{self, Profile};
use crate::ext::git::{self as xg, Out};
use crate::store::Project;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS git_fetches (
  project_id TEXT NOT NULL,
  repo TEXT NOT NULL,
  fetched_at INTEGER NOT NULL,
  error TEXT,
  PRIMARY KEY(project_id, repo)
);
";

pub const PULL_MODES: &[&str] = &["ff-only", "rebase", "merge"];

fn lines(s: &str) -> Vec<String> {
    s.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()
}

fn norm(p: &str) -> String {
    let s = rules::slash(p).trim_end_matches('/').to_string();
    if crate::platform::OS == "linux" { s } else { s.to_lowercase() }
}

fn inside(root: &str, p: &str) -> bool {
    let (r, p) = (norm(root), norm(p));
    p == r || p.starts_with(&format!("{r}/"))
}

/// `f` over `items` on a few threads at once, in order. Each repo costs a handful of `git` runs (tens of ms, far
/// more on WSL or a slow disk): one after another, a hundred projects kept a Git page request open for 10-20 s.
pub(crate) fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    const THREADS: usize = 8;
    if items.len() < 2 {
        return items.iter().map(&f).collect();
    }
    let per = items.len().div_ceil(THREADS);
    std::thread::scope(|s| {
        let f = &f;
        let parts: Vec<_> = items.chunks(per).map(|c| s.spawn(move || c.iter().map(f).collect::<Vec<R>>())).collect();
        parts.into_iter().flat_map(|h| h.join().unwrap_or_else(|x| std::panic::resume_unwind(x))).collect()
    })
}

/// Every project with its repo roots, the projects looked at a few at a time.
pub fn all_repos(e: &Engine) -> Vec<(Project, Vec<String>)> {
    let projects = e.store.projects();
    let repos = par_map(&projects, |p| project_repos(e, p));
    projects.into_iter().zip(repos).collect()
}

/// The repo roots of a project's folder and its services' folders (a repo above the project doesn't count).
pub fn project_repos(e: &Engine, p: &Project) -> Vec<String> {
    let base = PathBuf::from(&p.path);
    let mut dirs = vec![base.clone()];
    for s in e.store.services(Some(&p.id)) {
        if !s.cwd.is_empty() && s.cwd != "." {
            dirs.push(base.join(&s.cwd));
        }
    }
    let mut out: Vec<String> = vec![];
    for d in dirs {
        if !d.exists() {
            continue;
        }
        if let Some(r) = xg::git(&d, &["rev-parse", "--show-toplevel"], 10).ok().filter(|o| o.ok()).map(|o| o.out.trim().to_string()).filter(|r| !r.is_empty() && inside(&p.path, r))
            && !out.iter().any(|x| norm(x) == norm(&r))
        {
            out.push(r);
        }
    }
    out
}

// state ---------------------------------------------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct BranchState {
    pub name: String,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    /// The upstream branch was deleted on the remote.
    pub gone: bool,
    pub current: bool,
    pub head: String,
    pub at: i64,
    pub subject: String,
}

/// `ahead 2, behind 1` / `gone` / `` -> (ahead, behind, gone).
pub fn parse_track(t: &str) -> (u32, u32, bool) {
    let t = t.trim().trim_matches(['[', ']']);
    if t == "gone" {
        return (0, 0, true);
    }
    let mut a = (0, 0, false);
    for part in t.split(',') {
        let w: Vec<&str> = part.split_whitespace().collect();
        if let [k, n] = w.as_slice() {
            let n = n.parse().unwrap_or(0);
            match *k {
                "ahead" => a.0 = n,
                "behind" => a.1 = n,
                _ => {}
            }
        }
    }
    a
}

pub const REF_FORMAT: &str = "%(refname:short)%1f%(upstream:short)%1f%(upstream:track,nobracket)%1f%(objectname:short)%1f%(committerdate:unix)%1f%(HEAD)%1f%(contents:subject)";

/// `git for-each-ref --format=REF_FORMAT refs/heads` -> branches, the current one first.
pub fn parse_refs(out: &str) -> Vec<BranchState> {
    let mut v: Vec<BranchState> = out
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\u{1f}').collect();
            if f.len() < 7 || f[0].is_empty() {
                return None;
            }
            let (ahead, behind, gone) = parse_track(f[2]);
            Some(BranchState {
                name: f[0].into(),
                upstream: Some(f[1].to_string()).filter(|s| !s.is_empty()),
                ahead,
                behind,
                gone,
                current: f[5].trim() == "*",
                head: f[3].into(),
                at: f[4].trim().parse::<i64>().unwrap_or(0) * 1000,
                subject: f[6].chars().take(120).collect(),
            })
        })
        .collect();
    v.sort_by(|a, b| b.current.cmp(&a.current).then(b.at.cmp(&a.at)));
    v
}

/// Where a remote lives: its host (known ones), `owner/name` and the web page.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RemoteInfo {
    pub name: String,
    pub url: String,
    pub host: String,
    /// github | gitlab | bitbucket, None for another host.
    pub kind: Option<String>,
    pub repo: String,
    pub web: String,
}

pub fn remote_info(name: &str, url: &str) -> Option<RemoteInfo> {
    let r = rules::parse_remote(url)?;
    let kind = HostKind::parse(&r.host);
    Some(RemoteInfo { name: name.into(), url: url.into(), web: format!("https://{}/{}", r.host, r.path), host: r.host, kind: kind.map(|k| k.id().to_string()), repo: r.path })
}

fn remotes_of(dir: &Path) -> Vec<(String, String)> {
    let o = xg::git(dir, &["remote", "-v"], 10).ok().filter(|o| o.ok()).map(|o| o.out).unwrap_or_default();
    let mut v: Vec<(String, String)> = vec![];
    for l in o.lines() {
        let w: Vec<&str> = l.split_whitespace().collect();
        if w.len() == 3 && w[2] == "(push)" && !v.iter().any(|(n, _)| n == w[0]) {
            v.push((w[0].to_string(), w[1].to_string()));
        }
    }
    v
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct RepoState {
    pub path: String,
    /// Relative to the project (`.` for its folder).
    pub rel: String,
    pub branch: Option<String>,
    pub head: String,
    pub dirty: usize,
    pub branches: Vec<BranchState>,
    pub remotes: Vec<RemoteInfo>,
    /// The worktrees of this repo (path, branch).
    pub worktrees: Vec<(String, String)>,
    pub fetched_at: Option<i64>,
    pub fetch_error: Option<String>,
    /// The commit hook's state here (installed, foreign, hooks-path, off).
    pub hook: String,
}

pub fn repo_state(e: &Engine, project: &Project, repo: &str) -> RepoState {
    let d = Path::new(repo);
    let g = |a: &[&str]| xg::git(d, a, 15).ok().filter(|o| o.ok()).map(|o| o.out).unwrap_or_default();
    let rel = {
        let (a, b) = (rules::slash(&project.path), rules::slash(repo));
        let r = b.get(a.trim_end_matches('/').len()..).unwrap_or("").trim_start_matches('/').to_string();
        if r.is_empty() { ".".to_string() } else { r }
    };
    let mut worktrees = vec![];
    let mut cur: Option<String> = None;
    for l in g(&["worktree", "list", "--porcelain"]).lines() {
        if let Some(p) = l.strip_prefix("worktree ") {
            cur = Some(p.to_string());
        } else if let (Some(b), Some(p)) = (l.strip_prefix("branch refs/heads/"), &cur) {
            worktrees.push((p.clone(), b.to_string()));
        }
    }
    let (fetched_at, fetch_error) = e
        .store
        .with(|c| c.query_row("SELECT fetched_at, error FROM git_fetches WHERE project_id=? AND repo=?", rusqlite::params![project.id, repo], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))))
        .map(|(a, b)| (Some(a), b))
        .unwrap_or((None, None));
    RepoState {
        path: repo.into(),
        rel,
        branch: Some(g(&["symbolic-ref", "--short", "-q", "HEAD"]).trim().to_string()).filter(|s| !s.is_empty()),
        head: g(&["rev-parse", "--short", "HEAD"]).trim().to_string(),
        dirty: lines(&g(&["status", "--porcelain"])).len(),
        branches: parse_refs(&g(&["for-each-ref", &format!("--format={REF_FORMAT}"), "refs/heads"])),
        remotes: remotes_of(d).iter().map(|(n, u)| remote_info(n, u).unwrap_or_else(|| RemoteInfo { name: n.clone(), url: u.clone(), host: String::new(), kind: None, repo: String::new(), web: String::new() })).collect(),
        worktrees,
        fetched_at,
        fetch_error,
        hook: super::hook::state(d).to_string(),
    }
}

/// A project's repos and their branches.
pub fn status(e: &Engine, p: &Project) -> Value {
    let repos: Vec<RepoState> = project_repos(e, p).iter().map(|r| repo_state(e, p, r)).collect();
    let ahead: u32 = repos.iter().flat_map(|r| r.branches.iter()).map(|b| b.ahead).sum();
    let behind: u32 = repos.iter().flat_map(|r| r.branches.iter()).map(|b| b.behind).sum();
    json!({"projectId": p.id, "name": p.name, "repos": repos, "ahead": ahead, "behind": behind, "pullMode": super::setting(e, "pull_mode").unwrap_or_else(|| "ff-only".into())})
}

/// Every project's totals (what `git_status` without a project answers).
pub fn summary(e: &Engine) -> Value {
    let mut out = vec![];
    for p in e.store.projects() {
        for r in project_repos(e, &p) {
            let s = repo_state(e, &p, &r);
            let (a, b): (u32, u32) = s.branches.iter().fold((0, 0), |x, br| (x.0 + br.ahead, x.1 + br.behind));
            let cur = s.branches.iter().find(|b| b.current);
            out.push(json!({"projectId": p.id, "name": p.name, "repo": s.rel, "branch": s.branch, "dirty": s.dirty, "ahead": a, "behind": b,
                "currentAhead": cur.map(|c| c.ahead), "currentBehind": cur.map(|c| c.behind), "fetchedAt": s.fetched_at, "fetchError": s.fetch_error}));
        }
    }
    json!({"repos": out})
}

// running git with the right SSH -------------------------------------------------------------------------------------

/// The SSH command git would use in `dir` (its profile's key through includeIf), made prompt-free.
pub fn ssh_env(dir: &Path) -> Vec<(&'static str, String)> {
    let eff = xg::git(dir, &["config", "core.sshCommand"], 10).ok().filter(|o| o.ok()).map(|o| o.out.trim().to_string()).filter(|s| !s.is_empty() && xg::ssh_command_safe(s));
    let base = eff.unwrap_or_else(|| "ssh".into());
    vec![("GIT_SSH_COMMAND", format!("{base} -o BatchMode=yes -o StrictHostKeyChecking=accept-new")), ("SSH_ASKPASS_REQUIRE", "never".into())]
}

/// `git -C dir <args>` with the safe arguments and the prompt-free SSH.
pub fn git_net(dir: &Path, args: &[&str], secs: u64) -> Result<Out, String> {
    let mut a = vec!["-C".to_string(), dir.to_string_lossy().into_owned()];
    a.extend(xg::safe_git_args(dir));
    a.extend(xg::sv(args));
    xg::run("git", &a, None, &ssh_env(dir), secs)
}

fn why(o: &Out) -> String {
    crate::redact::scrub(&o.why())
}

/// The line of git's output that says what went wrong (`! [rejected]`, `fatal:`), else the first.
fn why_full(o: &Out) -> (String, String) {
    let all = format!("{}\n{}", o.err, o.out);
    let line = all.lines().map(str::trim).find(|l| l.contains("[rejected]") || l.starts_with("fatal:") || l.starts_with("error:")).map(String::from).unwrap_or_else(|| o.why());
    (crate::redact::scrub(&line).chars().take(300).collect(), all)
}

fn pick_repo(e: &Engine, p: &Project, repo: Option<&str>) -> Result<String, String> {
    let repos = project_repos(e, p);
    match repo.filter(|r| !r.is_empty() && *r != ".") {
        Some(r) => repos.iter().find(|k| norm(k) == norm(r) || norm(k).ends_with(&format!("/{}", norm(r)))).cloned().ok_or_else(|| format!("{r} is not one of this project's repos")),
        None => repos.iter().find(|k| norm(k) == norm(&p.path)).or(repos.first()).cloned().ok_or_else(|| format!("{} is not a git repo", p.name)),
    }
}

/// Fetches every repo of a project (all remotes, pruned) and records when.
pub fn fetch(e: &Engine, p: &Project) -> Value {
    let mut out = vec![];
    for r in project_repos(e, p) {
        let d = Path::new(&r);
        if remotes_of(d).is_empty() {
            continue;
        }
        let res = git_net(d, &["fetch", "--all", "--prune", "--quiet"], 120);
        let err = match &res {
            Ok(o) if o.ok() => None,
            Ok(o) => Some(why(o)),
            Err(x) => Some(x.clone()),
        };
        let _ = e.store.with(|c| {
            c.execute(
                "INSERT INTO git_fetches(project_id, repo, fetched_at, error) VALUES(?,?,?,?) ON CONFLICT(project_id, repo) DO UPDATE SET fetched_at=excluded.fetched_at, error=excluded.error",
                rusqlite::params![p.id, r, crate::store::now(), err],
            )
        });
        out.push(json!({"repo": r, "ok": err.is_none(), "error": err}));
    }
    e.bump();
    json!({"fetched": out, "status": status(e, p)})
}

/// Pull of the current branch: `ff-only` (default), `rebase` or `merge`.
pub fn pull(e: &Engine, p: &Project, repo: Option<&str>, mode: Option<&str>) -> Result<Value, String> {
    let r = pick_repo(e, p, repo)?;
    let d = Path::new(&r);
    let mode = mode.map(String::from).or_else(|| super::setting(e, "pull_mode")).unwrap_or_else(|| "ff-only".into());
    let flag = match mode.as_str() {
        "ff-only" => "--ff-only",
        "rebase" => "--rebase",
        "merge" => "--no-rebase",
        m => return Err(format!("pull mode {m}: ff-only, rebase or merge")),
    };
    let st = repo_state(e, p, &r);
    let Some(b) = st.branches.iter().find(|b| b.current) else { return Err("HEAD is detached: check out a branch first".into()) };
    if b.upstream.is_none() {
        return Err(format!("{} has no upstream branch to pull from", b.name));
    }
    if mode == "rebase" && st.dirty > 0 {
        return Err(format!("{} uncommitted change(s): commit or stash them before a rebase", st.dirty));
    }
    let o = git_net(d, &["pull", flag, "--quiet"], 300)?;
    if !o.ok() {
        let (w, all) = why_full(&o);
        let hint = if mode == "ff-only" && (all.contains("Not possible to fast-forward") || all.contains("diverg")) { ": the branches have diverged, pick rebase or merge" } else { "" };
        return Err(format!("git pull: {w}{hint}"));
    }
    e.store.add_event("git.pulled", Some(&p.id), None, &format!("{}: pulled {} ({mode})", p.name, b.name));
    e.bump();
    Ok(json!({"ok": true, "mode": mode, "status": status(e, p)}))
}

/// Push of the current branch (or `branch`): sets the upstream on first push. Never forced. With the security package
/// installed, its gate runs first (secrets in the files or the history stop the push).
pub fn push(e: &Engine, p: &Project, repo: Option<&str>, branch: Option<&str>) -> Result<Value, String> {
    crate::packages::security::gate(e, &p.id, "push").map_err(|f| crate::packages::security::gate_words(&f))?;
    let r = pick_repo(e, p, repo)?;
    let d = Path::new(&r);
    let st = repo_state(e, p, &r);
    let b = match branch {
        Some(b) => st.branches.iter().find(|x| x.name == b).ok_or_else(|| format!("no branch {b}"))?,
        None => st.branches.iter().find(|b| b.current).ok_or("HEAD is detached: check out a branch to push it")?,
    };
    if b.name.starts_with('-') {
        return Err("bad branch name".into());
    }
    let remote = st.remotes.iter().find(|x| x.name == "origin").or(st.remotes.first()).ok_or("no remote: publish the repo first")?;
    let o = if b.upstream.is_some() && b.name == st.branch.clone().unwrap_or_default() {
        git_net(d, &["push", "--quiet"], 600)?
    } else {
        git_net(d, &["push", "--quiet", "-u", &remote.name, &b.name], 600)?
    };
    if !o.ok() {
        let (w, all) = why_full(&o);
        let hint = if all.contains("rejected") || all.contains("non-fast-forward") { ": pull first (Forge never force-pushes)" } else { "" };
        return Err(format!("git push: {w}{hint}"));
    }
    e.store.add_event("git.pushed", Some(&p.id), None, &format!("{}: pushed {} to {}", p.name, b.name, remote.name));
    e.bump();
    Ok(json!({"ok": true, "branch": b.name, "remote": remote.name, "status": status(e, p)}))
}

// which account / profile for a repo ----------------------------------------------------------------------------------

/// The signed-in account that should act on a remote: the one named, else the owner's own account, else one in the
/// owner's org, else the profile's, else the only one on that host.
pub fn account_for_remote(e: &Engine, info: &RemoteInfo, profile: Option<&Profile>, named: Option<&str>) -> Result<Account, String> {
    let all = accounts::list(e);
    if let Some(n) = named {
        return all.into_iter().find(|a| a.id == n || a.login == n).ok_or_else(|| format!("no signed-in account {n}"));
    }
    let kind = info.kind.as_deref().and_then(HostKind::parse).ok_or_else(|| format!("{} is not GitHub, GitLab or Bitbucket", info.host))?;
    let owner = info.repo.split('/').next().unwrap_or("").to_ascii_lowercase();
    let on: Vec<&Account> = all.iter().filter(|a| a.host == kind.id()).collect();
    if on.is_empty() {
        return Err(format!("sign in to {} first (Forge > Git > Accounts, or git_accounts {{action: \"sign_in\"}})", kind.title()));
    }
    let pick = on
        .iter()
        .find(|a| a.login.eq_ignore_ascii_case(&owner))
        .or_else(|| on.iter().find(|a| a.orgs.iter().any(|o| o.to_ascii_lowercase() == owner || o.to_ascii_lowercase().starts_with(&format!("{owner}/")))))
        .or_else(|| profile.and_then(|p| on.iter().find(|a| accounts::account_for(p, kind, &all).is_some_and(|x| x.id == a.id))))
        .or_else(|| on.first())
        .copied()
        .cloned();
    pick.ok_or_else(|| "no account".into())
}

/// The profile Forge expects for a folder (folder rules, remote rules, alias).
pub fn profile_of(e: &Engine, path: &str) -> Option<Profile> {
    let m = xg::check_repo(e, path, None);
    let name = m["match"]["expected"].as_str()?.to_string();
    xg::profiles(e).into_iter().find(|p| p.name == name)
}

fn origin(e: &Engine, p: &Project, repo: Option<&str>) -> Result<(String, RemoteInfo), String> {
    let r = pick_repo(e, p, repo)?;
    let st = repo_state(e, p, &r);
    let info = st.remotes.iter().find(|x| x.name == "origin").or(st.remotes.first()).cloned().ok_or("this repo has no remote: publish it first")?;
    Ok((r, info))
}

// pull / merge requests -----------------------------------------------------------------------------------------------

pub fn prs(e: &Engine, http: &dyn Http, p: &Project, repo: Option<&str>, account: Option<&str>) -> Result<Value, String> {
    let (r, info) = origin(e, p, repo)?;
    let a = account_for_remote(e, &info, profile_of(e, &r).as_ref(), account)?;
    let list = accounts::with_host(e, http, &a, |h| h.prs(&info.repo))?;
    let kind = info.kind.as_deref().and_then(HostKind::parse);
    Ok(json!({"repo": info.repo, "host": info.host, "account": a.id, "word": kind.map(|k| k.pr_word()).unwrap_or("pull request"), "prs": list}))
}

/// The remote's default branch as last fetched (`origin/HEAD`), else main / master if they exist.
fn default_branch(dir: &Path, remote: &str) -> String {
    if let Some(b) = xg::git(dir, &["symbolic-ref", "--short", "-q", &format!("refs/remotes/{remote}/HEAD")], 10).ok().filter(|o| o.ok()).map(|o| o.out.trim().to_string()).and_then(|s| s.split_once('/').map(|x| x.1.to_string())) {
        return b;
    }
    for b in ["main", "master", "develop"] {
        if xg::git(dir, &["rev-parse", "--verify", "-q", &format!("refs/remotes/{remote}/{b}")], 10).is_ok_and(|o| o.ok()) {
            return b.into();
        }
    }
    "main".into()
}

/// Creates a pull / merge request from the current branch, or `head` (pushed first when it has commits the remote
/// lacks).
pub fn create_pr(e: &Engine, http: &dyn Http, p: &Project, a: &Value) -> Result<Value, String> {
    let s = |k: &str| a.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|x| !x.is_empty());
    let (r, info) = origin(e, p, s("repo"))?;
    let d = Path::new(&r);
    let st = repo_state(e, p, &r);
    let cur = match s("head") {
        Some(h) => st.branches.iter().find(|b| b.name == h).ok_or_else(|| format!("no branch {h}"))?.clone(),
        None => st.branches.iter().find(|b| b.current).ok_or("HEAD is detached: check out a branch first")?.clone(),
    };
    let base = s("base").map(String::from).unwrap_or_else(|| default_branch(d, &info.name));
    if base == cur.name {
        return Err(format!("you are on {base}: make a branch for the change first"));
    }
    if cur.upstream.is_none() || cur.ahead > 0 {
        push(e, p, s("repo"), Some(&cur.name))?;
    }
    let acct = account_for_remote(e, &info, profile_of(e, &r).as_ref(), s("account"))?;
    let new = NewPr {
        head: cur.name.clone(),
        base: base.clone(),
        title: s("title").map(String::from).unwrap_or_else(|| cur.subject.clone()),
        body: s("body").unwrap_or("").to_string(),
        draft: a.get("draft").and_then(|v| v.as_bool()).unwrap_or(false),
    };
    if new.title.is_empty() {
        return Err("give it a title".into());
    }
    let pr = accounts::with_host(e, http, &acct, |h| h.create_pr(&info.repo, &new))?;
    e.store.add_event("git.pr-created", Some(&p.id), None, &format!("{}: opened #{} {} -> {} ({})", p.name, pr.number, new.head, new.base, pr.url));
    e.bump();
    Ok(json!({"pr": pr, "account": acct.id}))
}

// publish -------------------------------------------------------------------------------------------------------------

const DEFAULT_GITIGNORE: &str = "node_modules/\ndist/\nbuild/\ntarget/\n.venv/\n__pycache__/\n*.pyc\n.env\n.env.*\n!.env.example\n*.log\n.DS_Store\n";

fn nul_list(o: &Out) -> Vec<String> {
    if o.ok() { o.out.split('\0').filter(|s| !s.is_empty()).map(String::from).collect() } else { vec![] }
}

/// Every file git would publish: tracked plus untracked-not-ignored. Before `git init`, a throwaway git dir reads
/// the folder's ignore rules the same way (plus Forge's default .gitignore when it has none), without touching it.
pub fn publishable_files(dir: &Path, is_repo: bool) -> Result<Vec<String>, String> {
    if is_repo {
        return xg::git(dir, &["ls-files", "-z", "-co", "--exclude-standard"], 30).map(|o| nul_list(&o));
    }
    let tmp = std::env::temp_dir().join(format!("forge-publish-{}", crate::vault::hex(&crate::vault::random_bytes::<6>())));
    let r = (|| {
        let t = tmp.to_string_lossy().into_owned();
        let init = xg::run("git", &xg::sv(&["init", "-q", "--bare", &t]), None, &[], 20)?;
        if !init.ok() {
            return Err(format!("git init: {}", init.why()));
        }
        let mut args = vec![format!("--git-dir={t}"), format!("--work-tree={}", dir.to_string_lossy()), "ls-files".into(), "-z".into(), "-o".into(), "--exclude-standard".into()];
        if !dir.join(".gitignore").exists() {
            let ex = tmp.join("forge-default-ignore");
            std::fs::write(&ex, DEFAULT_GITIGNORE).map_err(|e| e.to_string())?;
            args.push(format!("--exclude-from={}", ex.to_string_lossy()));
        }
        xg::run("git", &args, None, &[], 30).map(|o| nul_list(&o))
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

fn identity_args(p: Option<&Profile>) -> Vec<String> {
    match p {
        Some(p) if !p.author_email.is_empty() => xg::sv(&["-c", &format!("user.name={}", p.author_name), "-c", &format!("user.email={}", p.author_email)]),
        _ => vec![],
    }
}

fn git_as(dir: &Path, p: Option<&Profile>, args: &[&str]) -> Result<Out, String> {
    let mut a = vec!["-C".to_string(), dir.to_string_lossy().into_owned()];
    a.extend(xg::safe_git_args(dir));
    a.extend(identity_args(p));
    a.extend(xg::sv(args));
    xg::run("git", &a, None, &[], 120)
}

pub fn valid_repo_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 100 && s != "." && s != ".." && !s.starts_with('.') && s.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

/// Publishes a project's folder: `git init` and a first commit when it isn't a repo (as its profile), a commit of
/// what is uncommitted (when asked), a new repo on the host, `origin` through the profile's SSH alias, and a push.
/// Files that look like secrets stop it unless `allowSecrets`.
pub fn publish(e: &Engine, http: &dyn Http, p: &Project, a: &Value) -> Result<Value, String> {
    let s = |k: &str| a.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|x| !x.is_empty());
    let flag = |k: &str, d: bool| a.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
    let dir = PathBuf::from(&p.path);
    let is_repo = dir.join(".git").exists();
    if is_repo && !remotes_of(&dir).is_empty() {
        return Err(format!("{} already has a remote: push instead", p.name));
    }
    let kind = s("host").and_then(HostKind::parse).unwrap_or(HostKind::GitHub);
    let name = s("name").map(String::from).unwrap_or_else(|| dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    if !valid_repo_name(&name) {
        return Err("repo name: letters, digits, dashes, dots and underscores only".into());
    }
    let owner = s("owner");
    if let Some(o) = owner
        && !o.split('/').all(rules::valid_owner)
    {
        return Err(format!("`{o}` is not an account, org or group name"));
    }
    let commit_changes = flag("commitChanges", true);
    let message = s("message").unwrap_or("Publish from Forge");
    // Secrets first: nothing is created anywhere when they block.
    let files = if is_repo && !commit_changes { xg::git(&dir, &["ls-files", "-z"], 30).map(|o| nul_list(&o))? } else { publishable_files(&dir, is_repo)? };
    let secret_files: Vec<String> = files.iter().filter(|f| super::secrets::secret_file(f).is_some()).cloned().collect();
    if !secret_files.is_empty() && !flag("allowSecrets", false) {
        return Err(format!("these files look like secrets and would be published: {}. Move them to the vault or ignore them (allowSecrets: true publishes anyway)", secret_files.join(", ")));
    }
    let profile = profile_of(e, &p.path);
    let fake_remote = RemoteInfo { name: "origin".into(), url: String::new(), host: kind.hostname().into(), kind: Some(kind.id().into()), repo: format!("{}/{name}", owner.unwrap_or("")), web: String::new() };
    let acct = account_for_remote(e, &fake_remote, profile.as_ref(), s("account"))?;
    let mut steps = vec![];
    // Local: init, first commit, or a commit of what is uncommitted.
    if !is_repo {
        if !commit_changes {
            return Err("this folder is not a git repo yet: allow Forge to commit it (commitChanges)".into());
        }
        if !dir.join(".gitignore").exists() {
            std::fs::write(dir.join(".gitignore"), DEFAULT_GITIGNORE).map_err(|x| format!(".gitignore: {x}"))?;
            steps.push(json!({"step": ".gitignore", "ok": true}));
        }
        for args in [vec!["init", "-q"], vec!["symbolic-ref", "HEAD", "refs/heads/main"], vec!["add", "-A"], vec!["-c", "commit.gpgsign=false", "commit", "-q", "-m", message]] {
            let o = git_as(&dir, profile.as_ref(), &args)?;
            if !o.ok() {
                return Err(format!("git {}: {}", args.iter().find(|a| !a.starts_with('-') && !a.contains('=')).unwrap_or(&""), why(&o)));
            }
        }
        steps.push(json!({"step": "git init", "ok": true, "detail": "main, first commit"}));
    } else if commit_changes && !lines(&xg::git(&dir, &["status", "--porcelain"], 30).map(|o| o.out).unwrap_or_default()).is_empty() {
        let _ = xg::git(&dir, &["add", "-A"], 120);
        let o = git_as(&dir, profile.as_ref(), &["commit", "-q", "-m", message])?;
        if !o.ok() {
            return Err(format!("git commit: {}", why(&o)));
        }
        steps.push(json!({"step": "commit", "ok": true}));
    }
    if !xg::git(&dir, &["rev-parse", "--verify", "-q", "HEAD"], 10).is_ok_and(|o| o.ok()) {
        return Err("nothing is committed yet: commit something first".into());
    }
    if let Some(pr) = &profile {
        for (k, v) in [("user.name", &pr.author_name), ("user.email", &pr.author_email)] {
            if !v.is_empty() {
                let _ = xg::git(&dir, &["config", "--local", k, v], 10);
            }
        }
    }
    // The host.
    let private = s("visibility").map(|v| v != "public").unwrap_or(true);
    let created = accounts::with_host(e, http, &acct, |h| h.create_repo(owner, &name, private, s("description").unwrap_or("")))?;
    steps.push(json!({"step": "create", "ok": true, "detail": created.web_url}));
    let url = if created.ssh_url.is_empty() { created.https_url.clone() } else { created.ssh_url.clone() };
    let via = profile.as_ref().and_then(|pr| via_alias(e, &url, pr)).unwrap_or(url.clone());
    let o = xg::git(&dir, &["remote", "add", "origin", &via], 10)?;
    if !o.ok() {
        return Err(format!("git remote add: {}", why(&o)));
    }
    steps.push(json!({"step": "remote", "ok": true, "detail": via}));
    let mut pushed = None;
    if flag("push", true) {
        match push(e, p, None, None) {
            Ok(_) => steps.push(json!({"step": "push", "ok": true})),
            Err(x) => {
                steps.push(json!({"step": "push", "ok": false, "detail": x}));
                pushed = Some(x);
            }
        }
    }
    e.store.add_event("git.published", Some(&p.id), None, &format!("{} published to {} ({})", p.name, created.web_url, if private { "private" } else { "public" }));
    e.bump();
    Ok(json!({"repo": created, "account": acct.id, "steps": steps, "pushError": pushed}))
}

/// The link through the profile's SSH alias when ~/.ssh/config has it (after Apply).
pub fn via_alias(e: &Engine, url: &str, p: &Profile) -> Option<String> {
    let ssh = std::fs::read_to_string(xg::Paths::real(e).ssh_config).unwrap_or_default();
    rules::aliased_remote(url, p).filter(|a| rules::remote_ssh_host(a).is_some_and(|h| rules::ssh_has_alias(&ssh, &h)))
}

/// Projects due a fetch (`fetch_minutes` old, or never), for the background loop.
pub fn due(e: &Engine, minutes: i64) -> Vec<Project> {
    let cut = crate::store::now() - minutes * 60_000;
    let last: BTreeMap<String, i64> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT project_id, MIN(fetched_at) FROM git_fetches GROUP BY project_id")?;
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect()
        })
        .unwrap_or_default();
    e.store.projects().into_iter().filter(|p| last.get(&p.id).is_none_or(|t| *t < cut)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracking_and_refs() {
        assert_eq!(parse_track("ahead 2, behind 1"), (2, 1, false));
        assert_eq!(parse_track("[behind 3]"), (0, 3, false));
        assert_eq!(parse_track("gone"), (0, 0, true));
        assert_eq!(parse_track(""), (0, 0, false));
        let out = "feature\u{1f}origin/feature\u{1f}ahead 1\u{1f}abc\u{1f}100\u{1f} \u{1f}Add x\nmain\u{1f}origin/main\u{1f}behind 2\u{1f}def\u{1f}50\u{1f}*\u{1f}Init\nlocal\u{1f}\u{1f}\u{1f}123\u{1f}200\u{1f} \u{1f}wip\n";
        let v = parse_refs(out);
        assert_eq!(v.iter().map(|b| (b.name.as_str(), b.ahead, b.behind, b.current)).collect::<Vec<_>>(), vec![("main", 0, 2, true), ("local", 0, 0, false), ("feature", 1, 0, false)]);
        assert_eq!(v[1].upstream, None);
        assert_eq!(v[0].at, 50_000);
    }

    #[test]
    fn remotes() {
        let r = remote_info("origin", "git@work.github.com:acme/app.git").unwrap();
        assert_eq!((r.host.as_str(), r.kind.as_deref(), r.repo.as_str(), r.web.as_str()), ("github.com", Some("github"), "acme/app", "https://github.com/acme/app"));
        let r = remote_info("origin", "https://gitlab.com/grp/sub/app.git").unwrap();
        assert_eq!((r.kind.as_deref(), r.repo.as_str()), (Some("gitlab"), "grp/sub/app"));
        assert_eq!(remote_info("o", "git@git.example.com:x/y").unwrap().kind, None);
        assert!(valid_repo_name("my-app.v2") && !valid_repo_name("../x") && !valid_repo_name(".hidden"));
    }

    /// A real repo with a bare remote: ahead / behind, ff-only pull, push, fetch records.
    #[test]
    fn fetch_pull_push_on_real_repos() {
        let tmp = std::env::temp_dir().join(format!("forge-gitsync-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::packages::install(&e, "git", None).unwrap();
        let g = |dir: &Path, a: &[&str]| {
            let o = xg::git(dir, a, 30).unwrap();
            assert!(o.ok(), "git {a:?}: {}", o.why());
            o.out
        };
        let bare = tmp.join("remote.git");
        std::fs::create_dir_all(&bare).unwrap();
        g(&bare, &["init", "-q", "--bare"]);
        g(&bare, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        let a = tmp.join("a");
        std::fs::create_dir_all(&a).unwrap();
        g(&a, &["init", "-q"]);
        g(&a, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        std::fs::write(a.join("x.txt"), "1").unwrap();
        g(&a, &["add", "."]);
        g(&a, &["commit", "-q", "-m", "one"]);
        g(&a, &["remote", "add", "origin", &bare.to_string_lossy()]);
        let pa = e.add_project(&a.to_string_lossy()).unwrap();
        // First push sets the upstream.
        push(&e, &pa, None, None).unwrap();
        // A second clone moves ahead; the first is behind after a fetch.
        let b = tmp.join("b");
        g(&tmp, &["clone", "-q", &bare.to_string_lossy(), "b"]);
        std::fs::write(b.join("y.txt"), "2").unwrap();
        g(&b, &["add", "."]);
        g(&b, &["commit", "-q", "-m", "two"]);
        g(&b, &["push", "-q"]);
        let f = fetch(&e, &pa);
        assert_eq!(f["fetched"][0]["ok"], true, "{f}");
        let st = repo_state(&e, &pa, &project_repos(&e, &pa)[0]);
        let main = st.branches.iter().find(|x| x.name == "main").unwrap();
        assert_eq!((main.ahead, main.behind, main.current), (0, 1, true));
        assert!(st.fetched_at.is_some());
        pull(&e, &pa, None, None).unwrap();
        assert!(a.join("y.txt").exists());
        // Diverged: ff-only refuses and says what to do.
        std::fs::write(a.join("z.txt"), "3").unwrap();
        g(&a, &["add", "."]);
        g(&a, &["commit", "-q", "-m", "three"]);
        std::fs::write(b.join("w.txt"), "4").unwrap();
        g(&b, &["add", "."]);
        g(&b, &["commit", "-q", "-m", "four"]);
        g(&b, &["push", "-q"]);
        fetch(&e, &pa);
        let x = pull(&e, &pa, None, Some("ff-only")).unwrap_err();
        assert!(x.contains("rebase or merge") || x.contains("git pull"), "{x}");
        // Push refuses a non-fast-forward and never forces.
        let x = push(&e, &pa, None, None).unwrap_err();
        assert!(x.contains("never force"), "{x}");
        pull(&e, &pa, None, Some("rebase")).unwrap();
        push(&e, &pa, None, None).unwrap();
        assert!(due(&e, 15).iter().all(|p| p.id != pa.id));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
