//! The worktrees package's engine side: Forge-made and adopted worktrees (table `worktree_items`), their status
//! against the environment's base branch, QA checks, merge (preview, merge / squash / rebase, in order, stop at the
//! first conflict), cleanup and limits. Git is called through `instances::git` (no hooks, no fs monitor); nothing
//! here ever pushes, and nothing force-deletes work: a worktree with changes stays, a branch that isn't merged stays.

use crate::engine::{Engine, R};
use crate::instances::{self, git, last, norm};
use crate::packages::config;
use crate::platform;
use crate::store::{self, Project};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const NAME: &str = "worktrees";
pub const ENVS: &[&str] = &["dev", "staging", "prod"];
pub const MODES: &[&str] = &["merge", "squash", "rebase"];

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS worktree_items (
  id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  path TEXT NOT NULL UNIQUE,
  branch TEXT,
  env TEXT NOT NULL DEFAULT 'dev',
  base TEXT,
  owner TEXT NOT NULL DEFAULT 'unknown',
  owner_kind TEXT NOT NULL DEFAULT 'adopted',
  origin TEXT NOT NULL DEFAULT 'forge',
  source TEXT,
  instance_id TEXT,
  created_at INTEGER NOT NULL,
  check_json TEXT,
  merged_at INTEGER,
  merge_json TEXT,
  handoff_json TEXT);
CREATE INDEX IF NOT EXISTS worktree_items_project ON worktree_items(project_id);";

/// Serializes the changes of one engine's worktrees (scan, new, merge, remove): git's own lock refuses two at once.
static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|x| x.into_inner())
}

// rows ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub project: String,
    pub path: String,
    pub branch: Option<String>,
    pub env: String,
    pub base: Option<String>,
    pub owner: String,
    /// person | agent | thread | adopted
    pub owner_kind: String,
    /// forge | adopted
    pub origin: String,
    /// Who made it: forge, git, claude-code, t3, task, forge-instance.
    pub source: String,
    pub instance: Option<String>,
    pub created_at: i64,
    pub check: Value,
    pub merged_at: Option<i64>,
    pub merge: Value,
    pub handoff: Value,
}

const COLS: &str = "id, project_id, path, branch, env, base, owner, owner_kind, origin, source, instance_id, created_at, check_json, merged_at, merge_json, handoff_json";

fn json_col(s: Option<String>) -> Value {
    s.and_then(|x| serde_json::from_str(&x).ok()).unwrap_or(Value::Null)
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Item> {
    Ok(Item {
        id: r.get(0)?,
        project: r.get(1)?,
        path: r.get(2)?,
        branch: r.get(3)?,
        env: r.get(4)?,
        base: r.get(5)?,
        owner: r.get(6)?,
        owner_kind: r.get(7)?,
        origin: r.get(8)?,
        source: r.get::<_, Option<String>>(9)?.unwrap_or_else(|| "git".into()),
        instance: r.get(10)?,
        created_at: r.get(11)?,
        check: json_col(r.get(12)?),
        merged_at: r.get(13)?,
        merge: json_col(r.get(14)?),
        handoff: json_col(r.get(15)?),
    })
}

pub fn items(e: &Engine, project: Option<&str>) -> Vec<Item> {
    e.store
        .with(|c| {
            let sql = format!("SELECT {COLS} FROM worktree_items WHERE ?1 IS NULL OR project_id = ?1 ORDER BY project_id, created_at");
            let mut st = c.prepare(&sql)?;
            st.query_map([project], row)?.collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default()
}

pub fn item(e: &Engine, id: &str) -> R<Item> {
    e.store
        .with(|c| c.query_row(&format!("SELECT {COLS} FROM worktree_items WHERE id = ?"), [id], row))
        .map_err(|_| format!("Forge has no worktree {id}: `worktrees` lists them."))
}

fn insert(e: &Engine, it: &Item) -> R<()> {
    e.store.with(|c| {
        c.execute(
            "INSERT INTO worktree_items(id, project_id, path, branch, env, base, owner, owner_kind, origin, source, instance_id, created_at, merge_json) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)",
            rusqlite::params![it.id, it.project, it.path, it.branch, it.env, it.base, it.owner, it.owner_kind, it.origin, it.source, it.instance, it.created_at, (!it.merge.is_null()).then(|| it.merge.to_string())],
        )
        .map(|_| ())
    })
}

fn set_col(e: &Engine, id: &str, col: &str, v: &Value) {
    let s = if v.is_null() { None } else { Some(v.to_string()) };
    let _ = e.store.with(|c| c.execute(&format!("UPDATE worktree_items SET {col} = ? WHERE id = ?"), rusqlite::params![s, id]));
}

fn set_owner(e: &Engine, id: &str, owner: &str, kind: &str) {
    let _ = e.store.with(|c| c.execute("UPDATE worktree_items SET owner=?, owner_kind=? WHERE id=?", rusqlite::params![owner, kind, id]));
    e.bump();
}

fn delete_row(e: &Engine, id: &str) {
    let _ = e.store.with(|c| c.execute("DELETE FROM worktree_items WHERE id = ?", [id]));
}

/// A row id: `<project>:<slug>`, with a suffix while taken.
fn new_id(e: &Engine, project: &str, label: &str) -> String {
    let base = format!("{project}:{}", match store::slug(label) {
        s if s.is_empty() => "worktree".to_string(),
        s => s,
    });
    let mut id = base.clone();
    let mut n = 2;
    while item(e, &id).is_ok() {
        id = format!("{base}-{n}");
        n += 1;
    }
    id
}

// config -------------------------------------------------------------------------------------------------------------

/// The package's settings for a project: its `.forge/worktrees.md` over the global file over the defaults.
#[derive(Clone, Debug)]
pub struct Settings {
    pub base_branches: BTreeMap<String, String>,
    pub max_worktrees: usize,
    pub stale_after_days: u64,
    pub check_commands: Vec<String>,
    pub seed_script: String,
    pub seed_from_checkpoint: bool,
    pub merge_mode: String,
}

pub fn settings(e: &Engine, project: Option<&Project>) -> Settings {
    let p = super::Worktrees;
    let mut front: Map<String, Value> = config::defaults(&p, "ready");
    let mut layer = |path: PathBuf| {
        if let Ok(Some(d)) = config::read(&path) {
            for (k, v) in d.front {
                if !v.is_null() {
                    front.insert(k, v);
                }
            }
        }
    };
    layer(config::global_path(e, NAME));
    if let Some(pr) = project {
        layer(config::project_path(Path::new(&pr.path), NAME));
    }
    let base_branches = front
        .get("base_branches")
        .and_then(|v| v.as_object())
        .map(|m| m.iter().filter_map(|(k, v)| v.as_str().filter(|s| !s.is_empty()).map(|s| (k.clone(), s.to_string()))).collect())
        .unwrap_or_default();
    let int = |k: &str, d: u64| front.get(k).and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).unwrap_or(d);
    Settings {
        base_branches,
        max_worktrees: int("max_worktrees", 20) as usize,
        stale_after_days: int("stale_after_days", 7),
        check_commands: front.get("check_commands").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).filter(|x| !x.trim().is_empty()).collect()).unwrap_or_default(),
        seed_script: front.get("seed_script").and_then(|v| v.as_str()).unwrap_or("").trim().to_string(),
        seed_from_checkpoint: front.get("seed_from_checkpoint").and_then(|v| v.as_bool()).unwrap_or(false),
        merge_mode: front.get("merge_mode").and_then(|v| v.as_str()).filter(|m| MODES.contains(m)).unwrap_or("merge").to_string(),
    }
}

impl Settings {
    /// The base branch an environment's worktrees start from (`dev` when the environment names none).
    pub fn base_for(&self, env: &str) -> Option<String> {
        self.base_branches.get(env).or_else(|| self.base_branches.get("dev")).cloned()
    }
}

// git helpers --------------------------------------------------------------------------------------------------------

fn ok(dir: &Path, args: &[&str]) -> bool {
    git(dir, args).0 == 0
}

fn out(dir: &Path, args: &[&str]) -> Option<String> {
    let (c, o) = git(dir, args);
    (c == 0).then(|| o.trim().to_string())
}

fn has_branch(top: &Path, b: &str) -> bool {
    ok(top, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{b}")])
}

fn sha(dir: &Path, rev: &str) -> Option<String> {
    out(dir, &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")]).filter(|s| !s.is_empty())
}

/// The branch checked out in the repo's own folder.
fn current_branch(top: &Path) -> Option<String> {
    out(top, &["symbolic-ref", "--quiet", "--short", "HEAD"]).filter(|s| !s.is_empty())
}

/// Where `branch` is checked out (any worktree of the repo, the main one included).
fn checked_out_at(top: &Path, branch: &str) -> Option<PathBuf> {
    let (_, o) = git(top, &["worktree", "list", "--porcelain"]);
    instances::parse_worktrees(&o).into_iter().find(|(_, b)| b.as_deref() == Some(branch)).map(|(p, _)| PathBuf::from(p))
}

fn dirty_count(dir: &Path) -> Option<usize> {
    out(dir, &["-c", "status.showUntrackedFiles=normal", "status", "--porcelain", "--untracked-files=normal"]).map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
}

/// `git rev-list --left-right --count a...b`: (only in a, only in b).
fn left_right(top: &Path, a: &str, b: &str) -> Option<(u64, u64)> {
    let o = out(top, &["rev-list", "--left-right", "--count", &format!("{a}...{b}")])?;
    let mut it = o.split_whitespace().filter_map(|x| x.parse().ok());
    Some((it.next()?, it.next()?))
}

/// The repo a main project lives in (its top folder) and the project's folder inside it.
fn repo(p: &Project) -> R<(PathBuf, String)> {
    instances::repo_of(p).map_err(|_| format!("{} isn't in a git repo, so it has no worktrees.", p.name))
}

fn main_project(e: &Engine, id: &str) -> R<Project> {
    let p = e.project(id)?;
    if let Some(i) = instances::get(e, &p.id) {
        return Err(format!("{} is a worktree of {}: give the main project.", p.name, i.parent));
    }
    Ok(p)
}

/// The base branch to start from or merge into: the local branch, else made from `origin/<base>`. None: neither.
fn ensure_local_base(top: &Path, base: &str) -> bool {
    if has_branch(top, base) {
        return true;
    }
    let remote = format!("refs/remotes/origin/{base}");
    ok(top, &["rev-parse", "--verify", "--quiet", &remote]) && ok(top, &["branch", "--no-track", base, &format!("origin/{base}")])
}

// adoption -----------------------------------------------------------------------------------------------------------

/// Who made a worktree, from where it lives.
pub fn source_of(e: &Engine, path: &str) -> &'static str {
    let p = path.replace('\\', "/");
    let data = norm(&e.data.join("worktrees"));
    if p.starts_with(&format!("{data}/")) {
        return if p.contains(&format!("/{}/", instances::TASKS)) { "task" } else { "forge-instance" };
    }
    if p.contains("/.claude/worktrees/") {
        "claude-code"
    } else if p.contains("/.t3/") || p.contains("/t3-worktrees/") || p.contains("/.t3code/") {
        "t3"
    } else if p.contains("/.codex/") {
        "codex"
    } else if p.contains("/.cursor/") {
        "cursor"
    } else {
        "git"
    }
}

/// Who owns a worktree made outside Forge, when Forge can tell (None: "unknown"): (owner, owner kind).
///
/// * an agent job of the project on that branch (T3 Code makes the worktree of a job itself): its thread;
/// * a T3 Code worktree (`~/.t3/worktrees/<repo>/t3-<id>`): the thread T3 records for that folder (`t3_threads`,
///   read from T3's own database);
/// * a Claude Code worktree (`.claude/worktrees/<name>`): `claude:<session id>` when the name holds one (a thread),
///   else `claude-code:<name>` (its subagents use `agent-<id>`).
pub fn owner_of(e: &Engine, project: &str, path: &str, branch: Option<&str>, t3_threads: &mut Option<BTreeMap<String, String>>) -> Option<(String, &'static str)> {
    if let Some(b) = branch
        && let Some(t) = crate::packages::agents::jobs::thread_for_branch(e, project, b)
    {
        return Some((t, "thread"));
    }
    let p = path.replace('\\', "/");
    if source_of(e, &p) == "t3" {
        let threads = t3_threads.get_or_insert_with(|| crate::packages::agents::launch::t3_worktree_threads(&crate::packages::agents::homes(e).t3_home));
        if let Some(t) = threads.get(&p) {
            return Some((t.clone(), "thread"));
        }
    }
    if let Some(i) = p.find("/.claude/worktrees/") {
        let name = p[i + "/.claude/worktrees/".len()..].split('/').next().unwrap_or("");
        if name.is_empty() {
            return None;
        }
        return Some(match uuid_in(name) {
            Some(id) => (format!("claude:{id}"), "thread"),
            None => (format!("claude-code:{name}"), "agent"),
        });
    }
    None
}

/// A UUID (`8-4-4-4-12` hex) inside `s`: Claude Code's session ids.
fn uuid_in(s: &str) -> Option<String> {
    s.as_bytes().windows(36).find_map(|c| {
        let ok = c.iter().enumerate().all(|(j, ch)| if matches!(j, 8 | 13 | 18 | 23) { *ch == b'-' } else { ch.is_ascii_hexdigit() });
        ok.then(|| String::from_utf8_lossy(c).to_ascii_lowercase())
    })
}

/// Fills the owner of a worktree adopted with owner "unknown" (by its branch). True when one changed.
pub fn claim(e: &Engine, project: &str, branch: &str, owner: &str, owner_kind: &str) -> bool {
    let n = e
        .store
        .with(|c| c.execute("UPDATE worktree_items SET owner=?, owner_kind=? WHERE project_id=? AND branch=? AND owner_kind='adopted'", rusqlite::params![owner, owner_kind, project, branch]))
        .unwrap_or(0);
    if n > 0 {
        e.bump();
    }
    n > 0
}

/// The main projects worth scanning: one per repo (the first project registered in it).
fn repos(e: &Engine) -> Vec<(Project, PathBuf, String)> {
    let mut seen = BTreeSet::new();
    let mut v = vec![];
    for p in e.store.projects() {
        if instances::get(e, &p.id).is_some() || !Path::new(&platform::native_path(&p.path)).is_dir() {
            continue;
        }
        let Ok((top, rel)) = instances::repo_of(&p) else { continue };
        if seen.insert(norm(&top)) {
            v.push((p, top, rel));
        }
    }
    v
}

/// One round of the background scan: every worktree of every project's repo shows in Forge. Worktrees Forge doesn't
/// know yet are adopted (origin "adopted", owner from [`owner_of`], else "unknown"); adopted ones still "unknown" get
/// their owner as soon as Forge can tell; rows whose worktree is gone (deleted folder, pruned) go; rows of projects
/// that are no longer registered go.
pub fn scan(e: &Engine) -> Value {
    if instances::need_git().is_err() {
        return json!({"adopted": [], "gone": [], "skipped": "git isn't installed"});
    }
    let _g = lock();
    let (mut adopted, mut gone) = (vec![], vec![]);
    let mut t3: Option<BTreeMap<String, String>> = None;
    let projects: BTreeSet<String> = e.store.projects().into_iter().map(|p| p.id).collect();
    for it in items(e, None) {
        if !projects.contains(&it.project) {
            delete_row(e, &it.id);
            gone.push(it.id);
        }
    }
    for (p, top, rel) in repos(e) {
        let (code, o) = git(&top, &["worktree", "list", "--porcelain"]);
        if code != 0 {
            continue;
        }
        let trees = instances::parse_worktrees(&o);
        let listed: BTreeSet<String> = trees.iter().map(|(w, _)| norm(Path::new(w))).collect();
        let s = settings(e, Some(&p));
        for it in items(e, Some(&p.id)) {
            if !listed.contains(&it.path) && !Path::new(&it.path).is_dir() {
                delete_row(e, &it.id);
                gone.push(it.id);
            } else if it.owner_kind == "adopted"
                && let Some((o, k)) = owner_of(e, &p.id, &it.path, it.branch.as_deref(), &mut t3)
            {
                set_owner(e, &it.id, &o, k);
            }
        }
        let known: BTreeSet<String> = items(e, None).into_iter().map(|i| i.path).collect();
        for (root, branch) in trees {
            let path = norm(Path::new(&root));
            if path == norm(&top) || known.contains(&path) || !Path::new(&root).is_dir() || path.contains(TRIAL) {
                continue;
            }
            let folder = if rel == "." { PathBuf::from(&root) } else { Path::new(&root).join(&rel) };
            let instance = e.store.project(&norm(&folder)).filter(|x| instances::get(e, &x.id).is_some()).map(|x| x.id);
            let label = branch.clone().unwrap_or_else(|| Path::new(&root).file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| "worktree".into()));
            let (owner, owner_kind) = owner_of(e, &p.id, &path, branch.as_deref(), &mut t3).map(|(o, k)| (o, k.to_string())).unwrap_or_else(|| ("unknown".into(), "adopted".into()));
            let it = Item {
                id: new_id(e, &p.id, &label),
                project: p.id.clone(),
                path,
                branch,
                env: "dev".into(),
                base: s.base_for("dev"),
                owner,
                owner_kind,
                origin: "adopted".into(),
                source: source_of(e, &root).into(),
                instance,
                created_at: store::now(),
                check: Value::Null,
                merged_at: None,
                merge: Value::Null,
                handoff: Value::Null,
            };
            if insert(e, &it).is_ok() {
                e.store.add_event("worktree.adopted", Some(&p.id), Some(&format!("worktree:{}", it.id)), &format!("{} adopted a worktree made outside Forge: {} ({})", p.name, it.branch.as_deref().unwrap_or(&label), it.source));
                adopted.push(it.id);
            }
        }
    }
    if !adopted.is_empty() || !gone.is_empty() {
        e.bump();
    }
    json!({"adopted": adopted, "gone": gone})
}

/// The background job: scans at once, then every minute while the package is installed.
pub fn background(e: &Engine) {
    let (e, job) = (e.clone(), crate::packages::job(e, NAME));
    std::thread::Builder::new()
        .name("worktrees-scan".into())
        .spawn(move || {
            while job.alive() {
                scan(&e);
                if !job.sleep(Duration::from_secs(60)) {
                    break;
                }
            }
        })
        .ok();
}

// new ----------------------------------------------------------------------------------------------------------------

pub struct NewOpts {
    pub env: String,
    pub owner: String,
    /// person | agent | thread
    pub owner_kind: String,
    /// Start from this branch, tag or commit instead of the environment's base branch (agent jobs: the branch the
    /// project is on).
    pub base: Option<String>,
}

/// Makes branch `name` from the environment's base branch and its worktree under Forge's folder
/// (`<data>/worktrees/<project>/<slug>`), registers it with its owner, gives it an instance of its own (ports and
/// database tenant, `instances::create`) and seeds its database. Refused beyond `max_worktrees`.
pub fn new(e: &Engine, project: &str, name: &str, o: NewOpts) -> R<Value> {
    let p = main_project(e, project)?;
    instances::need_git()?;
    let (top, rel) = repo(&p)?;
    let s = settings(e, Some(&p));
    let env = if o.env.trim().is_empty() { "dev".to_string() } else { o.env.trim().to_string() };
    if !ENVS.contains(&env.as_str()) && !s.base_branches.contains_key(&env) {
        return Err(format!("{env} isn't an environment of the worktrees config: use one of {}.", s.base_branches.keys().cloned().collect::<Vec<_>>().join(", ")));
    }
    let branch = name.trim().to_string();
    if branch.is_empty() || branch.starts_with('-') || !ok(&top, &["check-ref-format", "--branch", &branch]) {
        return Err(format!("`{branch}` isn't a branch name git accepts."));
    }
    let _g = lock();
    let count = items(e, Some(&p.id)).len();
    if count >= s.max_worktrees {
        return Err(format!(
            "{} has {count} worktrees and its limit is {} (max_worktrees): remove merged or stale ones first (worktree_remove {{projectId, merged: true}} or {{stale: true}}), or raise the limit.",
            p.name, s.max_worktrees
        ));
    }
    let mut notes = vec![];
    let given = o.base.as_deref().map(str::trim).filter(|b| !b.is_empty());
    if let Some(b) = given
        && !ensure_local_base(&top, b)
        && !ok(&top, &["rev-parse", "--verify", "--quiet", &format!("{b}^{{commit}}")])
    {
        return Err(format!("{} has no branch, tag or commit `{b}` to start the worktree from.", p.name));
    }
    let want = match given {
        Some(b) => b.to_string(),
        None => s.base_for(&env).ok_or_else(|| format!("No base branch is set for {env}: set base_branches in .forge/worktrees.md."))?,
    };
    let base = if given.is_some() || ensure_local_base(&top, &want) {
        want
    } else {
        let cur = current_branch(&top).ok_or_else(|| format!("{} has no branch {want} (the base for {env}) and its folder is on no branch: set base_branches in .forge/worktrees.md.", p.name))?;
        notes.push(format!("{} has no branch {want} (the base for {env}), so the worktree starts from {cur}. Set base_branches in .forge/worktrees.md to change this.", p.name));
        cur
    };
    let exists = has_branch(&top, &branch);
    if exists && let Some(at) = checked_out_at(&top, &branch) {
        return Err(format!("{branch} is checked out already at {}: Forge lists it there (adopted), or pick another name.", at.display()));
    }
    let slug = match store::slug(&branch) {
        x if x == instances::TASKS || x.is_empty() => format!("branch-{x}"),
        x => x,
    };
    let wt = e.data.join("worktrees").join(&p.id).join(&slug);
    if wt.exists() {
        return Err(format!("{} exists already: remove that folder or pick another name.", wt.display()));
    }
    if let Some(d) = wt.parent() {
        std::fs::create_dir_all(d).map_err(|x| format!("{}: {x}", d.display()))?;
    }
    let wt_s = wt.to_string_lossy().replace('\\', "/");
    let (code, o2) = if exists { git(&top, &["worktree", "add", &wt_s, &branch]) } else { git(&top, &["worktree", "add", "-b", &branch, &wt_s, &base]) };
    if code != 0 {
        return Err(format!("git worktree add failed: {}", last(&o2)));
    }
    if exists {
        notes.push(format!("{branch} existed already: its worktree has the branch as it is (not made from {base})."));
    }
    let kind = match o.owner_kind.as_str() {
        k @ ("person" | "agent" | "thread") => k.to_string(),
        _ => "agent".to_string(),
    };
    let it = Item {
        id: new_id(e, &p.id, &branch),
        project: p.id.clone(),
        path: norm(&wt),
        branch: Some(branch.clone()),
        env: env.clone(),
        base: Some(base.clone()),
        owner: if o.owner.trim().is_empty() { kind.clone() } else { o.owner.trim().to_string() },
        owner_kind: kind,
        origin: "forge".into(),
        source: "forge".into(),
        instance: None,
        created_at: store::now(),
        check: Value::Null,
        merged_at: None,
        // Where the branch started: it counts as merged only once it moved and is in its base.
        merge: json!({"start": sha(&top, &branch)}),
        handoff: Value::Null,
    };
    if let Err(x) = insert(e, &it) {
        git(&top, &["worktree", "remove", &wt_s]);
        if !exists {
            git(&top, &["branch", "-D", &branch]);
        }
        return Err(x);
    }
    drop(_g);
    // Its own ports and database tenant (an instance); the worktree stays usable without one.
    let mut instance = None;
    match instances::create(e, &p.id, instances::Source::Path(wt_s.clone())) {
        Ok(v) => {
            instance = v["id"].as_str().map(String::from);
            let _ = e.store.with(|c| c.execute("UPDATE worktree_items SET instance_id=? WHERE id=?", rusqlite::params![instance, it.id]));
            notes.extend(v["notes"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)));
        }
        Err(x) => notes.push(format!("It has no ports or database of its own yet: {x}")),
    }
    let folder = if rel == "." { wt.clone() } else { wt.join(&rel) };
    if let Some(n) = seed(e, &s, instance.as_deref(), &folder) {
        notes.push(n);
    }
    e.store.add_event("worktree.created", Some(&p.id), Some(&format!("worktree:{}", it.id)), &format!("{} got worktree {branch} from {base} (owner {})", p.name, it.owner));
    e.bump();
    let mut v = view(e, &item(e, &it.id)?, &s, false);
    v["notes"] = json!(notes);
    Ok(v)
}

// seeded databases ---------------------------------------------------------------------------------------------------

/// Fills a new worktree's own database: from a checkpoint's dump (`seed_from_checkpoint`) or the config's
/// `seed_script`, run in the worktree with the instance's own values (the database URLs Forge wrote for it). A note
/// for the answer; None when nothing is configured.
fn seed(e: &Engine, s: &Settings, instance: Option<&str>, folder: &Path) -> Option<String> {
    if s.seed_from_checkpoint {
        return Some(match seed_from_checkpoint(e, instance) {
            Ok(m) => m,
            Err(m) => format!("Its database wasn't seeded from a checkpoint: {m}"),
        });
    }
    if s.seed_script.is_empty() {
        return None;
    }
    let mut vals = BTreeMap::new();
    if let Some(id) = instance
        && let Some(p) = e.store.project(id)
    {
        vals = e.vault.values(&format!("instance:{id}"), &p.run_env).unwrap_or_default();
    }
    let r = platform::shell_for(&s.seed_script, folder).and_then(|mut c| {
        c.current_dir(folder).envs(vals);
        crate::supervisor::run_capture(&mut c, Duration::from_secs(600))
    });
    Some(match r {
        Ok((0, _)) => format!("Seeded its database with {}.", s.seed_script),
        Ok((code, o)) => format!("The seed script {} failed (exit {code}): {}", s.seed_script, last(&o)),
        Err(x) => format!("The seed script {} couldn't run: {x}", s.seed_script),
    })
}

/// Restores the parent project's newest checkpoint with a Postgres copy into the instance's own tenant (the
/// checkpoints package).
fn seed_from_checkpoint(e: &Engine, instance: Option<&str>) -> Result<String, String> {
    let id = instance.ok_or("the worktree has no database of its own")?;
    let parent = instances::get(e, id).map(|i| i.parent).ok_or("the worktree has no database of its own")?;
    crate::packages::checkpoints::seed_database(e, &parent, id)
}

// status -------------------------------------------------------------------------------------------------------------

fn running(e: &Engine, project: &str) -> bool {
    e.store.services(Some(project)).iter().any(|s| e.sup.status(project, &s.name).is_some_and(|st| matches!(st.state, crate::supervisor::State::Running | crate::supervisor::State::Starting)))
}

/// Whether the branch is in its base: merged by Forge (and not moved since), or no commits of its own left while it
/// has moved since Forge made it (a Forge row) or the base moved past it (an adopted one). A fresh branch with no
/// commits yet is not merged.
fn merged(top: &Path, it: &Item) -> bool {
    let (Some(b), Some(base)) = (&it.branch, &it.base) else { return false };
    let tip = sha(top, b);
    if it.merged_at.is_some() && it.merge["tip"].as_str().is_some_and(|t| tip.as_deref() == Some(t)) {
        return true;
    }
    if !has_branch(top, base) {
        return false;
    }
    let Some((behind, ahead)) = left_right(top, base, b) else { return false };
    if ahead > 0 {
        return false;
    }
    match it.merge["start"].as_str() {
        Some(start) => tip.as_deref() != Some(start),
        None => it.origin == "adopted" && behind > 0,
    }
}

/// A worktree as `worktrees` and the window show it. `quick`: no `git status` (the bulk paths).
pub fn view(e: &Engine, it: &Item, s: &Settings, quick: bool) -> Value {
    let dir = PathBuf::from(&it.path);
    let exists = dir.is_dir();
    let top = e.store.project(&it.project).and_then(|p| repo(&p).ok()).map(|x| x.0).unwrap_or_else(|| dir.clone());
    let mut v = json!({
        "id": it.id, "project": it.project, "path": it.path, "branch": it.branch, "env": it.env, "base": it.base,
        "owner": it.owner, "ownerKind": it.owner_kind, "origin": it.origin, "source": it.source, "instance": it.instance,
        "createdAt": it.created_at, "check": it.check, "mergedAt": it.merged_at, "merge": it.merge, "handoff": it.handoff,
        "exists": exists,
    });
    v["running"] = json!(it.instance.as_deref().is_some_and(|i| running(e, i)));
    if let (Some(b), Some(base)) = (&it.branch, &it.base) {
        if let Some((behind, ahead)) = left_right(&top, base, b) {
            v["ahead"] = json!(ahead);
            v["behind"] = json!(behind);
        }
        if let Some(up) = out(&top, &["rev-parse", "--abbrev-ref", "--symbolic-full-name", &format!("{b}@{{upstream}}")]).filter(|x| !x.is_empty()) {
            let (rb, ra) = left_right(&top, &up, b).unwrap_or((0, 0));
            v["remote"] = json!({"upstream": up, "ahead": ra, "behind": rb});
        }
        if let Some(l) = out(&top, &["log", "-1", "--format=%H%x1f%ct%x1f%an%x1f%s", b]) {
            let f: Vec<&str> = l.split('\u{1f}').collect();
            let at: i64 = f.get(1).and_then(|x| x.parse().ok()).unwrap_or(0);
            v["lastCommit"] = json!({"sha": f.first(), "at": at * 1000, "author": f.get(2), "subject": f.get(3)});
            let age_days = (store::now() / 1000 - at).max(0) as u64 / 86400;
            v["ageDays"] = json!(age_days);
            v["stale"] = json!(at > 0 && age_days >= s.stale_after_days);
        }
        v["merged"] = json!(merged(&top, it));
    }
    if exists && !quick {
        v["dirty"] = json!(dirty_count(&dir));
    }
    v
}

/// Every worktree (of a project, or all), with status; scanned first when asked.
pub fn list(e: &Engine, project: Option<&str>) -> R<Value> {
    let p = project.map(|id| main_project(e, id)).transpose()?;
    let mut by: BTreeMap<String, Settings> = BTreeMap::new();
    let all = items(e, p.as_ref().map(|x| x.id.as_str()));
    for it in &all {
        by.entry(it.project.clone()).or_insert_with(|| settings(e, e.store.project(&it.project).as_ref()));
    }
    // Each view runs a few git commands: several worktrees at once (137 of them took 25 s one by one).
    let v = crate::packages::git::sync::par_map(&all, |it| view(e, it, &by[&it.project], false));
    let mut out = json!({"worktrees": v});
    if let Some(p) = &p {
        let s = settings(e, Some(p));
        out["project"] = json!({"id": p.id, "name": p.name, "baseBranches": s.base_branches, "maxWorktrees": s.max_worktrees, "staleAfterDays": s.stale_after_days, "mergeMode": s.merge_mode, "config": config::project_path(Path::new(&p.path), NAME)});
    } else {
        out["projects"] = json!(by.iter().map(|(id, s)| json!({"id": id, "name": e.store.project(id).map(|p| p.name), "baseBranches": s.base_branches, "maxWorktrees": s.max_worktrees})).collect::<Vec<_>>());
    }
    Ok(out)
}

// QA check -----------------------------------------------------------------------------------------------------------

/// Runs one command in a folder: (exit code, output). Tests swap it (`set_runner`).
pub type Runner = fn(&str, &Path) -> (i32, String);

static RUNNER: Mutex<Option<Runner>> = Mutex::new(None);

#[cfg(test)]
pub fn set_runner(r: Option<Runner>) {
    *RUNNER.lock().unwrap() = r;
}

fn run(cmd: &str, dir: &Path) -> (i32, String) {
    if let Some(r) = *RUNNER.lock().unwrap_or_else(|x| x.into_inner()) {
        return r(cmd, dir);
    }
    crate::engine::run_once(cmd, dir, Duration::from_secs(30 * 60)).unwrap_or_else(|x| (-1, x))
}

/// The commands Check runs: the config's `check_commands`, else what the folder's stack says.
pub fn check_commands(s: &Settings, dir: &Path) -> Vec<String> {
    if !s.check_commands.is_empty() {
        return s.check_commands.clone();
    }
    let has = |f: &str| dir.join(f).is_file();
    let mut v = vec![];
    if let Ok(t) = std::fs::read_to_string(dir.join("package.json"))
        && let Ok(j) = serde_json::from_str::<Value>(&t)
    {
        let pm = if has("pnpm-lock.yaml") {
            "pnpm"
        } else if has("yarn.lock") {
            "yarn"
        } else if has("bun.lockb") || has("bun.lock") {
            "bun"
        } else {
            "npm"
        };
        for k in ["lint", "typecheck", "test"] {
            if j["scripts"][k].as_str().is_some_and(|x| !x.contains("no test specified")) {
                v.push(if k == "test" && pm == "npm" { "npm test".to_string() } else { format!("{pm} run {k}") });
            }
        }
    }
    if has("Cargo.toml") {
        v.push("cargo test".into());
    }
    if has("go.mod") {
        v.push("go test ./...".into());
    }
    if has("pyproject.toml") || has("pytest.ini") || has("setup.py") {
        v.push("python -m pytest".into());
    }
    if v.is_empty() && std::fs::read_to_string(dir.join("Makefile")).is_ok_and(|m| m.lines().any(|l| l.starts_with("test:"))) {
        v.push("make test".into());
    }
    v
}

/// The folder a worktree's project lives in (the monorepo folder inside it, or its root).
fn folder_of(e: &Engine, it: &Item) -> PathBuf {
    if let Some(i) = it.instance.as_deref().and_then(|i| e.store.project(i)) {
        return PathBuf::from(i.path);
    }
    let rel = e.store.project(&it.project).and_then(|p| repo(&p).ok()).map(|x| x.1).unwrap_or_else(|| ".".into());
    if rel == "." { PathBuf::from(&it.path) } else { Path::new(&it.path).join(rel) }
}

/// "Check": runs the project's checks in the worktree and records the result on it. `wait`: in this call (else in
/// the background; `worktrees` shows `check.state` running, then passed / failed). `qa_review`: also hands a QA
/// review of the branch to an agent.
pub fn check(e: &Engine, id: &str, wait: bool, qa_review: bool) -> R<Value> {
    let it = item(e, id)?;
    let dir = folder_of(e, &it);
    if !dir.is_dir() {
        return Err(format!("{} is gone: `worktrees` drops it at its next scan.", dir.display()));
    }
    if it.check["state"] == "running" && store::now() - it.check["at"].as_i64().unwrap_or(0) < 30 * 60 * 1000 {
        return Err(format!("{} is being checked already.", it.branch.as_deref().unwrap_or(&it.id)));
    }
    let s = settings(e, e.store.project(&it.project).as_ref());
    let cmds = check_commands(&s, &dir);
    let mut handoff = Value::Null;
    if qa_review {
        handoff = hand_to_agent(e, &it, "qa-review", &qa_brief(&it, &cmds));
    }
    if cmds.is_empty() {
        let v = json!({"state": "no-checks", "at": store::now(), "results": [], "note": "No check commands: set check_commands in .forge/worktrees.md."});
        set_col(e, id, "check_json", &v);
        e.bump();
        return Ok(json!({"id": id, "check": v, "handoff": handoff}));
    }
    set_col(e, id, "check_json", &json!({"state": "running", "at": store::now(), "commands": cmds}));
    e.bump();
    let go = {
        let id = id.to_string();
        move |e: &Engine| {
            let mut results = vec![];
            let mut all = true;
            for c in &cmds {
                let (code, o) = run(c, &dir);
                all &= code == 0;
                results.push(json!({"command": c, "code": code, "ok": code == 0, "tail": last(&o)}));
                if code != 0 {
                    break;
                }
            }
            let v = json!({"state": if all { "passed" } else { "failed" }, "at": store::now(), "results": results});
            set_col(e, &id, "check_json", &v);
            e.store.add_event("worktree.checked", None, Some(&format!("worktree:{id}")), &format!("Check {} for {id}", if all { "passed" } else { "failed" }));
            e.bump();
            v
        }
    };
    if wait {
        let v = go(e);
        return Ok(json!({"id": id, "check": v, "handoff": handoff}));
    }
    let h = e.clone();
    std::thread::spawn(move || {
        go(&h);
    });
    Ok(json!({"id": id, "check": {"state": "running"}, "handoff": handoff, "note": "Running in the background: worktrees shows the result."}))
}

fn qa_brief(it: &Item, cmds: &[String]) -> String {
    format!(
        "QA review of branch {b} (worktree {p}) before it is merged into {base}.\n- [ ] Read the diff: git diff {base}...{b}\n- [ ] Run the checks: {c}\n- [ ] Try the change in its own instance (start it with Forge's start tool)\n- [ ] Report what is wrong or say it is ready to merge (the person merges it in Forge)",
        b = it.branch.as_deref().unwrap_or("?"),
        p = it.path,
        base = it.base.as_deref().unwrap_or("its base"),
        c = if cmds.is_empty() { "none configured".to_string() } else { cmds.join(" && ") },
    )
}

/// Hands work on a worktree to an agent (a QA review, merge conflicts): records the request on the worktree (the
/// window shows it with "Copy brief") and an event. With the agents package installed it is also a `qa` /
/// `merge_conflict` agent job (T3 Code / Claude Code, per its workflow settings): `job`, `thread` on the handoff.
pub fn hand_to_agent(e: &Engine, it: &Item, kind: &str, brief: &str) -> Value {
    let mut agent = crate::ext::setup::agent::preferred(e).map(|a| format!("{a:?}"));
    let (mut job, mut thread, mut error) = (Value::Null, Value::Null, Value::Null);
    if crate::packages::installed(e, "agents") {
        use crate::packages::agents::{AgentJob, JobKind, request_agent};
        let k = if kind == "conflicts" { JobKind::MergeConflict } else { JobKind::Qa };
        let title = format!("{} of {}", if kind == "conflicts" { "Merge conflicts" } else { "QA review" }, it.branch.as_deref().unwrap_or(&it.id));
        let mut j = AgentJob::new(k, Some(&it.project), &title, brief);
        j.source = NAME.into();
        match request_agent(e, j) {
            Ok(v) => {
                agent = v["tool"].as_str().and_then(crate::packages::agents::launch::Tool::parse).map(|t| t.label().to_string()).or(agent);
                job = v["id"].clone();
                thread = v["thread"].clone();
            }
            Err(x) => error = json!(x),
        }
    }
    let v = json!({"kind": kind, "brief": brief, "at": store::now(), "agent": agent, "thread": thread, "job": job, "error": error, "checklist": crate::packages::setup::checklist(brief)});
    set_col(e, &it.id, "handoff_json", &v);
    e.store.add_event("worktree.agent-requested", Some(&it.project), Some(&format!("worktree:{}", it.id)), &format!("{kind} of {} handed to an agent", it.branch.as_deref().unwrap_or(&it.id)));
    e.bump();
    v
}

// merge --------------------------------------------------------------------------------------------------------------

struct Ctx {
    top: PathBuf,
    branch: String,
    base: String,
}

fn ctx(e: &Engine, it: &Item) -> R<Ctx> {
    let p = main_project(e, &it.project)?;
    let (top, _) = repo(&p)?;
    let branch = it.branch.clone().ok_or_else(|| format!("{} is on no branch (detached), so it can't be merged.", it.path))?;
    let base = it.base.clone().or_else(|| settings(e, Some(&p)).base_for(&it.env)).ok_or("no base branch is set")?;
    if !ensure_local_base(&top, &base) {
        return Err(format!("{} has no branch {base} to merge into: set base_branches in .forge/worktrees.md.", p.name));
    }
    if !has_branch(&top, &branch) {
        return Err(format!("the branch {branch} is gone."));
    }
    Ok(Ctx { top, branch, base })
}

/// What a merge would do, changing nothing: commits, diff stats and conflicts (`git merge-tree --write-tree`).
pub fn preview(e: &Engine, id: &str) -> R<Value> {
    let it = item(e, id)?;
    let c = ctx(e, &it)?;
    preview_of(&c, &it)
}

fn preview_of(c: &Ctx, it: &Item) -> R<Value> {
    let range = format!("{}...{}", c.base, c.branch);
    let (behind, ahead) = left_right(&c.top, &c.base, &c.branch).unwrap_or((0, 0));
    let mut files = vec![];
    let (mut ins, mut del) = (0u64, 0u64);
    for l in out(&c.top, &["diff", "--numstat", &range]).unwrap_or_default().lines() {
        let f: Vec<&str> = l.splitn(3, '\t').collect();
        if f.len() == 3 {
            let (a, d) = (f[0].parse().unwrap_or(0), f[1].parse().unwrap_or(0));
            ins += a;
            del += d;
            files.push(json!({"path": f[2], "insertions": a, "deletions": d}));
        }
    }
    let commits: Vec<Value> = out(&c.top, &["log", "--max-count=50", "--format=%h%x1f%s", &format!("{}..{}", c.base, c.branch)])
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\u{1f}').map(|(h, s)| json!({"sha": h, "subject": s})))
        .collect();
    let (clean, conflicts, tree, note) = match trial_merge(&c.top, &c.base, &c.branch) {
        Ok((clean, conflicts, tree)) => (Some(clean), conflicts, tree, None),
        Err(m) => (None, vec![], None, Some(format!("git couldn't try the merge: {m}"))),
    };
    let dirty = Path::new(&it.path).is_dir().then(|| dirty_count(Path::new(&it.path))).flatten().unwrap_or(0);
    Ok(json!({
        "id": it.id, "branch": c.branch, "base": c.base, "ahead": ahead, "behind": behind, "commits": commits,
        "files": files.len(), "insertions": ins, "deletions": del, "changed": files,
        "clean": clean, "conflicts": conflicts, "tree": tree, "note": note, "uncommitted": dirty,
        "nothingToMerge": ahead == 0,
    }))
}

/// Tries merging `branch` into `base` without touching any folder of the person's: (clean, conflicting files, the
/// merged tree). `git merge-tree --write-tree` (git 2.38+); older git: a merge in a scratch worktree of Forge's own
/// (detached, under the system temp folder), thrown away after.
fn trial_merge(top: &Path, base: &str, branch: &str) -> R<(bool, Vec<String>, Option<String>)> {
    let (code, o) = git(top, &["merge-tree", "--write-tree", "--name-only", "--no-messages", base, branch]);
    let first = || o.lines().next().map(|x| x.trim().to_string()).filter(|x| x.len() >= 40 && x.chars().all(|c| c.is_ascii_hexdigit()));
    match code {
        0 if first().is_some() => return Ok((true, vec![], first())),
        1 if first().is_some() => return Ok((false, o.lines().skip(1).map(str::trim).filter(|x| !x.is_empty()).map(String::from).collect(), first())),
        _ => {}
    }
    let scratch = std::env::temp_dir().join(format!("{TRIAL}{}-{}", std::process::id(), store::now()));
    let s = scratch.to_string_lossy().replace('\\', "/");
    let (code, o) = git(top, &["worktree", "add", "--detach", &s, base]);
    if code != 0 {
        return Err(last(&o));
    }
    let (code, _) = git(&scratch, &["merge", "--no-commit", "--no-ff", branch]);
    let r = if code == 0 {
        Ok((true, vec![], out(&scratch, &["write-tree"])))
    } else {
        let files: Vec<String> = out(&scratch, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default().lines().map(String::from).collect();
        if files.is_empty() { Err("the trial merge failed".to_string()) } else { Ok((false, files, None)) }
    };
    git(&scratch, &["merge", "--abort"]);
    // Forge's own scratch folder: forced, nothing of anyone's is in it.
    git(top, &["worktree", "remove", "--force", &s]);
    let _ = std::fs::remove_dir_all(&scratch);
    git(top, &["worktree", "prune"]);
    r
}

/// Scratch worktrees of `trial_merge` start so (the scan never adopts them).
const TRIAL: &str = "forge-trial-merge-";

/// Before a merge moves a base branch: a checkpoint of where it was. With the checkpoints package (and checkpoints on
/// for the project): one of its checkpoints (files, databases), plus the base's commit. Without it: a ref
/// `refs/forge/checkpoints/<base>-<ms>` (`git update-ref` it back to undo).
pub fn checkpoint_before(e: &Engine, project: &str, top: &Path, base: &str) -> Value {
    let Some(s) = sha(top, base) else { return Value::Null };
    if let Ok(Some(cp)) = crate::packages::checkpoints::checkpoint_before(e, project, &format!("merging into {base}"))
        && let Some(id) = cp["id"].as_str()
    {
        return json!({"checkpoint": id, "sha": s});
    }
    let name = format!("refs/forge/checkpoints/{}-{}", store::slug(base), store::now());
    if ok(top, &["update-ref", &name, &s]) { json!({"ref": name, "sha": s}) } else { Value::Null }
}

/// Opens a pull / merge request of the branch into its base on the repo's host, through the git package (it pushes
/// the branch first when the remote lacks it; never forced). Title: the branch's last commit.
pub fn open_pr(e: &Engine, it: &Item) -> R<Value> {
    let c = ctx(e, it)?;
    if !crate::packages::installed(e, "git") {
        return Err(format!("Opening a pull request needs the git package. Push {} and open the request into {} on the host.", c.branch, c.base));
    }
    let p = main_project(e, &it.project)?;
    let (_, rel) = repo(&p)?;
    let title = out(&c.top, &["log", "-1", "--format=%s", &c.branch]).unwrap_or_else(|| c.branch.clone());
    let a = json!({"head": c.branch, "base": c.base, "title": title, "repo": if rel == "." { Value::Null } else { json!(rel) },
        "body": format!("From Forge worktree `{}`.", it.id)});
    let v = crate::packages::git::sync::create_pr(e, crate::packages::git::http(), &p, &a)?;
    Ok(json!({"id": it.id, "branch": c.branch, "base": c.base, "pr": v["pr"], "account": v["account"]}))
}

/// Marks a worktree ready to merge (an agent finished on it and its checks passed): the phone's "waiting for a
/// merge" and the window show it.
pub fn mark_ready(e: &Engine, id: &str) -> R<()> {
    let it = item(e, id)?;
    let mut v = if it.check.is_object() { it.check.clone() } else { json!({}) };
    v["ready"] = json!(store::now());
    set_col(e, id, "check_json", &v);
    e.store.add_event("worktree.ready", Some(&it.project), Some(&format!("worktree:{id}")), &format!("{} is ready to merge", it.branch.as_deref().unwrap_or(id)));
    e.bump();
    Ok(())
}

pub struct MergeOpts {
    pub mode: String,
    /// Hand a conflict to an agent.
    pub hand_conflicts: bool,
    /// Remove the worktree, its instance and branch after each merge.
    pub cleanup: bool,
}

/// Merges worktrees into their base branches in the order given, stopping at the first that can't (conflicts,
/// uncommitted base, a failure). Never pushes. The caller has the person's approval (MCP: `worktree_merge` asks).
pub fn merge(e: &Engine, ids: &[String], o: &MergeOpts) -> R<Value> {
    if ids.is_empty() {
        return Err("give at least one worktree id".into());
    }
    if o.mode == "pr" {
        let mut v = vec![];
        for id in ids {
            let it = item(e, id)?;
            v.push(match open_pr(e, &it) {
                Ok(x) => x,
                Err(m) => json!({"id": id, "error": m}),
            });
        }
        return Ok(json!({"pullRequests": v}));
    }
    if !MODES.contains(&o.mode.as_str()) {
        return Err(format!("mode is one of {} or pr", MODES.join(", ")));
    }
    let mut merged = vec![];
    for id in ids {
        let it = item(e, id)?;
        match merge_one(e, &it, &o.mode) {
            Ok(mut v) => {
                if o.cleanup {
                    v["cleanup"] = remove(e, id, RemoveOpts { delete_branch: true }).unwrap_or_else(|m| json!({"error": m}));
                }
                merged.push(v);
            }
            Err((m, conflicts)) => {
                let handoff = if o.hand_conflicts && !conflicts.is_empty() {
                    let brief = format!(
                        "Merge conflicts: branch {b} into {base}.\nConflicting files: {f}\n- [ ] In the worktree {p}, merge {base} into {b} (git merge {base}) and resolve the conflicts\n- [ ] Run the project's checks\n- [ ] Commit the resolution on {b}; the person merges it in Forge",
                        b = it.branch.as_deref().unwrap_or("?"),
                        base = it.base.as_deref().unwrap_or("?"),
                        f = conflicts.join(", "),
                        p = it.path,
                    );
                    hand_to_agent(e, &it, "conflicts", &brief)
                } else {
                    Value::Null
                };
                let rest: Vec<&String> = ids.iter().skip_while(|x| *x != id).skip(1).collect();
                return Ok(json!({"merged": merged, "stoppedAt": id, "error": m, "conflicts": conflicts, "handoff": handoff, "notMerged": rest}));
            }
        }
    }
    Ok(json!({"merged": merged}))
}

type MergeErr = (String, Vec<String>);

fn merge_one(e: &Engine, it: &Item, mode: &str) -> Result<Value, MergeErr> {
    let plain = |m: String| (m, vec![]);
    let _g = lock();
    let c = ctx(e, it).map_err(plain)?;
    let pv = preview_of(&c, it).map_err(plain)?;
    if pv["nothingToMerge"] == true {
        return Err(plain(format!("{} has no commits that {} lacks: nothing to merge.", c.branch, c.base)));
    }
    if pv["clean"] == false {
        let files: Vec<String> = pv["conflicts"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
        return Err((format!("{} conflicts with {} in {}: resolve them on the branch (or hand them to an agent), then merge again.", c.branch, c.base, files.join(", ")), files));
    }
    let at = checked_out_at(&c.top, &c.base);
    if let Some(p) = &at
        && dirty_count(p).unwrap_or(1) > 0
        && out(p, &["status", "--porcelain", "--untracked-files=no"]).is_none_or(|s| !s.is_empty())
    {
        return Err(plain(format!("{} is checked out at {} with uncommitted changes: commit or stash them there first.", c.base, p.display())));
    }
    let checkpoint = checkpoint_before(e, &it.project, &c.top, &c.base);
    let old = sha(&c.top, &c.base).ok_or_else(|| plain(format!("{} has no commit", c.base)))?;
    let msg = format!("Merge {} into {} (Forge)", c.branch, c.base);
    let fail = |what: &str, o: &str| plain(format!("{what} failed: {}", last(o)));
    match (mode, &at) {
        ("rebase", _) => {
            let w = Path::new(&it.path);
            if !w.is_dir() || dirty_count(w).unwrap_or(1) > 0 {
                return Err(plain(format!("{} has uncommitted changes (or is gone): a rebase needs a clean worktree.", it.path)));
            }
            let (code, o) = git(w, &["rebase", &c.base]);
            if code != 0 {
                git(w, &["rebase", "--abort"]);
                return Err(fail("git rebase", &o));
            }
            let tip = sha(&c.top, &c.branch).unwrap_or_default();
            let (code, o) = match &at {
                Some(p) => git(p, &["merge", "--ff-only", &c.branch]),
                None => git(&c.top, &["update-ref", &format!("refs/heads/{}", c.base), &tip, &old]),
            };
            if code != 0 {
                return Err(fail("fast-forward", &o));
            }
        }
        ("merge", Some(p)) => {
            let (code, o) = git(p, &["merge", "--no-ff", "--no-edit", "-m", &msg, &c.branch]);
            if code != 0 {
                git(p, &["merge", "--abort"]);
                return Err(fail("git merge", &o));
            }
        }
        ("squash", Some(p)) => {
            let (code, o) = git(p, &["merge", "--squash", &c.branch]);
            if code != 0 {
                git(p, &["reset", "--merge"]);
                return Err(fail("git merge --squash", &o));
            }
            let (code, o) = git(p, &["commit", "--no-verify", "-m", &format!("{} (squashed by Forge)", c.branch)]);
            if code != 0 {
                git(p, &["reset", "--merge"]);
                return Err(fail("git commit", &o));
            }
        }
        (m, None) => {
            // The base isn't checked out anywhere: the merged tree as a commit, the branch moved only if it is
            // still where the preview saw it.
            let tree = pv["tree"].as_str().ok_or_else(|| plain("git couldn't compute the merged tree".into()))?;
            let tip = sha(&c.top, &c.branch).unwrap_or_default();
            let args: Vec<&str> = if m == "merge" { vec!["commit-tree", tree, "-p", &old, "-p", &tip, "-m", &msg] } else { vec!["commit-tree", tree, "-p", &old, "-m", &msg] };
            let (code, o) = git(&c.top, &args);
            if code != 0 {
                return Err(fail("git commit-tree", &o));
            }
            let new = o.trim().to_string();
            let (code, o) = git(&c.top, &["update-ref", &format!("refs/heads/{}", c.base), &new, &old]);
            if code != 0 {
                return Err(fail("git update-ref", &o));
            }
        }
        _ => return Err(plain(format!("unknown mode {mode}"))),
    }
    let new = sha(&c.top, &c.base).unwrap_or_default();
    let tip = sha(&c.top, &c.branch).unwrap_or_default();
    let rec = json!({"start": it.merge["start"], "mode": mode, "into": c.base, "from": old, "to": new, "tip": tip, "checkpoint": checkpoint, "files": pv["files"], "commits": pv["ahead"]});
    let now = store::now();
    let _ = e.store.with(|cn| cn.execute("UPDATE worktree_items SET merged_at=?, merge_json=? WHERE id=?", rusqlite::params![now, rec.to_string(), it.id]));
    e.store.add_event("worktree.merged", Some(&it.project), Some(&format!("worktree:{}", it.id)), &format!("{} merged into {} ({mode})", c.branch, c.base));
    e.bump();
    Ok(json!({"id": it.id, "branch": c.branch, "base": c.base, "mode": mode, "commit": new, "checkpoint": checkpoint}))
}

// remove -------------------------------------------------------------------------------------------------------------

pub struct RemoveOpts {
    /// Delete the branch too when it is merged (never one that isn't).
    pub delete_branch: bool,
}

/// Removes a worktree: its instance (stopped, ports freed, its own database dropped), its folder (only when it has
/// no uncommitted changes: never forced), its branch when merged, and Forge's row.
pub fn remove(e: &Engine, id: &str, o: RemoveOpts) -> R<Value> {
    let it = item(e, id)?;
    let _g = lock();
    let mut done = vec![];
    let top = e.store.project(&it.project).and_then(|p| repo(&p).ok()).map(|x| x.0);
    let dir = Path::new(&it.path);
    if dir.is_dir()
        && let Some(n) = dirty_count(dir)
        && n > 0
    {
        return Err(format!("{} has {n} uncommitted change{}: commit or discard them there first. Forge never removes work.", it.path, if n == 1 { "" } else { "s" }));
    }
    if let Some(iid) = &it.instance
        && let Some(ip) = e.store.project(iid)
    {
        let r = instances::remove(e, iid, instances::RemoveOpts { drop_database: true, confirm: Some(ip.name.clone()), remove_worktree: true, reason: Some(format!("worktree {} removed", it.id)) })
            .or_else(|_| instances::remove(e, iid, instances::RemoveOpts { drop_database: false, confirm: None, remove_worktree: true, reason: Some(format!("worktree {} removed", it.id)) }))
            .map_err(|(_, m)| m)?;
        done.extend(r["done"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).filter(|x| !x.starts_with("Kept the branch")));
    }
    if let Some(top) = &top {
        if dir.is_dir() {
            let (code, out) = git(top, &["worktree", "remove", &it.path]);
            if code != 0 {
                return Err(format!("git worktree remove failed: {}", last(&out)));
            }
            done.push(format!("Removed the worktree {}", it.path));
        }
        git(top, &["worktree", "prune"]);
        if let Some(b) = &it.branch {
            let is_merged = merged(top, &it);
            let forge_merged = it.merged_at.is_some() && it.merge["tip"].as_str().is_some_and(|t| sha(top, b).as_deref() == Some(t));
            if !has_branch(top, b) {
            } else if !o.delete_branch {
                done.push(format!("Kept the branch {b}"));
            } else if is_merged || forge_merged {
                // A squash or rebase merge leaves a branch git doesn't see as merged: Forge recorded its tip.
                let (code, out) = git(top, &["branch", if forge_merged { "-D" } else { "-d" }, b]);
                done.push(if code == 0 { format!("Deleted the merged branch {b}") } else { format!("Kept the branch {b}: {}", last(&out)) });
            } else {
                done.push(format!("Kept the branch {b}: it isn't merged into {}", it.base.as_deref().unwrap_or("its base")));
            }
        }
    }
    delete_row(e, id);
    e.store.add_event("worktree.removed", Some(&it.project), Some(&format!("worktree:{id}")), &format!("Removed worktree {}", it.branch.as_deref().unwrap_or(id)));
    e.bump();
    Ok(json!({"removed": id, "done": done}))
}

/// Bulk cleanup of a project's (or every project's) worktrees: `merged` or `stale` ones. Each is removed as `remove`
/// would (one with changes stays, with the reason).
pub fn cleanup(e: &Engine, project: Option<&str>, what: &str) -> R<Value> {
    if !matches!(what, "merged" | "stale") {
        return Err("what is merged or stale".into());
    }
    let p = project.map(|id| main_project(e, id)).transpose()?;
    let (mut removed, mut kept) = (vec![], vec![]);
    for it in items(e, p.as_ref().map(|x| x.id.as_str())) {
        let s = settings(e, e.store.project(&it.project).as_ref());
        let v = view(e, &it, &s, true);
        let pick = if what == "merged" { v["merged"] == true } else { v["stale"] == true && v["merged"] != true };
        if !pick {
            continue;
        }
        match remove(e, &it.id, RemoveOpts { delete_branch: what == "merged" }) {
            Ok(r) => removed.push(r),
            Err(m) => kept.push(json!({"id": it.id, "why": m})),
        }
    }
    Ok(json!({"removed": removed, "kept": kept}))
}

/// The ids an MCP / CLI call names: `id` or `ids`.
pub fn ids_of(a: &Value) -> Vec<String> {
    let mut v: Vec<String> = a.get("ids").and_then(|x| x.as_array()).map(|x| x.iter().filter_map(|y| y.as_str().map(String::from)).collect()).unwrap_or_default();
    if let Some(i) = a.get("id").and_then(|x| x.as_str()).filter(|x| !x.is_empty()) {
        v.insert(0, i.to_string());
    }
    v
}
