//! Bring your projects: from N projects already on this computer to a daily Forge loop.
//!
//! * Scan (read only): the project folders, the usual code folders of this OS and the recent projects of Claude Code
//!   and the VS Code family. Three levels deep, hidden and build folders skipped, symlinks not followed, a budget per
//!   folder. Git is read from the `.git` files, never run. Results land in `found_projects` as they arrive.
//! * One list: every candidate with what Forge found (stack, parts, databases) and what it will need (tools, setting
//!   names; never values). The ones touched lately are preselected; sibling folders are offered as a group.
//! * Import: a background queue, two projects at a time: add (code index queued), git identity, settings into the
//!   vault, databases planned (made on the first Start), needs checked with one shared tool probe.
//! * Daily loop: what ran last time ("Start them again"), the most recent projects, new projects found later.
//! * Anything Forge can't work out goes to Claude Code or T3 Code with a request Forge writes itself (names only).

use crate::engine::{Engine, R};
use crate::ext::setup::{makeitwork, preflight};
use crate::recents::Recent;
use crate::{platform, scout, store};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};
use tiny_http::Method;

/// Migration `core-bring`. Everything a row shows lives in `info` (JSON), so the columns stay fixed.
pub const SCHEMA: &str = r#"
CREATE TABLE found_projects(
  path TEXT PRIMARY KEY, name TEXT NOT NULL, place TEXT NOT NULL, sources TEXT NOT NULL,
  last_touched INTEGER, first_seen INTEGER NOT NULL, info TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT 'new' CHECK (state IN ('new','seen','ignored','imported'))
);
CREATE INDEX found_projects_state ON found_projects(state);
"#;

const DAY: i64 = 24 * 3600 * 1000;
/// Touched within this many days: preselected.
pub const RECENT_DAYS: i64 = 14;
/// Never preselect more than this.
pub const PRESELECT_CAP: usize = 30;
/// Not touched for this long: "Not used lately".
pub const OLD_DAYS: i64 = 90;
/// The top of a recents list counts as recent.
pub const RECENTS_TOP: usize = 15;
pub const MAX_DEPTH: usize = 3;
const SKIP_MORE: &[&str] = &["node_modules", "Library", "AppData", "Applications", "snap", "go", "miniconda3", "anaconda3", "site-packages"];
const OLD_NAMES: &[&str] = &["archive", "archived", "old", "backup", "backups", "tmp", "temp", "trash"];

fn now() -> i64 {
    store::now()
}

/// `/home/me/code/x` -> `~/code/x`.
pub fn tilde(p: &str) -> String {
    let home = platform::home().to_string_lossy().replace('\\', "/");
    match p.strip_prefix(home.trim_end_matches('/')) {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => p.to_string(),
    }
}

/// A path as Forge stores it: canonical when possible, `/` separators, no `\\?\`.
pub fn norm(p: &Path) -> String {
    let c = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let s = c.to_string_lossy().replace('\\', "/");
    s.strip_prefix("//?/").unwrap_or(&s).to_string()
}

/// The key two paths are the same under (case-insensitive file systems on Windows and macOS).
fn key(p: &str) -> String {
    if cfg!(any(windows, target_os = "macos")) { p.to_lowercase() } else { p.to_string() }
}

fn under(path: &str, dir: &str) -> bool {
    let (p, d) = (key(path), key(dir.trim_end_matches('/')));
    p == d || p.starts_with(&format!("{d}/"))
}

// places -------------------------------------------------------------------------------------------------------------

/// A folder the scan looks in (or offers to).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Place {
    pub path: String,
    pub label: String,
    /// folder (a project folder from Settings) | common (a usual code folder) | recent (parent of a recent project) |
    /// ask (exists, not looked in unless asked: macOS Documents/GitHub) | windows (WSL: the Windows side)
    pub kind: String,
    pub checked: bool,
    pub count: usize,
    pub recent: usize,
}

/// Where to look on this computer: the project folders, the usual code folders under `home`, and (engine in WSL,
/// `windows`) the Windows side's usual folders (slow reads, so only when asked).
pub fn look_in_home(e: &Engine, windows: bool, home: &Path) -> Vec<Place> {
    let mut out: Vec<Place> = vec![];
    let add = |out: &mut Vec<Place>, path: &Path, kind: &str, checked: bool| {
        if !path.is_dir() || platform::is_cloud_synced(path) {
            return;
        }
        let p = norm(path);
        if out.iter().any(|x| key(&x.path) == key(&p)) {
            return;
        }
        out.push(Place { label: tilde(&p), path: p, kind: kind.into(), checked, count: 0, recent: 0 });
    };
    for (_, r) in e.all_roots() {
        add(&mut out, &r, "folder", true);
    }
    for d in platform::common_code_dirs() {
        add(&mut out, &home.join(d), "common", true);
    }
    if cfg!(target_os = "macos") {
        add(&mut out, &home.join("Documents").join("GitHub"), "ask", false);
    }
    if platform::in_wsl() {
        let homes = crate::runtime::windows_homes_from_wsl();
        if windows {
            for h in &homes {
                for d in ["projects", "code", "source/repos", "Documents/GitHub", "repos", "dev"] {
                    add(&mut out, &h.join(d), "windows", true);
                }
            }
        } else if let Some(h) = homes.first() {
            out.push(Place { path: h.to_string_lossy().into_owned(), label: "Your Windows folders".to_string(), kind: "windows".into(), checked: false, count: 0, recent: 0 });
        }
    }
    out
}

// walk ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct Budget {
    pub dirs: usize,
    pub time: Duration,
    pub depth: usize,
}

impl Budget {
    pub fn normal() -> Self {
        Budget { dirs: 20_000, time: Duration::from_secs(4), depth: MAX_DEPTH }
    }
    pub fn deep() -> Self {
        Budget { dirs: 80_000, time: Duration::from_secs(15), depth: MAX_DEPTH + 1 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub path: String,
    /// The place it was found under.
    pub place: String,
    pub worktree_of: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Walked {
    pub found: Vec<Found>,
    pub stopped_early: bool,
    pub dirs: usize,
}

/// What `.git` is: a folder (a repo), a worktree of another repo, a submodule (skipped), or nothing.
#[derive(Debug, PartialEq)]
enum GitKind {
    None,
    Repo,
    Worktree(String),
    Submodule,
}

fn gitdir_of_file(dir: &Path) -> Option<PathBuf> {
    let t = std::fs::read_to_string(dir.join(".git")).ok()?;
    let g = t.lines().find_map(|l| l.trim().strip_prefix("gitdir:"))?.trim();
    let p = PathBuf::from(g);
    Some(if p.is_absolute() { p } else { dir.join(p) })
}

fn git_kind(dir: &Path) -> GitKind {
    let g = dir.join(".git");
    let Ok(m) = std::fs::symlink_metadata(&g) else { return GitKind::None };
    if m.is_dir() {
        return GitKind::Repo;
    }
    let Some(gd) = gitdir_of_file(dir) else { return GitKind::None };
    let s = gd.to_string_lossy().replace('\\', "/");
    if s.contains("/modules/") {
        return GitKind::Submodule;
    }
    match s.split_once("/.git/worktrees/") {
        Some((main, _)) => GitKind::Worktree(main.to_string()),
        None => GitKind::Repo,
    }
}

fn skip_dir(name: &str) -> bool {
    name.starts_with('.') || scout::SKIP_DIRS.contains(&name) || SKIP_MORE.contains(&name) || platform::is_cloud_synced(Path::new(name))
}

/// One place, breadth first: folders that are projects are recorded and not descended into. The place itself is
/// never a project (people keep a repo or a package.json at the top of their code folder): it is always opened.
fn walk_one(place: &Path, budget: Budget) -> Walked {
    let t0 = Instant::now();
    let place_s = norm(place);
    let mut w = Walked::default();
    let mut q: VecDeque<(PathBuf, usize)> = VecDeque::from([(place.to_path_buf(), 0)]);
    while let Some((dir, depth)) = q.pop_front() {
        if w.dirs >= budget.dirs || t0.elapsed() > budget.time {
            w.stopped_early = true;
            break;
        }
        w.dirs += 1;
        let gk = git_kind(&dir);
        if gk == GitKind::Submodule {
            continue;
        }
        if depth > 0 && (gk != GitKind::None || scout::looks_like_project(&dir)) {
            let worktree_of = if let GitKind::Worktree(m) = gk { Some(m) } else { None };
            w.found.push(Found { path: norm(&dir), place: place_s.clone(), worktree_of });
            continue;
        }
        if depth >= budget.depth {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut kids: Vec<PathBuf> = rd
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()))
            .filter(|e| !skip_dir(&e.file_name().to_string_lossy()))
            .map(|e| e.path())
            .collect();
        kids.sort();
        q.extend(kids.into_iter().map(|k| (k, depth + 1)));
    }
    w
}

/// Every place on up to 4 threads; found paths deduplicated (the first, most specific place wins).
pub fn walk(places: &[PathBuf], budget: Budget) -> Walked {
    let chunks: Vec<Vec<PathBuf>> = {
        let n = places.len().clamp(1, 4);
        let mut c: Vec<Vec<PathBuf>> = vec![vec![]; n];
        for (i, p) in places.iter().enumerate() {
            c[i % n].push(p.clone());
        }
        c
    };
    let handles: Vec<_> = chunks.into_iter().map(|ps| std::thread::spawn(move || ps.iter().map(|p| walk_one(p, budget)).collect::<Vec<_>>())).collect();
    let mut all = Walked::default();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for w in handles.into_iter().filter_map(|h| h.join().ok()).flatten() {
        all.dirs += w.dirs;
        all.stopped_early |= w.stopped_early;
        for f in w.found {
            match seen.get(&key(&f.path)) {
                // Keep the deepest place (most specific).
                Some(&i) => {
                    if f.place.len() > all.found[i].place.len() {
                        all.found[i].place = f.place;
                    }
                }
                None => {
                    seen.insert(key(&f.path), all.found.len());
                    all.found.push(f);
                }
            }
        }
    }
    all
}

// git and time, from files ---------------------------------------------------------------------------------------------

fn mtime(p: &Path) -> Option<i64> {
    let t = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as i64)
}

/// The git folder of a repo or worktree, and the shared one (config lives there for worktrees).
fn git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let g = dir.join(".git");
    if g.is_dir() {
        return Some((g.clone(), g));
    }
    let gd = gitdir_of_file(dir)?;
    let common = std::fs::read_to_string(gd.join("commondir")).ok().map(|c| {
        let c = PathBuf::from(c.trim());
        if c.is_absolute() { c } else { gd.join(c) }
    });
    Some((gd.clone(), common.unwrap_or(gd)))
}

/// When the folder was last worked on, and how: `committed` (git's HEAD log moved), `edited` (index or files).
/// Files only, no git process.
pub fn touched_why(dir: &Path) -> Option<(i64, &'static str)> {
    if let Some((gd, common)) = git_dirs(dir) {
        let head = mtime(&gd.join("logs").join("HEAD"));
        let other = [mtime(&gd.join("index")), mtime(&common.join("FETCH_HEAD"))].into_iter().flatten().max();
        return match (head, other) {
            (Some(h), Some(o)) if o > h => Some((o, "edited")),
            (Some(h), _) => Some((h, "committed")),
            (None, Some(o)) => Some((o, "edited")),
            (None, None) => mtime(dir).map(|t| (t, "edited")),
        };
    }
    let top = std::fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_file())).filter_map(|e| mtime(&e.path())).max();
    [mtime(dir), top].into_iter().flatten().max().map(|t| (t, "edited"))
}

pub fn touched(dir: &Path) -> Option<i64> {
    touched_why(dir).map(|x| x.0)
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GitInfo {
    pub is_repo: bool,
    pub remote: Option<String>,
    /// None when detached.
    pub branch: Option<String>,
}

/// A remote URL without its user part: `https://me:ghp_x@github.com/a/b` holds a token, and remotes reach agents
/// (find_projects). scp-style `git@host:path` has no secret and stays.
pub fn safe_remote(url: &str) -> String {
    let Some(i) = url.find("://") else { return url.to_string() };
    let rest = &url[i + 3..];
    let end = rest.find('/').unwrap_or(rest.len());
    match rest[..end].rfind('@') {
        Some(at) => format!("{}{}", &url[..i + 3], &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// Origin's URL from `.git/config` (user part dropped), the branch from `HEAD`.
pub fn git_info(dir: &Path) -> GitInfo {
    let Some((gd, common)) = git_dirs(dir) else { return GitInfo::default() };
    let mut remote = None;
    let mut in_origin = false;
    for l in std::fs::read_to_string(common.join("config")).unwrap_or_default().lines() {
        let t = l.trim();
        if t.starts_with('[') {
            let inner: String = t.trim_matches(['[', ']']).split_whitespace().collect::<Vec<_>>().join(" ");
            in_origin = inner == "remote \"origin\"";
            continue;
        }
        if in_origin
            && let Some((k, v)) = t.split_once('=')
            && k.trim() == "url"
        {
            remote = Some(safe_remote(v.trim()));
        }
    }
    let head = std::fs::read_to_string(gd.join("HEAD")).unwrap_or_default();
    let branch = head.trim().strip_prefix("ref:").map(|r| r.trim().trim_start_matches("refs/heads/").to_string());
    GitInfo { is_repo: true, remote, branch }
}

// candidates -----------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct SvcLite {
    pub name: String,
    pub port: Option<u16>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct ToolNeed {
    pub name: String,
    pub version: Option<String>,
    pub have: Option<String>,
    pub ok: bool,
}

/// One row of the Bring list. Names only: never a setting's value.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Candidate {
    pub path: String,
    pub name: String,
    pub place: String,
    pub parent: String,
    pub sources: Vec<String>,
    pub is_repo: bool,
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub worktree_of: Option<String>,
    pub last_touched: Option<i64>,
    /// committed | edited | claude | vscode | cursor ... (the newest source of `last_touched`)
    pub touched_why: Option<String>,
    /// Best position in a recents list (0 = most recent).
    pub recent_rank: Option<usize>,
    pub stack: String,
    pub framework: Option<String>,
    pub services: Vec<SvcLite>,
    pub databases: Vec<String>,
    pub tools: Vec<ToolNeed>,
    pub env_files: Vec<String>,
    pub missing_settings: Vec<String>,
    pub settings_in_files: usize,
    /// ready | needs-tool | needs-settings | unknown | old
    pub status: String,
    pub preselect: bool,
    pub suggested_group: Option<String>,
    pub ignored: bool,
}

fn looks_old(path: &str, last: Option<i64>, now: i64) -> bool {
    last.is_some_and(|t| now - t > OLD_DAYS * DAY) || path.split('/').any(|c| OLD_NAMES.contains(&c.to_lowercase().as_str()))
}

/// The one phrase a row shows, by priority: old > can't tell > needs a tool > needs settings > ready.
pub fn status_of(c: &Candidate, now: i64) -> &'static str {
    if looks_old(&c.path, c.last_touched, now) {
        "old"
    } else if c.services.is_empty() {
        "unknown"
    } else if c.tools.iter().any(|t| !t.ok) {
        "needs-tool"
    } else if !c.missing_settings.is_empty() {
        "needs-settings"
    } else {
        "ready"
    }
}

/// What one folder is and needs, from its files (and one cached version probe per tool).
pub fn candidate(f: &Found, sources: &[String], recent: Option<(Option<i64>, usize, &str)>, cache: &preflight::ProbeCache) -> Candidate {
    let dir = PathBuf::from(&f.path);
    let sc = scout::scout(&dir);
    let reqs = preflight::derive(&dir).0;
    let names: Vec<String> = reqs.iter().filter(|r| r.kind == "runtime" || r.kind == "tool").map(|r| r.name.clone()).collect();
    let have = cache.versions(&names);
    let tools: Vec<ToolNeed> = reqs
        .iter()
        .filter(|r| r.kind == "runtime" || r.kind == "tool")
        .map(|r| {
            let h = have.get(&r.name).cloned().flatten();
            ToolNeed { ok: h.as_ref().is_some_and(|v| preflight::satisfies(r.version.as_deref(), v)), name: r.name.clone(), version: r.version.clone(), have: h.filter(|v| !v.is_empty()) }
        })
        .collect();
    let with_values = preflight::repo_env_values(&dir);
    let missing_settings: Vec<String> = reqs.iter().filter(|r| r.kind == "secret" && !with_values.contains(&r.name)).map(|r| r.name.clone()).collect();
    let mut databases: Vec<String> = reqs.iter().filter(|r| r.kind == "service").map(|r| r.name.clone()).collect();
    databases.extend(template_names(&dir).iter().filter_map(|n| preflight::database_for(n)).map(String::from));
    databases.sort();
    databases.dedup();
    let gi = git_info(&dir);
    let (mut last, mut why) = touched_why(&dir).map(|(t, w)| (Some(t), Some(w.to_string()))).unwrap_or((None, None));
    if let Some((Some(at), _, src)) = recent
        && last.is_none_or(|l| at > l)
    {
        last = Some(at);
        why = Some(src.to_string());
    }
    let parent = dir.parent().map(norm).unwrap_or_default();
    let mut c = Candidate {
        name: dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| f.path.clone()),
        path: f.path.clone(),
        place: f.place.clone(),
        parent,
        sources: sources.to_vec(),
        is_repo: gi.is_repo,
        remote: gi.remote,
        branch: gi.branch,
        worktree_of: f.worktree_of.clone(),
        last_touched: last,
        touched_why: why,
        recent_rank: recent.map(|r| r.1),
        stack: sc.stack.clone(),
        framework: sc.services.iter().find_map(|s| s.framework.clone()),
        services: sc.services.iter().map(|s| SvcLite { name: s.name.clone(), port: s.port }).collect(),
        databases,
        tools,
        env_files: crate::mcp::env_files(&dir).into_iter().map(|x| x.0).collect(),
        missing_settings,
        settings_in_files: with_values.len(),
        ..Default::default()
    };
    c.status = status_of(&c, now()).into();
    c
}

/// Setting names in the env templates (`.env.example`...): names only.
fn template_names(dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for n in [".env.example", ".env.sample", ".env.template", ".env.dist"] {
        let Ok(t) = std::fs::read_to_string(dir.join(n)) else { continue };
        for l in t.lines() {
            if let Some((k, _)) = l.trim().trim_start_matches("export ").split_once('=')
                && crate::vault::valid_name(k.trim())
            {
                out.insert(k.trim().to_string());
            }
        }
    }
    out
}

/// Checked when not hidden, not a worktree, not old, something Forge can run (a folder with only a README or dotfiles
/// isn't an app), and touched in the last two weeks or high in a recents list; newest first, at most 30.
pub fn preselect(cands: &mut [Candidate], now: i64) {
    let mut idx: Vec<usize> = (0..cands.len())
        .filter(|&i| {
            let c = &cands[i];
            !c.ignored && c.worktree_of.is_none() && !matches!(c.status.as_str(), "old" | "unknown") && (c.last_touched.is_some_and(|t| now - t <= RECENT_DAYS * DAY) || c.recent_rank.is_some_and(|r| r < RECENTS_TOP))
        })
        .collect();
    idx.sort_by_key(|&i| std::cmp::Reverse(cands[i].last_touched.unwrap_or(0)));
    for c in cands.iter_mut() {
        c.preselect = false;
    }
    for i in idx.into_iter().take(PRESELECT_CAP) {
        cands[i].preselect = true;
    }
}

/// 2 to 8 projects under one parent folder that isn't a place itself (or home): offered as one group named after it.
pub fn suggest_groups(cands: &mut [Candidate], places: &[String]) {
    let home = norm(&platform::home());
    let mut by: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, c) in cands.iter().enumerate() {
        if !c.ignored && c.worktree_of.is_none() {
            by.entry(key(&c.parent)).or_default().push(i);
        }
    }
    for c in cands.iter_mut() {
        c.suggested_group = None;
    }
    for (parent, ids) in by {
        if !(2..=8).contains(&ids.len()) || places.iter().any(|p| key(p) == parent) || parent == key(&home) || parent.is_empty() {
            continue;
        }
        let name = Path::new(&cands[ids[0]].parent).file_name().map(|n| store::slug(&n.to_string_lossy())).unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        for i in ids {
            cands[i].suggested_group = Some(name.clone());
        }
    }
}

// found_projects -------------------------------------------------------------------------------------------------------

/// A candidate in the table, keeping its first sighting and state (unless `state` forces one).
pub fn record(e: &Engine, c: &Candidate, state: Option<&str>) {
    let info = serde_json::to_string(c).unwrap_or_default();
    let sources = serde_json::to_string(&c.sources).unwrap_or_default();
    let _ = e.store.with(|db| {
        db.execute(
            "INSERT INTO found_projects(path,name,place,sources,last_touched,first_seen,info,state) VALUES(?1,?2,?3,?4,?5,?6,?7,COALESCE(?8,'new'))
             ON CONFLICT(path) DO UPDATE SET name=excluded.name, place=excluded.place, sources=excluded.sources,
               last_touched=excluded.last_touched, info=excluded.info, state=COALESCE(?8, found_projects.state)",
            rusqlite::params![c.path, c.name, c.place, sources, c.last_touched, now(), info, state],
        )
    });
}

/// (candidate, state, first_seen) for every row.
pub fn rows(e: &Engine) -> Vec<(Candidate, String, i64)> {
    e.store
        .with(|db| {
            let mut st = db.prepare("SELECT info, state, first_seen FROM found_projects")?;
            st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?.collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(i, s, f)| serde_json::from_str::<Candidate>(&i).ok().map(|c| (c, s, f)))
        .collect()
}

pub fn set_state(e: &Engine, paths: &[String], state: &str) {
    for p in paths {
        let _ = e.store.with(|db| db.execute("UPDATE found_projects SET state=? WHERE path=?", rusqlite::params![state, p]));
    }
}

fn state_of(e: &Engine, path: &str) -> Option<String> {
    use rusqlite::OptionalExtension;
    e.store.with(|db| db.query_row("SELECT state FROM found_projects WHERE path=?", [path], |r| r.get(0)).optional()).ok().flatten()
}

fn ignored_folders(e: &Engine) -> Vec<String> {
    e.store.setting("bringIgnoreFolders").and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

fn known_paths(e: &Engine) -> BTreeSet<String> {
    e.store.projects().into_iter().map(|p| key(&p.path)).collect()
}

/// New candidates waiting in Found (not in Forge, not hidden, still on disk).
pub fn found_count(e: &Engine) -> usize {
    let known = known_paths(e);
    let folders = ignored_folders(e);
    rows(e).into_iter().filter(|(c, s, _)| s == "new" && !known.contains(&key(&c.path)) && !folders.iter().any(|f| under(&c.path, f)) && Path::new(&c.path).is_dir()).count()
}

// scan -----------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanView {
    pub id: u64,
    pub running: bool,
    pub places: Vec<Place>,
    pub stopped_early: bool,
    pub started: i64,
    pub finished: Option<i64>,
    pub found: usize,
    pub dirs: usize,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ScanOpts {
    /// Extra folders to look in (the user's "+ Add another folder").
    pub places: Vec<String>,
    pub deep: bool,
    pub windows: bool,
    /// The home whose usual code folders are looked in (tests: a temporary folder).
    #[serde(skip)]
    pub home: Option<PathBuf>,
}

fn scans() -> &'static Mutex<HashMap<PathBuf, ScanView>> {
    static S: OnceLock<Mutex<HashMap<PathBuf, ScanView>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

pub fn scan_view(e: &Engine) -> Option<ScanView> {
    scans().lock().unwrap().get(&e.data).cloned()
}

fn scan_update(e: &Engine, f: impl FnOnce(&mut ScanView)) {
    if let Some(v) = scans().lock().unwrap().get_mut(&e.data) {
        f(v);
    }
}

/// Starts a scan in the background (or returns the running one's id).
pub fn scan(e: &Engine, opts: ScanOpts) -> u64 {
    {
        let mut g = scans().lock().unwrap();
        if let Some(v) = g.get(&e.data).filter(|v| v.running) {
            return v.id;
        }
        let id = g.get(&e.data).map(|v| v.id + 1).unwrap_or(1);
        g.insert(e.data.clone(), ScanView { id, running: true, started: now(), ..Default::default() });
    }
    let me = e.clone();
    std::thread::spawn(move || {
        let rec = crate::recents::all(&platform::home());
        scan_with(&me, &opts, &rec);
    });
    scan_view(e).map(|v| v.id).unwrap_or(0)
}

/// Waits for a scan to finish (MCP, CLI). False when it timed out.
pub fn wait_scan(e: &Engine, timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    while scan_view(e).is_some_and(|v| v.running) {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    true
}

/// The scan itself, synchronous, with the recents given (tests pass fixtures).
pub fn scan_with(e: &Engine, opts: &ScanOpts, recents: &[Recent]) -> ScanView {
    {
        let mut g = scans().lock().unwrap();
        let v = g.entry(e.data.clone()).or_insert_with(|| ScanView { id: 1, started: now(), ..Default::default() });
        v.running = true;
        v.finished = None;
    }
    let mut places = look_in_home(e, opts.windows, &opts.home.clone().unwrap_or_else(platform::home));
    for p in &opts.places {
        let pb = platform::native_path(p);
        if pb.is_dir() {
            let n = norm(&pb);
            match places.iter_mut().find(|x| key(&x.path) == key(&n)) {
                Some(x) => x.checked = true,
                None => places.push(Place { label: tilde(&n), path: n, kind: "folder".into(), checked: true, count: 0, recent: 0 }),
            }
        }
    }
    scan_update(e, |v| v.places = places.clone());
    e.bump();
    let walk_places: Vec<PathBuf> = places.iter().filter(|p| p.checked).map(|p| PathBuf::from(&p.path)).collect();
    let w = walk(&walk_places, if opts.deep { Budget::deep() } else { Budget::normal() });
    let (found, extra_places) = merge(&w.found, recents, &places);
    places.extend(extra_places);
    let known = known_paths(e);
    let todo: Vec<Merged> = found.into_iter().filter(|(f, _, _)| !known.contains(&key(&f.path))).collect();
    // Candidates on 4 threads with one shared probe cache; rows land as they're done.
    let cache = preflight::ProbeCache::default();
    let queue = Arc::new(Mutex::new(todo));
    let out: Arc<Mutex<Vec<Candidate>>> = Default::default();
    let last_bump = Arc::new(Mutex::new(Instant::now()));
    let handles: Vec<_> = (0..4)
        .map(|_| {
            let (q, out, cache, e, lb) = (queue.clone(), out.clone(), cache.clone(), e.clone(), last_bump.clone());
            std::thread::spawn(move || {
                loop {
                    let Some((f, src, rec)) = q.lock().unwrap().pop() else { break };
                    let c = candidate(&f, &src, rec.as_ref().map(|(a, r, s)| (*a, *r, s.as_str())), &cache);
                    // A row the user hid or brought in keeps that state.
                    let st = state_of(&e, &c.path);
                    record(&e, &c, if st.as_deref() == Some("imported") { Some("new") } else { None });
                    out.lock().unwrap().push(c);
                    let mut t = lb.lock().unwrap();
                    if t.elapsed() > Duration::from_millis(250) {
                        *t = Instant::now();
                        e.bump();
                    }
                }
            })
        })
        .collect();
    for h in handles {
        let _ = h.join();
    }
    let cands = std::mem::take(&mut *out.lock().unwrap());
    // Rows this scan no longer finds (moved, deleted, or no longer counted as a project) leave the list; hidden ones
    // stay hidden.
    let seen: BTreeSet<String> = cands.iter().map(|c| key(&c.path)).collect();
    for (c, st, _) in rows(e) {
        if matches!(st.as_str(), "new" | "seen") && !seen.contains(&key(&c.path)) {
            let _ = e.store.with(|db| db.execute("DELETE FROM found_projects WHERE path=?", [&c.path]));
        }
    }
    let n = now();
    for p in places.iter_mut() {
        let mine: Vec<&Candidate> = cands.iter().filter(|c| key(&c.place) == key(&p.path)).collect();
        p.count = mine.len();
        p.recent = mine.iter().filter(|c| c.last_touched.is_some_and(|t| n - t <= RECENT_DAYS * DAY)).count();
    }
    scan_update(e, |v| {
        v.running = false;
        v.finished = Some(now());
        v.places = places.clone();
        v.stopped_early = w.stopped_early;
        v.found = cands.len();
        v.dirs = w.dirs;
    });
    e.bump();
    scan_view(e).unwrap_or_default()
}

type Merged = (Found, Vec<String>, Option<(Option<i64>, usize, String)>);

/// Walked folders plus recents (folders other tools opened lately), deduplicated; recents outside every place bring
/// their parent folder as a new place.
fn merge(walked: &[Found], recents: &[Recent], places: &[Place]) -> (Vec<Merged>, Vec<Place>) {
    let mut out: Vec<Merged> = walked.iter().map(|f| (f.clone(), vec!["folder".to_string()], None)).collect();
    let mut idx: BTreeMap<String, usize> = out.iter().enumerate().map(|(i, x)| (key(&x.0.path), i)).collect();
    let mut extra: Vec<Place> = vec![];
    for r in recents {
        let p = Path::new(&r.path);
        if !p.is_dir() || platform::is_cloud_synced(p) {
            continue;
        }
        let gk = git_kind(p);
        if gk == GitKind::Submodule || (gk == GitKind::None && !scout::looks_like_project(p)) {
            continue;
        }
        let path = norm(p);
        // A code folder itself (Claude Code opened in ~/projects) is not a project.
        if places.iter().any(|pl| under(&pl.path, &path)) {
            continue;
        }
        let src = if r.source == "claude" { "claude" } else { "editor" };
        let i = match idx.get(&key(&path)) {
            Some(&i) => i,
            None => {
                let place = places.iter().chain(extra.iter()).filter(|pl| under(&path, &pl.path)).max_by_key(|pl| pl.path.len()).map(|pl| pl.path.clone());
                let place = match place {
                    Some(pl) => pl,
                    None => {
                        let parent = p.parent().map(norm).unwrap_or_else(|| path.clone());
                        extra.push(Place { label: tilde(&parent), path: parent.clone(), kind: "recent".into(), checked: true, count: 0, recent: 0 });
                        parent
                    }
                };
                let worktree_of = if let GitKind::Worktree(m) = gk { Some(m) } else { None };
                out.push((Found { path: path.clone(), place, worktree_of }, vec![], None));
                idx.insert(key(&path), out.len() - 1);
                out.len() - 1
            }
        };
        let m = &mut out[i];
        if !m.1.iter().any(|s| s == src) {
            m.1.push(src.to_string());
        }
        let better = match &m.2 {
            None => true,
            Some((at, rank, _)) => r.rank < *rank || (r.at.is_some() && r.at > *at),
        };
        if better {
            let at = r.at.max(m.2.as_ref().and_then(|x| x.0));
            m.2 = Some((at, r.rank.min(m.2.as_ref().map(|x| x.1).unwrap_or(usize::MAX)), r.source.to_string()));
        }
    }
    (out, extra)
}

/// GET /api/bring: the list (preselection and groups worked out now, over what is still waiting).
pub fn view(e: &Engine, filter: &str) -> Value {
    let known = known_paths(e);
    let folders = ignored_folders(e);
    let n = now();
    let mut cands: Vec<Candidate> = rows(e)
        .into_iter()
        .filter(|(c, s, _)| s != "imported" && !known.contains(&key(&c.path)) && Path::new(&c.path).is_dir())
        .map(|(mut c, s, _)| {
            c.ignored = s == "ignored" || folders.iter().any(|f| under(&c.path, f));
            c.status = status_of(&c, n).into();
            // Rows stored before remotes were cleaned.
            c.remote = c.remote.as_deref().map(safe_remote);
            c
        })
        .collect();
    cands.sort_by_key(|c| std::cmp::Reverse(c.last_touched.unwrap_or(0)));
    let sv = scan_view(e);
    let place_paths: Vec<String> = sv.as_ref().map(|v| v.places.iter().filter(|p| p.kind != "recent").map(|p| p.path.clone()).collect()).unwrap_or_else(|| e.all_roots().into_iter().map(|(_, p)| norm(&p)).collect());
    preselect(&mut cands, n);
    suggest_groups(&mut cands, &place_paths);
    let is_recent = |c: &Candidate| !c.ignored && (c.preselect || c.last_touched.is_some_and(|t| n - t <= RECENT_DAYS * DAY));
    let needs = |c: &Candidate| !c.ignored && matches!(c.status.as_str(), "needs-tool" | "needs-settings" | "unknown");
    let counts = json!({
        "recent": cands.iter().filter(|c| is_recent(c)).count(),
        "all": cands.iter().filter(|c| !c.ignored).count(),
        "needs": cands.iter().filter(|c| needs(c)).count(),
        "hidden": cands.iter().filter(|c| c.ignored).count(),
    });
    let list: Vec<&Candidate> = cands
        .iter()
        .filter(|c| match filter {
            "all" => !c.ignored,
            "needs" => needs(c),
            "hidden" => c.ignored,
            _ => is_recent(c),
        })
        .collect();
    // Places for the list's groups: the scan's, or (after a restart) the ones the rows name.
    let places: Vec<Place> = match &sv {
        Some(v) if !v.places.is_empty() => v.places.clone(),
        _ => {
            let mut ps: BTreeMap<String, Place> = BTreeMap::new();
            for c in cands.iter().filter(|c| !c.ignored) {
                let p = ps.entry(c.place.clone()).or_insert_with(|| Place { path: c.place.clone(), label: tilde(&c.place), kind: "folder".into(), checked: true, ..Default::default() });
                p.count += 1;
                if c.last_touched.is_some_and(|t| n - t <= RECENT_DAYS * DAY) {
                    p.recent += 1;
                }
            }
            ps.into_values().collect()
        }
    };
    json!({
        "scan": {"running": sv.as_ref().is_some_and(|v| v.running), "places": places, "stoppedEarly": sv.as_ref().is_some_and(|v| v.stopped_early), "finished": sv.as_ref().and_then(|v| v.finished), "scanned": sv.is_some()},
        "candidates": list,
        "counts": counts,
        "preselected": cands.iter().filter(|c| c.preselect).count(),
        "job": current_job(e).map(|j| job_json(&j)),
    })
}

/// Hide (or show again) candidates, or everything under a folder.
pub fn ignore(e: &Engine, paths: &[String], folder: Option<&str>, on: bool) -> R<()> {
    set_state(e, paths, if on { "ignored" } else { "seen" });
    if let Some(f) = folder {
        let f = norm(&platform::native_path(f));
        let mut list = ignored_folders(e);
        list.retain(|x| key(x) != key(&f));
        if on {
            list.push(f.clone());
        } else {
            let under_it: Vec<String> = rows(e).into_iter().filter(|(c, s, _)| s == "ignored" && under(&c.path, &f)).map(|(c, _, _)| c.path).collect();
            set_state(e, &under_it, "seen");
        }
        e.store.set_setting("bringIgnoreFolders", &json!(list))?;
    }
    e.bump();
    Ok(())
}

// import ---------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ImportReq {
    pub paths: Vec<String>,
    /// Group name -> its paths.
    pub groups: BTreeMap<String, Vec<String>>,
    /// Folders to add to the project folders (new projects there are picked up later).
    pub watch_folders: Vec<String>,
    /// Also move their env files into Forge's vault (off unless asked).
    pub move_env: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub path: String,
    pub name: String,
    pub project_id: Option<String>,
    /// waiting | adding | settings | checking | done
    pub step: String,
    /// waiting | working | ready | needs-tool | needs-settings | unknown | failed
    pub status: String,
    pub detail: Option<String>,
    /// Requirement ids that block it (tools, runtimes, Docker): the Install button's.
    pub needs: Vec<String>,
    pub missing_settings: Vec<String>,
    pub databases: Vec<String>,
    pub group: Option<String>,
    pub saved_settings: usize,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub rows: Vec<Row>,
    pub done: bool,
    pub undone: bool,
    pub started: i64,
    pub finished: Option<i64>,
    /// Most rows worked on at once (2 by design).
    pub peak: usize,
    /// Env files moved into the vault, and the moves (one Undo for all of them).
    pub env_moved: usize,
    pub env_ops: Vec<String>,
    /// Folders outside the project folders an agent asked for: not in `rows`, asked of the person instead (the
    /// pending message, or why Forge couldn't ask).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<Value>,
    #[serde(skip)]
    move_env: bool,
    #[serde(skip)]
    active: usize,
    #[serde(skip)]
    data: PathBuf,
}

fn jobs() -> &'static Mutex<BTreeMap<String, Job>> {
    static J: OnceLock<Mutex<BTreeMap<String, Job>>> = OnceLock::new();
    J.get_or_init(Default::default)
}

pub fn job(id: &str) -> Option<Job> {
    jobs().lock().unwrap().get(id).cloned()
}

/// The newest import of this engine.
pub fn current_job(e: &Engine) -> Option<Job> {
    jobs().lock().unwrap().values().filter(|j| j.data == e.data).max_by_key(|j| j.started).cloned()
}

fn with_job(id: &str, f: impl FnOnce(&mut Job)) {
    if let Some(j) = jobs().lock().unwrap().get_mut(id) {
        f(j);
    }
}

fn set_row(e: &Engine, id: &str, i: usize, f: impl FnOnce(&mut Row)) {
    with_job(id, |j| {
        if let Some(r) = j.rows.get_mut(i) {
            f(r);
        }
    });
    e.bump();
}

pub fn summary(j: &Job) -> Value {
    let n = |s: &str| j.rows.iter().filter(|r| r.status == s).count();
    let done = j.rows.iter().filter(|r| r.step == "done").count();
    json!({"total": j.rows.len(), "done": done, "ready": n("ready"), "needsTool": n("needs-tool"), "needsSettings": n("needs-settings"), "unknown": n("unknown"), "failed": n("failed")})
}

pub fn job_json(j: &Job) -> Value {
    let mut v = json!(j);
    v["summary"] = summary(j);
    v
}

/// Brings `req.paths` into Forge on two workers. Paths already in Forge are skipped (a second import is a no-op).
/// From an agent (M6), as `add_project`: a folder outside the project folders is asked of the person (one card for
/// all of them; on Allow Forge brings them in) and not brought in now; folders to watch are the person's only.
pub fn import(e: &Engine, mut req: ImportReq) -> R<String> {
    let known = known_paths(e);
    let mut seen = BTreeSet::new();
    let mut paths: Vec<String> = req
        .paths
        .iter()
        .map(|p| norm(&platform::native_path(p)))
        .filter(|p| Path::new(p).is_dir() && !known.contains(&key(p)) && seen.insert(key(p)))
        .collect();
    let mut approval = None;
    if !crate::authority::is_person() {
        req.watch_folders.clear();
        let outside: Vec<String> = paths.iter().filter(|p| crate::authority::outside_project_folders(e, p).is_some()).cloned().collect();
        if !outside.is_empty() {
            paths.retain(|p| !outside.contains(p));
            approval = Some(ask_outside(e, &outside, &req.groups));
        }
    }
    // Groups: created (or joined) up front, by slug.
    let mut group_of: BTreeMap<String, String> = BTreeMap::new();
    for (name, ps) in &req.groups {
        let mine: Vec<String> = ps.iter().map(|p| norm(&platform::native_path(p))).filter(|p| paths.iter().any(|x| key(x) == key(p)) || known.contains(&key(p))).collect();
        if mine.is_empty() || name.trim().is_empty() {
            continue;
        }
        let g = e.create_group(name.trim(), &[])?;
        for p in mine {
            group_of.insert(key(&p), g.id.clone());
        }
        // Projects already in Forge join too.
        for p in e.store.projects().into_iter().filter(|p| group_of.get(&key(&p.path)) == Some(&g.id)) {
            e.store.update_project_field(&p.id, "group_id", Some(&g.id))?;
        }
    }
    if !req.watch_folders.is_empty() {
        watch(e, &req.watch_folders)?;
    }
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let id = format!("bring-{}-{}", now(), SEQ.fetch_add(1, Ordering::SeqCst));
    let rows: Vec<Row> = paths
        .iter()
        .map(|p| Row {
            name: Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            path: p.clone(),
            step: "waiting".into(),
            status: "waiting".into(),
            group: group_of.get(&key(p)).cloned(),
            ..Default::default()
        })
        .collect();
    let empty = rows.is_empty();
    jobs().lock().unwrap().insert(id.clone(), Job { id: id.clone(), rows, started: now(), done: empty, finished: empty.then(now), data: e.data.clone(), move_env: req.move_env, approval, ..Default::default() });
    e.bump();
    if empty {
        return Ok(id);
    }
    let next = Arc::new(AtomicUsize::new(0));
    let cache = preflight::ProbeCache::default();
    let finished = Arc::new(AtomicUsize::new(0));
    for _ in 0..2 {
        let (e, id, next, cache, finished, n) = (e.clone(), id.clone(), next.clone(), cache.clone(), finished.clone(), paths.len());
        std::thread::spawn(move || {
            loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= n {
                    break;
                }
                with_job(&id, |j| {
                    j.active += 1;
                    j.peak = j.peak.max(j.active);
                });
                bring_one(&e, &id, i, &cache);
                with_job(&id, |j| j.active -= 1);
            }
            // The last worker out closes the job.
            if finished.fetch_add(1, Ordering::SeqCst) == 1 {
                close_job(&e, &id);
            }
        });
    }
    Ok(id)
}

/// The card for folders outside the project folders an agent asked to bring in; Allow runs `action` (bring them
/// in, with their groups) as the person.
fn outside_spec(outside: &[String], action: crate::approvals::Action) -> crate::approvals::Spec {
    let title = match outside {
        [one] => format!("add {one} as a Forge project"),
        _ => format!("add {} folders as Forge projects", outside.len()),
    };
    let mut sp = crate::approvals::Spec::new("add-project", &title);
    sp.target = outside.join("\n");
    sp.lines = outside.iter().map(|p| format!("{p} · outside your project folders")).collect();
    sp.action = action;
    sp.recheck = Some(recheck_outside);
    sp
}

/// Asks for `outside`: the agent gets the pending message (or why Forge couldn't ask).
fn ask_outside(e: &Engine, outside: &[String], groups: &BTreeMap<String, Vec<String>>) -> Value {
    let groups: BTreeMap<&String, Vec<&String>> = groups.iter().map(|(g, ps)| (g, ps.iter().filter(|p| outside.contains(&norm(&platform::native_path(p)))).collect::<Vec<_>>())).filter(|(_, ps)| !ps.is_empty()).collect();
    let mut args = json!({"paths": outside});
    if !groups.is_empty() {
        args["groups"] = json!(groups);
    }
    let sp = outside_spec(outside, crate::approvals::Action::Tool { name: "bring_projects".into(), args });
    let title = sp.title.clone();
    match crate::approvals::ask(e, sp) {
        Ok(a) => crate::approvals::pending_message(&a, &title),
        Err(m) => json!({"pending": false, "paths": outside, "message": m}),
    }
}

/// `Spec::recheck` for `outside_spec`: the same card while every folder is still outside the project folders.
fn recheck_outside(e: &Engine, a: &crate::approvals::Action) -> R<Option<crate::approvals::Spec>> {
    let crate::approvals::Action::Tool { args, .. } = a else { return Ok(None) };
    let paths = strings(&args["paths"]);
    let outside: Vec<String> = paths.iter().filter(|p| crate::authority::outside_project_folders(e, p).is_some()).cloned().collect();
    match outside.len() {
        0 => Ok(None),
        n if n == paths.len() => Ok(Some(outside_spec(&outside, a.clone()))),
        _ => Err("some of these folders are inside the project folders now".into()),
    }
}

fn close_job(e: &Engine, id: &str) {
    let mut names = vec![];
    with_job(id, |j| {
        j.done = true;
        j.finished = Some(now());
        names = j.rows.iter().filter(|r| r.project_id.is_some()).map(|r| r.name.clone()).collect();
    });
    if !names.is_empty() {
        let s = format!("{} project{} added: {}", names.len(), if names.len() == 1 { "" } else { "s" }, names.join(", "));
        e.store.add_event("projects.added", None, None, &s);
        notice(e, "added", &names, Some(id));
    }
    e.bump();
}

/// One row through the steps: add, git identity, settings, databases (planned), needs.
fn bring_one(e: &Engine, id: &str, i: usize, cache: &preflight::ProbeCache) {
    let Some(row) = job(id).and_then(|j| j.rows.get(i).cloned()) else { return };
    set_row(e, id, i, |r| {
        r.step = "adding".into();
        r.status = "working".into();
    });
    let p = match e.add_project_with(&row.path, crate::engine::AddOpts { group: row.group.clone(), ..Default::default() }) {
        Ok(p) => p,
        Err(x) => {
            set_row(e, id, i, |r| {
                r.step = "done".into();
                r.status = "failed".into();
                r.detail = Some(x);
            });
            return;
        }
    };
    set_state(e, std::slice::from_ref(&row.path), "imported");
    set_row(e, id, i, |r| {
        r.project_id = Some(p.id.clone());
        r.name = p.name.clone();
        r.step = "settings".into();
    });
    if Path::new(&p.path).join(".git").exists() {
        crate::ext::git::fix_identity_if_wrong(e, &p.path);
    }
    let move_env = job(id).is_some_and(|j| j.move_env);
    let mut moved_files = 0;
    let saved = if move_env {
        use crate::ext::envplus::files;
        let reqs = files::reqs_from(e, &p, &json!("all"));
        let opt = files::MoveOpts { conflicts: files::Conflicts::KeepForge, gitignore: true, source: "find-projects" };
        let r = if reqs.is_empty() { json!({}) } else { files::move_files(e, &p, &reqs, &opt) };
        let moved: Vec<&Value> = r["files"].as_array().into_iter().flatten().filter(|f| f["moved"] == true).collect();
        moved_files = moved.len();
        let n = moved.iter().map(|f| f["added"].as_array().map(|a| a.len()).unwrap_or(0) + f["used"].as_array().map(|a| a.len()).unwrap_or(0)).sum();
        if let Some(op) = r["op"].as_str() {
            with_job(id, |j| {
                j.env_ops.push(op.to_string());
                j.env_moved += moved_files;
            });
        }
        n
    } else {
        crate::mcp::call(e, "import_env", &json!({"projectId": p.id, "env": "dev"})).ok().and_then(|v| v["imported"].as_array().map(|a| a.len())).unwrap_or(0)
    };
    let dbs: Vec<String> = makeitwork::plan_databases(e, &p.id).iter().filter_map(|d| d["kind"].as_str().map(String::from)).collect();
    set_row(e, id, i, |r| {
        r.saved_settings = saved;
        r.databases = dbs.clone();
        r.step = "checking".into();
    });
    let reqs = preflight::check_project_with(e, &p.id, cache).map(|(_, r)| r).unwrap_or_default();
    let _ = preflight::save(e, &p.id, &reqs, now());
    let needs: Vec<String> = reqs.iter().filter(|r| preflight::blocking(r) && r.kind != "secret" && r.kind != "hardware").map(|r| r.id.clone()).collect();
    let missing: Vec<String> = reqs.iter().filter(|r| preflight::blocking(r) && r.kind == "secret").map(|r| r.name.clone()).collect();
    let no_services = e.store.services(Some(&p.id)).is_empty();
    let status = if no_services {
        "unknown"
    } else if !needs.is_empty() {
        "needs-tool"
    } else if !missing.is_empty() {
        "needs-settings"
    } else {
        "ready"
    };
    let mut detail = row_detail(status, saved, &dbs, &needs, &missing);
    if moved_files > 0 {
        detail.push_str(&format!(" · {moved_files} env file{} moved to the vault", if moved_files == 1 { "" } else { "s" }));
    }
    set_row(e, id, i, |r| {
        r.step = "done".into();
        r.status = status.into();
        r.needs = needs;
        r.missing_settings = missing;
        r.detail = Some(detail);
    });
}

fn nice_need(id: &str) -> String {
    let rest = id.split_once(':').map(|x| x.1).unwrap_or(id);
    let (name, v) = rest.split_once('@').map(|(n, v)| (n, Some(v))).unwrap_or((rest, None));
    let pretty = crate::ext::setup::tools::get(name).map(|t| t.name.to_string()).unwrap_or_else(|| name.to_string());
    match v {
        Some(v) => format!("{pretty} {}", v.trim_start_matches(">=")),
        None => pretty,
    }
}

/// The plain-English line of a finished row.
pub fn row_detail(status: &str, saved: usize, dbs: &[String], needs: &[String], missing: &[String]) -> String {
    let mut parts: Vec<String> = vec![];
    match status {
        "unknown" => parts.push("Forge can't tell how to run it".into()),
        "needs-tool" => parts.push(format!("Needs {}", needs.iter().map(|n| nice_need(n)).collect::<Vec<_>>().join(", "))),
        "needs-settings" => parts.push(format!("Needs {}", missing.join(", "))),
        _ => parts.push("Ready".into()),
    }
    if saved > 0 {
        parts.push(format!("saved {saved} setting{}", if saved == 1 { "" } else { "s" }));
    }
    if !dbs.is_empty() {
        let pretty: Vec<&str> = dbs.iter().map(|d| pretty_db(d)).collect();
        parts.push(format!("will make {} on first start", pretty.join(", ")));
    }
    parts.join(" · ")
}

/// A database's everyday name.
pub fn pretty_db(k: &str) -> &str {
    match k {
        "postgres" => "Postgres",
        "valkey" | "redis" => "Redis",
        "mongo" => "MongoDB",
        "mysql" => "MySQL",
        "mailpit" => "a mail catcher",
        "kafka" => "Kafka",
        "rabbitmq" => "RabbitMQ",
        "nats" => "NATS",
        "meilisearch" => "Meilisearch",
        "clickhouse" => "ClickHouse",
        x => x,
    }
}

/// Takes a job's projects out of Forge again (folders and databases are kept); they wait in Found.
pub fn undo(e: &Engine, id: &str) -> R<Value> {
    let j = job(id).ok_or("no such import")?;
    if j.data != e.data {
        return Err("no such import".into());
    }
    if !j.done {
        return Err("still bringing them in: wait for it to finish".into());
    }
    // Env files this import moved go back into their folders first.
    // (After 30 minutes the move can't be undone as such: removing then puts the files back as they were.)
    if !j.env_ops.is_empty() {
        let _ = crate::ext::envplus::files::undo_move(e, &j.env_ops.join(","));
    }
    let mut removed = vec![];
    for r in &j.rows {
        if let Some(pid) = &r.project_id
            && let Some(p) = e.store.project(pid)
        {
            // The copies this import made are forgotten once their files are back exactly (as if it never ran);
            // any copy that differs from the file there stays, and Settings lists it.
            if !j.env_ops.is_empty() {
                let _ = crate::ext::envplus::files::restore_all(e, &p);
                crate::ext::envplus::files::forget_put_back(e, &p);
            }
            e.remove_project_with(pid, false, crate::engine::EnvFiles::Restore).map_err(|x| x.1)?;
            let _ = e.store.delete_setting(&format!("pendingDatabases:{pid}"));
            set_state(e, std::slice::from_ref(&r.path), "seen");
            removed.push(pid.clone());
        }
    }
    // Groups the import made and nobody uses any more.
    let used: BTreeSet<String> = e.store.projects().into_iter().filter_map(|p| p.group_id).collect();
    for g in j.rows.iter().filter_map(|r| r.group.clone()).collect::<BTreeSet<_>>() {
        if !used.contains(&g) {
            let _ = e.store.delete_group(&g);
        }
    }
    with_job(id, |j| j.undone = true);
    e.store.add_event("projects.undo", None, None, &format!("Took {} project{} out again", removed.len(), if removed.len() == 1 { "" } else { "s" }));
    e.bump();
    Ok(json!({"removed": removed}))
}

/// Adds folders to the project folders (label: the folder name, made unique). The person may add any folder; an
/// agent only folders under the project folders Forge reads already (what it found there), through the trusted
/// internal write. Anything wider is the person's (`patch_settings`, `require_person`).
pub fn watch(e: &Engine, folders: &[String]) -> R<()> {
    let roots: Vec<String> = e.global_roots().into_iter().map(|(_, p)| norm(&p)).collect();
    let mut cur: serde_json::Map<String, Value> = e.global_roots().into_iter().map(|(k, p)| (k, json!(p.to_string_lossy()))).collect();
    let mut changed = false;
    // A folder outside the ones Forge reads: only `patch_settings` may add it (the person's under enforcement).
    let mut wider = crate::authority::is_person();
    for f in folders {
        let p = norm(&platform::native_path(f));
        if !Path::new(&p).is_dir() || cur.values().any(|v| v.as_str().is_some_and(|x| key(&norm(Path::new(x))) == key(&p))) {
            continue;
        }
        wider |= !roots.iter().any(|r| under(&p, r));
        let base = Path::new(&p).file_name().map(|n| store::slug(&n.to_string_lossy())).filter(|s| !s.is_empty()).unwrap_or_else(|| "folder".into());
        let mut label = base.clone();
        let mut n = 2;
        while cur.contains_key(&label) {
            label = format!("{base}-{n}");
            n += 1;
        }
        cur.insert(label, json!(p));
        changed = true;
    }
    if changed {
        if wider {
            e.patch_settings(&json!({"projectFolders": cur}))?;
        } else {
            e.set_project_folders_found(&cur)?;
        }
    }
    Ok(())
}

// notices --------------------------------------------------------------------------------------------------------------

/// The latest "projects arrived" message for the window's actionable toast (`/api/state` `bringNotice`).
pub fn notice(e: &Engine, kind: &str, names: &[String], job: Option<&str>) {
    let _ = e.store.set_setting("bringNotice", &json!({"at": now(), "kind": kind, "n": names.len(), "names": names.iter().take(6).collect::<Vec<_>>(), "job": job}));
}

// the daily loop -------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct SessionItem {
    pub project: String,
    pub service: String,
    pub env: String,
    /// When the person stopped it (None: still on, or Forge shut down with it on).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct Session {
    pub at: i64,
    pub services: Vec<SessionItem>,
}

/// Offered for this long after the last change.
pub const SESSION_DAYS: i64 = 7;

/// Stops this close to the last one count as one wind-down ("stop everything" at the end of the day, one by one).
pub const WIND_DOWN_SECS: i64 = 15 * 60;

/// What "Start them again" offers: what was still on (Forge shut down with it), else what the last wind-down stopped.
/// A service stopped earlier while others kept running was stopped on purpose and stays out.
pub fn offered(s: &Session) -> Vec<&SessionItem> {
    let live: Vec<&SessionItem> = s.services.iter().filter(|x| x.stopped.is_none()).collect();
    if !live.is_empty() {
        return live;
    }
    let Some(last) = s.services.iter().filter_map(|x| x.stopped).max() else { return vec![] };
    s.services.iter().filter(|x| x.stopped.is_some_and(|t| t >= last - WIND_DOWN_SECS)).collect()
}

pub fn session(e: &Engine) -> Session {
    e.store.setting("lastSession").and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
}

/// A start: these services join the session.
pub fn session_add(e: &Engine, project: &str, services: &[String], env: &str) {
    if services.is_empty() {
        return;
    }
    let mut s = session(e);
    let t = now();
    // A new day's first start: yesterday's wind-down is history.
    s.services.retain(|x| x.stopped.is_none_or(|st| t - st < WIND_DOWN_SECS) && !(x.project == project && services.contains(&x.service)));
    for sv in services {
        s.services.push(SessionItem { project: project.into(), service: sv.clone(), env: env.into(), stopped: None });
    }
    s.at = now();
    let _ = e.store.set_setting("lastSession", &json!(s));
}

/// An explicit stop by the person: marked stopped, not forgotten, so stopping everything at the end of the day still
/// leaves "Start them again" for tomorrow (see `offered`). Shutdown, idle exit and power loss don't come here.
pub fn session_remove(e: &Engine, project: &str, service: Option<&str>) {
    let mut s = session(e);
    let t = now();
    let mut changed = false;
    for x in s.services.iter_mut().filter(|x| x.project == project && x.stopped.is_none() && service.is_none_or(|n| n == x.service)) {
        x.stopped = Some(t);
        changed = true;
    }
    if changed {
        s.at = t;
        let _ = e.store.set_setting("lastSession", &json!(s));
    }
}

fn ago_why(why: &str) -> &'static str {
    match why {
        "committed" => "committed",
        "edited" => "edited",
        "claude" => "Claude",
        "ran" => "ran in Forge",
        _ => "opened in your editor",
    }
}

/// GET /api/today: last session (when nothing runs and it's under a week old), the 4 most recent projects, found.
pub fn today(e: &Engine) -> Value {
    let views = e.views();
    let any_running = views.iter().any(|v| v.running);
    let s = session(e);
    let ids: BTreeSet<String> = views.iter().map(|v| v.project.id.clone()).collect();
    let items: Vec<&SessionItem> = offered(&s).into_iter().filter(|x| ids.contains(&x.project)).collect();
    let last = (!any_running && !items.is_empty() && now() - s.at < SESSION_DAYS * DAY).then(|| {
        let mut projects: Vec<String> = vec![];
        for x in &items {
            if !projects.contains(&x.project) {
                projects.push(x.project.clone());
            }
        }
        let names: Vec<String> = projects.iter().filter_map(|p| views.iter().find(|v| &v.project.id == p).map(|v| v.project.name.clone())).collect();
        let dbs: BTreeSet<String> = e.store.resources(None).into_iter().filter(|r| r.project_id.as_ref().is_some_and(|p| projects.contains(p))).map(|r| r.kind).collect();
        json!({"at": s.at, "services": items, "projects": projects, "names": names, "databases": dbs})
    });
    let claude: HashMap<String, i64> = crate::recents::claude_code(&platform::home()).into_iter().filter_map(|r| r.at.map(|a| (key(&r.path), a))).collect();
    let mut recent: Vec<(i64, String, String, bool)> = views
        .iter()
        .filter_map(|v| {
            let p = &v.project;
            let mut best: Option<(i64, String)> = v.last_touched.map(|t| (t, touched_why(Path::new(&p.path)).map(|x| x.1).unwrap_or("edited").to_string()));
            if let Some(r) = v.last_run
                && best.as_ref().is_none_or(|b| r > b.0)
            {
                best = Some((r, "ran".into()));
            }
            if let Some(&c) = claude.get(&key(&p.path))
                && best.as_ref().is_none_or(|b| c > b.0)
            {
                best = Some((c, "claude".into()));
            }
            best.map(|(t, w)| (t, p.id.clone(), w, v.running))
        })
        .collect();
    recent.sort_by_key(|x| std::cmp::Reverse(x.0));
    let recent: Vec<Value> = recent.into_iter().take(4).map(|(at, id, why, running)| json!({"projectId": id, "at": at, "why": ago_why(&why), "running": running})).collect();
    json!({"lastSession": last, "recent": recent, "found": found_count(e), "anyRunning": any_running})
}

/// POST /api/today/resume: starts what ran last time (whole projects at once when all their parts were on).
pub fn resume(e: &Engine) -> R<Value> {
    let s = session(e);
    let items = offered(&s);
    if items.is_empty() {
        return Err("nothing ran last time".into());
    }
    let mut by: BTreeMap<String, (String, Vec<String>)> = BTreeMap::new();
    for x in items {
        let ent = by.entry(x.project.clone()).or_insert_with(|| (x.env.clone(), vec![]));
        ent.1.push(x.service.clone());
    }
    let mut started = vec![];
    let mut errors = vec![];
    for (pid, (env, svcs)) in by {
        if e.store.project(&pid).is_none() {
            continue;
        }
        let all: BTreeSet<String> = e.store.services(Some(&pid)).into_iter().map(|s| s.name).collect();
        let wanted: BTreeSet<String> = svcs.iter().cloned().collect();
        let r = if all == wanted {
            e.start(&pid, None, Some(&env))
        } else {
            let mut ok = vec![];
            for sv in svcs.iter().filter(|s| all.contains(*s)) {
                match e.start(&pid, Some(sv), Some(&env)) {
                    Ok(v) => ok.extend(v),
                    Err(x) => errors.push(format!("{pid}/{sv}: {x}")),
                }
            }
            Ok(ok)
        };
        match r {
            Ok(v) => started.extend(v.into_iter().map(|s| format!("{pid}/{s}"))),
            Err(x) => errors.push(format!("{pid}: {x}")),
        }
    }
    Ok(json!({"started": started, "errors": errors}))
}

// asking an agent ------------------------------------------------------------------------------------------------------

/// POST /api/projects/:id/ask-agent (kept for older windows): a setup run about this project (and `also`), the same as
/// POST /api/setup/agent-setup {projects}. The request is Forge's own (agentsetup::prompt): names only, never values.
pub fn ask_agent(e: &Engine, id: &str, b: &Value) -> Result<Value, (u16, String)> {
    let mut ids = vec![json!(e.project(id).map_err(|x| (404, x))?.id)];
    ids.extend(b["also"].as_array().cloned().unwrap_or_default());
    let mut body = b.clone();
    body["projects"] = json!(ids);
    if body["remember"].is_null() {
        body["remember"] = json!(true);
    }
    crate::ext::setup::agentsetup::start(e, &body)
}

// routes and MCP ---------------------------------------------------------------------------------------------------------

fn strings(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> crate::ext::Routed {
    use Method::*;
    let bad = |x: String| (400, x);
    Some(match (m, seg) {
        (Post, ["api", "bring", "scan"]) => {
            let opts: ScanOpts = serde_json::from_value(b.clone()).unwrap_or_default();
            Ok(json!({"scanId": scan(e, opts)}))
        }
        (Get, ["api", "bring"]) => Ok(view(e, q.get("filter").map(String::as_str).unwrap_or("recent"))),
        (Post, ["api", "bring", "import"]) => {
            match serde_json::from_value::<ImportReq>(b.clone()) {
                Err(x) => Err(bad(x.to_string())),
                Ok(req) if req.paths.is_empty() => Err(bad("paths required".into())),
                Ok(req) => import(e, req)
                    .map(|id| {
                        let mut v = json!({"jobId": id});
                        if let Some(a) = job(&id).and_then(|j| j.approval) {
                            v["approval"] = a;
                        }
                        v
                    })
                    .map_err(bad),
            }
        }
        (Get, ["api", "bring", "jobs", id]) => job(id).filter(|j| j.data == e.data).map(|j| job_json(&j)).ok_or((404, "no such import".into())),
        (Post, ["api", "bring", "ignore"]) => ignore(e, &strings(&b["paths"]), b["folder"].as_str().filter(|x| !x.is_empty()), b["ignore"].as_bool().unwrap_or(true)).map(|_| json!({"ok": true})).map_err(bad),
        (Post, ["api", "bring", "undo", id]) => undo(e, id).map_err(bad),
        (Get, ["api", "today"]) => Ok(today(e)),
        (Post, ["api", "today", "resume"]) => resume(e).map_err(bad),
        (Post, ["api", "projects", id, "ask-agent"]) => ask_agent(e, id, b),
        _ => return None,
    })
}

pub fn tools() -> Vec<Value> {
    use crate::mcp::{b, tool};
    vec![
        tool("find_projects", "Look for the user's projects on this computer (their project folders, the usual code folders, Claude Code and editor recents) without changing anything. Returns each folder Forge could bring in: stack, services, databases, missing tools and setting names (never values), last touched, whether Forge suggests it (recent ones). Waits up to 20 s.", json!({"all": b("every candidate, not only the recent ones"), "rescan": b("scan again even when a scan already ran")}), &[]),
        tool("bring_projects", "Bring projects into Forge (the same as the Bring list's button): add each, save its .env names into the vault, plan its databases (made on first start), check what it needs. Two at a time; waits up to 60 s, then reports each row.", json!({"paths": {"description": "folders from find_projects, or \"preselected\" (the default: the suggested recent ones)", "anyOf": [{"type": "array", "items": {"type": "string"}}, {"type": "string", "enum": ["preselected"]}]}, "groups": {"type": "object", "description": "group name -> folders that start together"}}), &[]),
    ]
}

/// `daily` on the 5 most recently touched suggested ones that are ready to run (what a setup run starts).
fn mark_daily(v: &mut Value) {
    let Some(c) = v["candidates"].as_array_mut() else { return };
    let mut order: Vec<(i64, usize)> = c.iter().enumerate().filter(|(_, x)| x["preselect"] == true && x["status"] == "ready").map(|(i, x)| (x["lastTouched"].as_i64().unwrap_or(0), i)).collect();
    order.sort_by_key(|x| std::cmp::Reverse(x.0));
    let top: Vec<usize> = order.into_iter().take(5).map(|x| x.1).collect();
    for (i, x) in c.iter_mut().enumerate() {
        x["daily"] = json!(top.contains(&i));
    }
}

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<R<Value>> {
    Some(match name {
        "find_projects" => {
            if a["rescan"].as_bool().unwrap_or(false) || scan_view(e).is_none() {
                scan(e, ScanOpts::default());
            }
            let complete = wait_scan(e, Duration::from_secs(20));
            let mut v = view(e, if a["all"].as_bool().unwrap_or(false) { "all" } else { "recent" });
            v["complete"] = json!(complete);
            mark_daily(&mut v);
            Ok(v)
        }
        "bring_projects" => (|| {
            let mut paths = strings(&a["paths"]);
            if paths.is_empty() {
                if scan_view(e).is_none() {
                    scan(e, ScanOpts::default());
                    wait_scan(e, Duration::from_secs(20));
                }
                paths = view(e, "recent")["candidates"].as_array().into_iter().flatten().filter(|c| c["preselect"] == true).filter_map(|c| c["path"].as_str().map(String::from)).collect();
            }
            if paths.is_empty() {
                return Err("nothing to bring in: find_projects shows what Forge found".to_string());
            }
            let groups: BTreeMap<String, Vec<String>> = serde_json::from_value(a["groups"].clone()).unwrap_or_default();
            let id = import(e, ImportReq { paths, groups, watch_folders: vec![], move_env: false })?;
            let end = Instant::now() + Duration::from_secs(60);
            while job(&id).is_some_and(|j| !j.done) && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(250));
            }
            Ok(job(&id).map(|j| job_json(&j)).unwrap_or(Value::Null))
        })(),
        _ => return None,
    })
}

/// Seconds since the epoch of a file's change, for tests that age files.
#[cfg(test)]
fn age(p: &Path, days: i64) {
    let t = std::time::SystemTime::now() - Duration::from_secs((days * 24 * 3600) as u64);
    let f = std::fs::File::options().write(true).open(p).or_else(|_| std::fs::File::open(p)).unwrap();
    f.set_modified(t).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-bring-{tag}-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn node(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("package.json"), r#"{"scripts":{"dev":"node server.js"}}"#).unwrap();
    }

    fn engine(root: &Path) -> Engine {
        let e = Engine::open(root.join("_data")).unwrap();
        crate::api::as_window(|| e.patch_settings(&json!({"projectFolders": {"code": root.join("code").to_string_lossy()}}))).unwrap();
        e
    }

    #[test]
    fn walk_stops_at_projects_and_skips_noise() {
        let t = tmp("walk");
        let code = t.join("code");
        std::fs::create_dir_all(code.join(".git")).unwrap(); // a repo at the top of the code folder: still opened
        node(&code.join("shop"));
        node(&code.join("shop").join("packages").join("inner")); // inside a project: not listed
        node(&code.join("client-a").join("api"));
        node(&code.join("node_modules").join("lib"));
        node(&code.join(".hidden").join("x"));
        node(&code.join("a").join("b").join("c").join("deep")); // depth 4
        node(&code.join("a").join("b").join("ok")); // depth 3
        std::fs::create_dir_all(code.join("repo").join(".git")).unwrap();
        // A submodule's .git file: skipped.
        std::fs::create_dir_all(code.join("sub")).unwrap();
        std::fs::write(code.join("sub").join(".git"), "gitdir: ../repo/.git/modules/sub\n").unwrap();
        // A worktree of repo.
        std::fs::create_dir_all(code.join("repo").join(".git").join("worktrees").join("wt")).unwrap();
        std::fs::create_dir_all(code.join("wt")).unwrap();
        std::fs::write(code.join("wt").join(".git"), format!("gitdir: {}\n", code.join("repo").join(".git").join("worktrees").join("wt").to_string_lossy())).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&code, code.join("loop")).unwrap();
        let w = walk(std::slice::from_ref(&code), Budget::normal());
        let names: BTreeSet<String> = w.found.iter().map(|f| Path::new(&f.path).file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["api", "ok", "repo", "shop", "wt"].into_iter().map(String::from).collect(), "{:?}", w.found);
        let wt = w.found.iter().find(|f| f.path.ends_with("/wt")).unwrap();
        assert!(wt.worktree_of.as_deref().is_some_and(|m| m.ends_with("/repo")), "{wt:?}");
        assert!(!w.stopped_early);
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn walk_respects_budget() {
        let t = tmp("budget");
        for i in 0..80 {
            std::fs::create_dir_all(t.join(format!("d{i}")).join("x")).unwrap();
        }
        let w = walk(std::slice::from_ref(&t), Budget { dirs: 50, time: Duration::from_secs(10), depth: 3 });
        assert!(w.stopped_early);
        assert!(w.dirs <= 50);
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn touched_uses_git_files() {
        let t = tmp("touched");
        let repo = t.join("r");
        std::fs::create_dir_all(repo.join(".git").join("logs")).unwrap();
        std::fs::write(repo.join(".git").join("logs").join("HEAD"), "x").unwrap();
        std::fs::write(repo.join(".git").join("index"), "x").unwrap();
        age(&repo.join(".git").join("index"), 10);
        age(&repo.join(".git").join("logs").join("HEAD"), 3);
        let (at, why) = touched_why(&repo).unwrap();
        assert_eq!(why, "committed");
        assert!((now() - at - 3 * DAY).abs() < 60_000, "newest wins");
        age(&repo.join(".git").join("index"), 1);
        assert_eq!(touched_why(&repo).unwrap().1, "edited");
        let plain = t.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("main.py"), "").unwrap();
        assert!(touched(&plain).is_some_and(|x| now() - x < 60_000));
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn git_info_parses_config_and_head() {
        let t = tmp("gitinfo");
        let g = t.join(".git");
        std::fs::create_dir_all(&g).unwrap();
        std::fs::write(g.join("config"), "[core]\n\tbare = false\n[remote \"upstream\"]\n\turl = git@github.com:other/x.git\n[remote  \"origin\"]\n\turl =  git@github.com:me/shop.git \n\tfetch = +refs/heads/*:refs/remotes/origin/*\n").unwrap();
        std::fs::write(g.join("HEAD"), "ref: refs/heads/feat/x\n").unwrap();
        let i = git_info(&t);
        assert!(i.is_repo);
        assert_eq!(i.remote.as_deref(), Some("git@github.com:me/shop.git"));
        assert_eq!(i.branch.as_deref(), Some("feat/x"));
        assert_eq!(safe_remote("https://me:ghp_SECRET@github.com/me/shop.git"), "https://github.com/me/shop.git");
        assert_eq!(safe_remote("https://github.com/me/a@b.git"), "https://github.com/me/a@b.git");
        assert_eq!(safe_remote("ssh://git@host:22/x"), "ssh://host:22/x");
        std::fs::write(g.join("HEAD"), "4b825dc642cb6eb9a060e54bf8d69288fbee4904\n").unwrap();
        assert_eq!(git_info(&t).branch, None, "detached");
        assert_eq!(git_info(&t.join("nope")), GitInfo::default());
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn candidate_never_carries_values() {
        let t = tmp("values");
        let p = t.join("pay");
        node(&p);
        let secret_file = format!("{}env", '.');
        std::fs::write(p.join(&secret_file), "STRIPE_KEY=sk_live_PLANTED\nOTHER_TOKEN=\n").unwrap();
        std::fs::write(p.join(format!("{secret_file}.example")), "STRIPE_KEY=\nSENDGRID_API_KEY=\nDATABASE_URL=\n").unwrap();
        let c = candidate(&Found { path: norm(&p), place: norm(&t), worktree_of: None }, &["folder".into()], None, &preflight::ProbeCache::default());
        let s = serde_json::to_string(&c).unwrap();
        assert!(!s.contains("sk_live_PLANTED"), "{s}");
        assert_eq!(c.missing_settings, vec!["SENDGRID_API_KEY"]);
        assert!(s.contains("STRIPE_KEY") || c.settings_in_files == 1);
        assert_eq!(c.settings_in_files, 1, "names with a value");
        assert_eq!(c.databases, vec!["postgres"]);
        assert_eq!(c.services.len(), 1);
        let _ = std::fs::remove_dir_all(t);
    }

    fn cand(name: &str, last_days: Option<i64>, rank: Option<usize>) -> Candidate {
        Candidate {
            path: format!("/x/{name}"),
            name: name.into(),
            parent: "/x".into(),
            last_touched: last_days.map(|d| now() - d * DAY),
            recent_rank: rank,
            services: vec![SvcLite { name: "app".into(), port: None }],
            status: "ready".into(),
            ..Default::default()
        }
    }

    #[test]
    fn preselect_rule() {
        let n = now();
        let mut v = vec![cand("recent", Some(2), None), cand("ranked", Some(40), Some(3)), cand("stale", Some(40), None), cand("hidden", Some(1), None), cand("wt", Some(1), None), cand("old", Some(200), Some(0))];
        v[3].ignored = true;
        v[4].worktree_of = Some("/x/recent".into());
        v[5].status = status_of(&v[5], n).into();
        assert_eq!(v[5].status, "old");
        preselect(&mut v, n);
        let on: Vec<&str> = v.iter().filter(|c| c.preselect).map(|c| c.name.as_str()).collect();
        assert_eq!(on, vec!["recent", "ranked"]);
        let mut notes = vec![cand("dotfiles", Some(1), Some(0))];
        notes[0].status = "unknown".into();
        preselect(&mut notes, n);
        assert!(!notes[0].preselect, "nothing to run: not brought in by default");
        let mut many: Vec<Candidate> = (0..40).map(|i| cand(&format!("p{i}"), Some(i % 10), None)).collect();
        preselect(&mut many, n);
        assert_eq!(many.iter().filter(|c| c.preselect).count(), PRESELECT_CAP);
        assert!(many.iter().filter(|c| c.preselect).all(|c| now() - c.last_touched.unwrap() <= 9 * DAY));
        let mut archived = cand("site", Some(1), None);
        archived.path = "/x/archive/site".into();
        assert_eq!(status_of(&archived, n), "old");
    }

    #[test]
    fn suggest_groups_by_parent() {
        let mut v: Vec<Candidate> = ["api", "web", "worker"].iter().map(|n| Candidate { parent: "/w/taskapp".into(), ..cand(n, Some(1), None) }).collect();
        v.push(Candidate { parent: "/w".into(), ..cand("solo", Some(1), None) });
        v.push(Candidate { parent: "/w".into(), ..cand("solo2", Some(1), None) });
        suggest_groups(&mut v, &["/w".to_string()]);
        assert_eq!(v[0].suggested_group.as_deref(), Some("taskapp"));
        assert_eq!(v[2].suggested_group.as_deref(), Some("taskapp"));
        assert_eq!(v[3].suggested_group, None, "under a place: no group");
    }

    #[test]
    fn dedup_and_known_projects() {
        let t = tmp("dedup");
        let code = t.join("code");
        node(&code.join("shop"));
        node(&code.join("blog"));
        let outside = t.join("elsewhere").join("tool");
        node(&outside);
        std::fs::write(code.join("package.json"), "{}").unwrap();
        let e = engine(&t);
        e.add_project(&code.join("blog").to_string_lossy()).unwrap();
        let rec = vec![
            Recent { path: norm(&code.join("shop")), source: "claude", at: Some(now()), rank: 0 },
            Recent { path: norm(&outside), source: "vscode", at: None, rank: 1 },
            Recent { path: norm(&t.join("not-a-project")), source: "vscode", at: None, rank: 2 },
            Recent { path: norm(&code), source: "claude", at: None, rank: 3 },
        ];
        let sv = scan_with(&e, &ScanOpts { home: Some(t.join("home")), ..Default::default() }, &rec);
        assert!(!sv.running);
        let v = view(&e, "all");
        let cands = v["candidates"].as_array().unwrap();
        let shop: Vec<&Value> = cands.iter().filter(|c| c["name"] == "shop").collect();
        assert_eq!(shop.len(), 1, "one row");
        assert_eq!(shop[0]["sources"], json!(["folder", "claude"]));
        assert!(cands.iter().all(|c| c["name"] != "blog"), "already in Forge: hidden");
        assert!(cands.iter().all(|c| c["name"] != "code"), "a code folder itself is not a project");
        let tool = cands.iter().find(|c| c["name"] == "tool").expect("outside recent found");
        assert_eq!(tool["place"], json!(norm(&t.join("elsewhere"))));
        assert!(v["scan"]["places"].as_array().unwrap().iter().any(|p| p["kind"] == "recent"));
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn ignore_and_found_count() {
        let t = tmp("ignore");
        let code = t.join("code");
        node(&code.join("a"));
        node(&code.join("grp").join("b"));
        node(&code.join("grp").join("c"));
        let e = engine(&t);
        scan_with(&e, &ScanOpts { home: Some(t.join("home")), ..Default::default() }, &[]);
        assert_eq!(found_count(&e), 3);
        ignore(&e, &[norm(&code.join("a"))], None, true).unwrap();
        assert_eq!(found_count(&e), 2);
        ignore(&e, &[], Some(&code.join("grp").to_string_lossy()), true).unwrap();
        assert_eq!(found_count(&e), 0);
        assert_eq!(view(&e, "hidden")["candidates"].as_array().unwrap().len(), 3);
        ignore(&e, &[], Some(&code.join("grp").to_string_lossy()), false).unwrap();
        assert_eq!(found_count(&e), 2);
        let _ = std::fs::remove_dir_all(t);
    }

    fn wait_job(id: &str) -> Job {
        let end = Instant::now() + Duration::from_secs(60);
        loop {
            let j = job(id).unwrap();
            if j.done || Instant::now() > end {
                return j;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn import_job_statuses() {
        let t = tmp("import");
        let code = t.join("code");
        node(&code.join("web"));
        let py = code.join("ml");
        node(&py);
        std::fs::write(py.join(".tool-versions"), "forge-test-missing-runtime 1.0\n").unwrap();
        let empty = code.join("notes");
        std::fs::create_dir_all(empty.join(".git")).unwrap();
        std::fs::write(empty.join("README.md"), "hi").unwrap();
        let e = engine(&t);
        let paths: Vec<String> = [code.join("web"), py.clone(), empty.clone()].iter().map(|p| p.to_string_lossy().into_owned()).collect();
        let mut groups = BTreeMap::new();
        groups.insert("Shop".to_string(), vec![paths[0].clone(), paths[1].clone()]);
        let id = import(&e, ImportReq { paths: paths.clone(), groups, watch_folders: vec![], move_env: false }).unwrap();
        let j = wait_job(&id);
        assert!(j.done && j.peak <= 2, "peak {}", j.peak);
        let st = |n: &str| j.rows.iter().find(|r| r.name == n).map(|r| r.status.clone()).unwrap();
        assert_eq!(st("notes"), "unknown");
        assert_eq!(st("ml"), "needs-tool", "{:?}", j.rows);
        assert!(matches!(st("web").as_str(), "ready" | "needs-tool"), "node may be missing here");
        assert_eq!(e.group_projects("shop").len(), 2, "group made and joined");
        assert!(j.rows.iter().all(|r| r.project_id.is_some()));
        // Again: nothing to do.
        let id2 = import(&e, ImportReq { paths, ..Default::default() }).unwrap();
        let j2 = wait_job(&id2);
        assert!(j2.rows.is_empty() && j2.done);
        // Undo takes them out; they wait in Found.
        undo(&e, &id).unwrap();
        assert!(e.store.projects().is_empty());
        assert!(e.store.groups().iter().all(|g| g.id != "shop"));
        let _ = std::fs::remove_dir_all(t);
    }

    /// M6: an agent's import of a folder outside the project folders asks (as `add_project` does) and brings in
    /// only the rest now; folders to watch are the person's only. Allow brings it in, as the person.
    #[test]
    fn an_agents_import_outside_the_project_folders_asks() {
        let t = tmp("outside");
        node(&t.join("code").join("web"));
        node(&t.join("elsewhere").join("api"));
        let e = engine(&t);
        let inside = t.join("code").join("web").to_string_lossy().into_owned();
        let outside = t.join("elsewhere").join("api").to_string_lossy().into_owned();
        let watch_dir = t.join("code").join("more");
        std::fs::create_dir_all(&watch_dir).unwrap();
        let roots = e.global_roots();
        let id = import(&e, ImportReq { paths: vec![inside.clone(), outside.clone()], watch_folders: vec![watch_dir.to_string_lossy().into_owned()], ..Default::default() }).unwrap();
        let j = wait_job(&id);
        assert_eq!(j.rows.len(), 1, "{:?}", j.rows);
        assert!(j.rows[0].path.ends_with("code/web"), "{:?}", j.rows);
        assert_eq!(e.global_roots(), roots, "an agent's folders to watch are ignored");
        let ap = j.approval.clone().unwrap();
        assert_eq!(ap["pending"], true, "{ap}");
        let aid = ap["approvalId"].as_str().unwrap().to_string();
        let card = crate::approvals::get(&e, &aid).unwrap();
        assert!(card["title"].as_str().unwrap().contains("elsewhere/api") && card["action"].to_string().contains("bring_projects"), "{card}");
        assert!(!e.store.projects().iter().any(|p| p.path.ends_with("elsewhere/api")));
        // The route says so too.
        let v = route(&e, &Method::Post, &["api", "bring", "import"], &BTreeMap::new(), &json!({"paths": [outside.clone()]})).unwrap().unwrap();
        assert_eq!(v["approval"]["approvalId"], json!(aid), "the same open ask: {v}");
        // Allow: brought in as the person.
        crate::api::as_window(|| crate::approvals::answer(&e, &aid, true, card["digest"].as_str().unwrap())).unwrap();
        assert!(matches!(crate::approvals::wait(&e, &aid, Duration::from_secs(90)), crate::approvals::State::Allowed(Ok(_))));
        assert!(e.store.projects().iter().any(|p| p.path.ends_with("elsewhere/api")));
        // The person's own import asks nothing.
        node(&t.join("elsewhere").join("cli"));
        let id = crate::api::as_window(|| import(&e, ImportReq { paths: vec![t.join("elsewhere").join("cli").to_string_lossy().into_owned()], ..Default::default() })).unwrap();
        let j = wait_job(&id);
        assert!(j.approval.is_none() && j.rows.len() == 1);
        e.shutdown();
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn import_can_move_env_files_and_undo_puts_them_back() {
        let t = tmp("import-env");
        let code = t.join("code");
        let web = code.join("web");
        node(&web);
        let file = web.join(format!("{}env", '.'));
        let original = "# keep me\r\nTOKEN=bring-move-value-123\r\n";
        std::fs::write(&file, original).unwrap();
        let e = engine(&t);
        let id = import(&e, ImportReq { paths: vec![web.to_string_lossy().into_owned()], move_env: true, ..Default::default() }).unwrap();
        let j = wait_job(&id);
        assert_eq!(j.env_moved, 1);
        assert!(!file.exists(), "moved into the vault");
        assert!(j.rows[0].detail.as_deref().unwrap_or("").contains("1 env file moved to the vault"), "{:?}", j.rows[0].detail);
        assert_eq!(e.vault.values("project:web", "dev").unwrap()["TOKEN"], "bring-move-value-123");
        undo(&e, &id).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original, "back, byte for byte");
        assert!(e.store.projects().is_empty());
        assert!(crate::ext::envplus::files::orphans(&e).is_empty(), "the copies this import made are forgotten once the files are back");
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn plan_databases_does_not_provision() {
        let t = tmp("plandb");
        let code = t.join("code");
        let p = code.join("api");
        node(&p);
        std::fs::write(p.join(format!("{}env.example", '.')), "DATABASE_URL=\nREDIS_URL=\n").unwrap();
        let e = engine(&t);
        let proj = e.add_project(&p.to_string_lossy()).unwrap();
        let plan = makeitwork::plan_databases(&e, &proj.id);
        let kinds: BTreeSet<&str> = plan.iter().filter_map(|d| d["kind"].as_str()).collect();
        assert_eq!(kinds, BTreeSet::from(["postgres", "valkey"]));
        assert!(e.store.setting(&format!("pendingDatabases:{}", proj.id)).is_some_and(|v| v.as_array().is_some_and(|a| a.len() == 2)));
        assert!(e.store.resources(None).is_empty(), "nothing provisioned");
        assert!(e.store.edges(None).is_empty());
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn today_last_session() {
        let t = tmp("today");
        let e = engine(&t);
        let code = t.join("code");
        node(&code.join("app"));
        let p = e.add_project(&code.join("app").to_string_lossy()).unwrap();
        session_add(&e, &p.id, &["app".into()], "dev");
        let v = today(&e);
        assert_eq!(v["lastSession"]["projects"], json!([p.id]));
        assert_eq!(v["recent"][0]["projectId"], json!(p.id));
        session_remove(&e, &p.id, None);
        assert_eq!(today(&e)["lastSession"]["projects"], json!([p.id]), "stopping everything keeps it for tomorrow");
        // Two on; one stopped at 14:00 while the other ran on; the other stopped at 18:00: only that one comes back.
        let mut s = Session { at: now(), services: vec![] };
        let item = |svc: &str, stopped: Option<i64>| SessionItem { project: p.id.clone(), service: svc.into(), env: "dev".into(), stopped };
        s.services = vec![item("app", Some(now() - 4 * 3600)), item("worker", Some(now()))];
        assert_eq!(offered(&s).iter().map(|x| x.service.as_str()).collect::<Vec<_>>(), ["worker"]);
        s.services.push(item("api", None));
        assert_eq!(offered(&s).iter().map(|x| x.service.as_str()).collect::<Vec<_>>(), ["api"], "what was still on wins");
        session_add(&e, &p.id, &["app".into()], "dev");
        e.shutdown();
        assert!(!today(&e)["lastSession"].is_null(), "shutdown keeps it");
        let mut s = session(&e);
        s.at = now() - 8 * DAY;
        e.store.set_setting("lastSession", &json!(s)).unwrap();
        assert!(today(&e)["lastSession"].is_null(), "older than a week");
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn an_agent_adds_project_folders_only_under_the_ones_forge_reads() {
        let t = tmp("watch");
        let e = engine(&t);
        crate::authority::enforce_for_test(&e);
        let (inner, outside) = (t.join("code").join("work"), t.join("elsewhere"));
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let folders = |e: &Engine| e.global_roots().into_iter().map(|(_, p)| norm(&p)).collect::<Vec<_>>();
        // An agent (the default caller): a folder it found under the code folder goes in.
        watch(&e, &[inner.to_string_lossy().into_owned()]).unwrap();
        assert!(folders(&e).contains(&norm(&inner)));
        // One outside every project folder is the person's.
        let err = watch(&e, &[outside.to_string_lossy().into_owned()]).unwrap_err();
        assert!(err.contains("Only the person"), "{err}");
        assert!(!folders(&e).contains(&norm(&outside)));
        crate::api::as_window(|| watch(&e, &[outside.to_string_lossy().into_owned()])).unwrap();
        assert!(folders(&e).contains(&norm(&outside)));
        let _ = std::fs::remove_dir_all(t);
    }
}
