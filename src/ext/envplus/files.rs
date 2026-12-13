//! Env files into the vault, and back (spec: ~/.cache/forge-m2/ux/env-vault.md).
//!
//! Move: Forge keeps the whole file byte for byte, sealed under its project and path (several versions), puts its
//! values into the project's settings (the right section and environment) and takes the file out of the folder.
//! Put back: the exact file at the same path, or the file with today's values (comments and order kept). A file
//! that is already there is never overwritten silently.
//!
//! Agents only ever see names: rows, plans, diffs, errors and events carry names, counts, states and line numbers.

use super::dotenv::{self, Doc, ItemKind};
use super::layers::{self, Layer, Vals};
use crate::engine::Engine;
use crate::store::Project;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const FILES_SCHEMA: &str = r#"
CREATE TABLE env_files (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id TEXT NOT NULL,
  project_path TEXT NOT NULL,
  rel_path TEXT NOT NULL,
  layer TEXT NOT NULL,
  env TEXT NOT NULL,
  on_disk INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  UNIQUE (project_id, rel_path));
CREATE TABLE env_file_versions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  file_id INTEGER NOT NULL REFERENCES env_files(id) ON DELETE CASCADE,
  n INTEGER NOT NULL,
  reason TEXT NOT NULL,
  sealed TEXT NOT NULL,
  fp TEXT NOT NULL,
  size INTEGER NOT NULL,
  mtime INTEGER,
  mode INTEGER,
  shape TEXT NOT NULL DEFAULT '{}',
  names TEXT NOT NULL DEFAULT '[]',
  git TEXT NOT NULL DEFAULT 'none',
  created_at INTEGER NOT NULL,
  UNIQUE (file_id, n));
CREATE INDEX env_file_versions_file ON env_file_versions(file_id, n DESC);
"#;

/// Each file's own random id, sealed into its copies (rows from before: '' until `upgrade_once` gives them one).
pub const FILES_SCHEMA_UID: &str = "ALTER TABLE env_files ADD COLUMN uid TEXT NOT NULL DEFAULT '';";

/// Versions kept per file; older ones go.
pub const KEEP_FILE_VERSIONS: i64 = 10;
/// Bigger than this is something else, not an env file.
pub const MAX_SIZE: u64 = 256 * 1024;
/// How long a move can be undone.
const UNDO_FOR: Duration = Duration::from_secs(30 * 60);
const GITIGNORE_MARK: &str = "# Kept in Forge's vault";
/// A put-back's temp file older than this is a leftover of one that was cut off.
const TMP_STALE: Duration = Duration::from_secs(60);

pub type R<T> = Result<T, String>;
/// Errors with a status: 404 nothing there, 409 needs the person's choice.
pub type RE<T> = Result<T, (u16, String)>;

fn bad(m: impl Into<String>) -> (u16, String) {
    (400, m.into())
}
fn conflict(m: impl Into<String>) -> (u16, String) {
    (409, m.into())
}
fn nf(m: impl Into<String>) -> (u16, String) {
    (404, m.into())
}

/// Bumped on every move, restore and forget: caches of blob values start again.
static GENERATION: AtomicU64 = AtomicU64::new(0);

fn changed() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// What a copy is sealed to: its file's own id and path (older rows: the project id and path).
fn aad_of(r: &FileRec) -> Vec<u8> {
    if r.uid.is_empty() { format!("forge-envfile\0{}\0{}", r.project_id, r.rel).into_bytes() } else { format!("forge-envfile-u\0{}\0{}", r.uid, r.rel).into_bytes() }
}

/// Paths compare without case where the file system does (Windows, macOS): full Unicode lower case, not only ASCII.
fn same_path(a: &str, b: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) { a == b || a.to_lowercase() == b.to_lowercase() } else { a == b }
}

fn slash(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_string()
}

// paths --------------------------------------------------------------------------------------------------------------

/// Windows device names (a file named so opens the device, whatever its extension).
fn reserved(stem: &str) -> bool {
    let s = stem.trim_end_matches(' ').to_lowercase();
    if matches!(s.as_str(), "con" | "prn" | "aux" | "nul" | "conin$" | "conout$" | "clock$") {
        return true;
    }
    // COM0-9 and LPT0-9, also with the superscript digits Windows reads as numbers.
    let Some(rest) = s.strip_prefix("com").or_else(|| s.strip_prefix("lpt")) else { return false };
    let mut ch = rest.chars();
    matches!((ch.next(), ch.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
}

/// A stored relative path (`apps/api/.env`) as a path inside `root`, refused when it could point anywhere else:
/// absolute, drive letters, UNC, `..`/`.`, empty parts, NUL and other control characters, `:` (alternate data
/// streams), characters Windows doesn't allow in names (`< > " | ? *`), Windows device names, names ending in a dot or
/// space, or a folder link that leads out of the project. The same rules on every system: folders get shared.
pub(crate) fn safe_path(root: &Path, rel: &str) -> R<PathBuf> {
    let refuse = || Err(format!("`{rel}` is not a path inside the project"));
    if rel.is_empty() || rel.len() > 1024 || rel.starts_with('/') || rel.chars().any(|c| c.is_control() || matches!(c, '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')) {
        return refuse();
    }
    let mut p = root.to_path_buf();
    for c in rel.split('/') {
        let stem = c.split('.').next().unwrap_or("");
        if c.is_empty() || c == "." || c == ".." || reserved(stem) || c.ends_with('.') || c.ends_with(' ') {
            return refuse();
        }
        p.push(c);
    }
    let root_c = root.canonicalize().map_err(|x| format!("{}: {x}", root.display()))?;
    let mut probe = p.parent().map(Path::to_path_buf);
    while let Some(d) = probe {
        if d.exists() {
            let dc = d.canonicalize().map_err(|x| x.to_string())?;
            if !dc.starts_with(&root_c) {
                return Err(format!("`{rel}` is in a folder that links outside the project"));
            }
            break;
        }
        probe = d.parent().map(Path::to_path_buf);
    }
    Ok(p)
}

#[derive(Clone, Debug, PartialEq)]
pub enum OnDisk {
    File,
    Link(String),
}

/// Env files on disk, four folders deep, examples left out, links reported (never followed). Leftover temp files of
/// an interrupted put-back (`.<name>.forge-tmp-<hex>`) are cleaned up on the way.
pub fn disk_files(root: &Path) -> Vec<(String, OnDisk)> {
    fn walk(root: &Path, rel: &str, depth: usize, out: &mut Vec<(String, OnDisk)>) {
        let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        for f in rd.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let Ok(meta) = std::fs::symlink_metadata(f.path()) else { continue };
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if meta.is_dir() && depth < 4 && !layers::SKIP_DIRS.contains(&name.as_str()) {
                walk(root, &child, depth + 1, out);
            } else if meta.is_file() && is_tmp(&name) {
                // Only leftovers: a put-back writing right now keeps its temp file.
                if meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > TMP_STALE) {
                    let _ = std::fs::remove_file(f.path());
                }
            } else if layers::is_env_file(&name) && !layers::is_example(&name) {
                if meta.file_type().is_symlink() {
                    let to = std::fs::read_link(f.path()).map(|t| slash(&t.to_string_lossy())).unwrap_or_default();
                    out.push((child, OnDisk::Link(to)));
                } else if meta.is_file() {
                    out.push((child, OnDisk::File));
                }
            }
        }
    }
    let mut out = vec![];
    walk(root, "", 0, &mut out);
    out.sort_by(|a, b| a.0.matches('/').count().cmp(&b.0.matches('/').count()).then(a.0.cmp(&b.0)));
    out
}

/// `.<name>.forge-tmp-<hex>`: only that exact shape.
fn is_tmp(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else { return false };
    let Some((head, hex)) = rest.rsplit_once(".forge-tmp-") else { return false };
    layers::is_env_file(head) && hex.len() == 12 && hex.chars().all(|c| c.is_ascii_hexdigit())
}

/// A real env file name: `.env`, `.env.local`, ... (not examples, not `.envrc`).
pub fn is_env_name(n: &str) -> bool {
    layers::is_env_file(n) && !layers::is_example(n)
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

fn dir_of(rel: &str) -> &str {
    rel.rsplit_once('/').map(|x| x.0).unwrap_or("")
}

/// Writes next to the target, owner-only, flushed, then renames over it (also replaces on Windows). The temp file is
/// gone on every way out.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8], mode: Option<u32>) -> R<()> {
    write_via_tmp(path, bytes, mode, |tmp| std::fs::rename(tmp, path).map_err(|x| format!("{}: {x}", path.display())))
}

/// Like `write_atomic`, but never over anything: when something is at `path` by the time the file lands (made
/// meanwhile, a link, a file Forge can't read), nothing is written and the answer is 409.
pub(crate) fn write_new(path: &Path, bytes: &[u8], mode: Option<u32>) -> RE<()> {
    let taken = || conflict(format!("Something is at {} now, so Forge left it alone. Look again.", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
    let mut exists = false;
    let r = write_via_tmp(path, bytes, mode, |tmp| match std::fs::hard_link(tmp, path) {
        Ok(()) => {
            let _ = std::fs::remove_file(tmp);
            Ok(())
        }
        Err(x) if x.kind() == std::io::ErrorKind::AlreadyExists => {
            exists = true;
            Err(x.to_string())
        }
        // No hard links here (some mounts): create-new is just as safe against clobbering, only not all at once.
        Err(_) => {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|x| {
                exists = x.kind() == std::io::ErrorKind::AlreadyExists;
                x.to_string()
            })?;
            let w = f.write_all(bytes).and_then(|_| f.sync_all());
            if let Err(x) = w {
                drop(f);
                let _ = std::fs::remove_file(path);
                return Err(format!("{}: {x}", path.display()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode.unwrap_or(0o600) & 0o777));
            }
            let _ = std::fs::remove_file(tmp);
            Ok(())
        }
    });
    match r {
        Ok(()) => Ok(()),
        Err(_) if exists => Err(taken()),
        Err(x) => Err(bad(x)),
    }
}

/// The bytes into an owner-only temp file next to `path`, flushed, then `land` puts it in place. The temp file is
/// gone on every way out.
fn write_via_tmp(path: &Path, bytes: &[u8], mode: Option<u32>, land: impl FnOnce(&Path) -> R<()>) -> R<()> {
    let dir = path.parent().ok_or("no folder")?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = dir.join(format!(".{name}.forge-tmp-{}", crate::vault::hex(&crate::vault::random_bytes::<6>())));
    let r = (|| -> R<()> {
        crate::vault::write_private(&tmp, bytes)?;
        std::fs::File::open(&tmp).and_then(|f| f.sync_all()).map_err(|x| x.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // chmod is a no-op on some mounts (WSL drvfs): never an error.
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode.unwrap_or(0o600) & 0o777));
        }
        #[cfg(not(unix))]
        let _ = mode;
        land(&tmp)
    })();
    let _ = std::fs::remove_file(&tmp);
    r
}

/// What is at a path, for a put-back: None only when nothing is there at all. A link, a folder or a file Forge
/// can't read is never "free" (409), so it is never written over without the person seeing it.
fn at_path(path: &Path) -> RE<Option<Vec<u8>>> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match std::fs::symlink_metadata(path) {
        Err(x) if x.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(x) => Err(conflict(format!("Forge can't look at {name} ({}), so it left it alone.", plain_io(&x)))),
        Ok(m) if m.file_type().is_symlink() => Err(conflict(format!("{name} is a link now. Remove the link first, then put the file back."))),
        Ok(m) if !m.is_file() => Err(conflict(format!("{name} is a folder or something other than a file."))),
        Ok(_) => take(path).map(|t| Some(t.bytes)).map_err(|x| conflict(format!("Forge can't read the {name} that's there ({x}), so it left it alone."))),
    }
}

/// An OS error in plain words (no paths, no error codes).
pub(crate) fn plain_io(x: &std::io::Error) -> &'static str {
    use std::io::ErrorKind::*;
    match x.kind() {
        NotFound => "it isn't there",
        PermissionDenied => "no permission",
        AlreadyExists => "something is there already",
        _ => "the system said no",
    }
}

// git ----------------------------------------------------------------------------------------------------------------

/// `tracked | untracked | ignored | none` (no repo or no git) for each path, two git calls per project.
pub(crate) fn git_states(root: &Path, rels: &[String]) -> BTreeMap<String, &'static str> {
    let mut out: BTreeMap<String, &'static str> = rels.iter().map(|r| (r.clone(), "none")).collect();
    if rels.is_empty() {
        return out;
    }
    let git = |args: &[&str]| crate::ext::git::git(root, args, 10).ok();
    if !git(&["rev-parse", "--is-inside-work-tree"]).is_some_and(|o| o.ok() && o.out.trim() == "true") {
        return out;
    }
    let mut a: Vec<&str> = vec!["ls-files", "-z", "--"];
    a.extend(rels.iter().map(String::as_str));
    let tracked: BTreeSet<String> = git(&a).map(|o| o.out.split('\0').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default();
    let mut a: Vec<&str> = vec!["check-ignore", "--"];
    a.extend(rels.iter().map(String::as_str));
    let ignored: BTreeSet<String> = git(&a).map(|o| o.out.split('\n').filter(|x| !x.is_empty()).map(String::from).collect()).unwrap_or_default();
    for r in rels {
        out.insert(r.clone(), if tracked.contains(r) { "tracked" } else if ignored.contains(r) { "ignored" } else { "untracked" });
    }
    out
}

/// Adds `/<rel>` to the project's `.gitignore` (made if missing) under one marker comment. Returns exactly what it
/// appended, so Undo can take it out again; None when the line was there.
pub(crate) fn ensure_ignored(root: &Path, rel: &str) -> R<Option<String>> {
    let gi = root.join(".gitignore");
    let text = std::fs::read_to_string(&gi).unwrap_or_default();
    let line = format!("/{rel}");
    if text.lines().any(|l| l.trim() == line || l.trim() == rel) {
        return Ok(None);
    }
    let mut add = String::new();
    if !text.is_empty() && !text.ends_with('\n') {
        add.push('\n');
    }
    if !text.contains(GITIGNORE_MARK) {
        add.push_str(GITIGNORE_MARK);
        add.push('\n');
    }
    add.push_str(&line);
    add.push('\n');
    use std::io::Write;
    std::fs::OpenOptions::new().create(true).append(true).open(&gi).and_then(|mut f| f.write_all(add.as_bytes())).map_err(|x| format!(".gitignore: {x}"))?;
    Ok(Some(add))
}

/// Takes `added` off the end of `.gitignore` when it is still the last thing there.
fn unignore(root: &Path, added: &str) {
    let gi = root.join(".gitignore");
    let Ok(text) = std::fs::read_to_string(&gi) else { return };
    if let Some(rest) = text.strip_suffix(added) {
        let _ = if rest.is_empty() { std::fs::remove_file(&gi) } else { std::fs::write(&gi, rest) };
    }
}

// where values go ------------------------------------------------------------------------------------------------------

/// The section and environment a file's values belong to, and why (plain words).
pub fn suggest_target(e: &Engine, p: &Project, rel: &str) -> (Layer, Option<String>) {
    let dir = dir_of(rel);
    let mut layer = Layer::Project(p.id.clone());
    if !dir.is_empty() {
        let mut best: Vec<(usize, crate::store::Service)> = vec![];
        for s in e.store.services(Some(&p.id)) {
            let cwd = slash(s.cwd.trim_start_matches("./"));
            if cwd.is_empty() || cwd == "." {
                continue;
            }
            if dir == cwd || dir.starts_with(&format!("{cwd}/")) {
                best.push((cwd.len(), s));
            }
        }
        let top = best.iter().map(|x| x.0).max();
        let at_top: Vec<&crate::store::Service> = best.iter().filter(|x| Some(x.0) == top).map(|x| &x.1).collect();
        if at_top.len() == 1 {
            layer = Layer::Service { project: p.id.clone(), id: at_top[0].id.clone(), name: at_top[0].name.clone() };
        }
    }
    (layer, env_for_name(e, p, file_name(rel)))
}

/// `.env` -> the run environment, `.env.production` -> prod ...; None: kept in the vault, values not imported.
fn env_for_name(e: &Engine, p: &Project, name: &str) -> Option<String> {
    let base = name.strip_suffix(".local").unwrap_or(name);
    let suffix = base.strip_prefix(".env").unwrap_or("").trim_start_matches('.');
    match suffix {
        "" => Some(p.run_env.clone()),
        "development" | "dev" => Some("dev".into()),
        "production" | "prod" => Some("prod".into()),
        "staging" | "stage" => Some("staging".into()),
        "keys" => Some("dev".into()),
        "test" => None,
        s => layers::find_env(e, p, s),
    }
}

/// Order inside one section and environment, lowest first: `.env`, `.env.<env>`, `.env.local`, `.env.<env>.local`.
fn precedence(rel: &str) -> u8 {
    let n = file_name(rel);
    match (n == ".env", n == ".env.local", n.ends_with(".local")) {
        (true, _, _) => 0,
        (_, true, _) => 2,
        (_, _, true) => 3,
        _ => 1,
    }
}

fn layer_words(l: &Layer) -> String {
    match l {
        Layer::Service { name, .. } => format!("Only for {name}"),
        Layer::Group(_) => "The whole group".into(),
        Layer::Project(_) => "Whole project".into(),
    }
}

fn why_not_movable(rel: &str) -> Option<&'static str> {
    (file_name(rel) == ".env.vault").then_some("This is dotenv-vault's encrypted file. It is meant to stay in git.")
}

// storage --------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct FileRec {
    pub id: i64,
    pub project_id: String,
    pub project_path: String,
    pub rel: String,
    pub layer: String,
    pub env: String,
    /// The file's own random id, sealed into every copy: copies open under this file only, whatever project id it
    /// has now. Empty on rows from before it existed (then the project id is in the seal).
    uid: String,
}

#[derive(Clone, Debug)]
pub struct VerRec {
    pub n: i64,
    pub reason: String,
    sealed: String,
    pub fp: String,
    pub size: i64,
    pub mtime: Option<i64>,
    pub mode: Option<i64>,
    pub shape: Value,
    pub names: Vec<String>,
    pub git: String,
    pub created_at: i64,
}

/// Every stored file, whatever project it belonged to.
fn all_recs(e: &Engine) -> Vec<FileRec> {
    upgrade_once(e);
    raw_recs(e)
}

fn raw_recs(e: &Engine) -> Vec<FileRec> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT id, project_id, project_path, rel_path, layer, env, uid FROM env_files ORDER BY rel_path")?;
            st.query_map([], |r| Ok(FileRec { id: r.get(0)?, project_id: r.get(1)?, project_path: r.get(2)?, rel: r.get(3)?, layer: r.get(4)?, env: r.get(5)?, uid: r.get(6)? }))?.collect()
        })
        .unwrap_or_default()
}

/// A project's stored files: its id and its folder both match (an id reused by another folder never sees them).
fn recs(e: &Engine, p: &Project) -> Vec<FileRec> {
    let path = slash(&p.path);
    all_recs(e).into_iter().filter(|r| r.project_id == p.id && same_path(&r.project_path, &path)).collect()
}

fn rec(e: &Engine, p: &Project, rel: &str) -> Option<FileRec> {
    recs(e, p).into_iter().find(|r| same_path(&r.rel, rel))
}

/// A project id kept for files of a removed project: never a live project's id, unique per removal.
fn tomb_id(pid: &str) -> String {
    format!("{}~gone-{}-{}", pid.split('~').next().unwrap_or(pid), crate::store::now(), crate::vault::hex(&crate::vault::random_bytes::<2>()))
}

/// The id a person knew the project by.
fn shown_id(pid: &str) -> &str {
    pid.split('~').next().unwrap_or(pid)
}

/// Rows under `p`'s id but from another folder (an id that once belonged to a different project) move aside, so
/// `p` never inherits them or writes its versions into them.
fn fence(e: &Engine, p: &Project) {
    let path = slash(&p.path);
    for r in all_recs(e).into_iter().filter(|r| r.project_id == p.id && !same_path(&r.project_path, &path)) {
        let _ = e.store.with(|c| c.execute("UPDATE env_files SET project_id=? WHERE id=?", params![tomb_id(&r.project_id), r.id]));
        changed();
    }
}

/// After a project is removed: its files' rows move to an id no project gets again. Settings lists them; adding the
/// folder back adopts them by path.
pub fn set_aside(e: &Engine, p: &Project) {
    for r in recs(e, p) {
        let _ = e.store.with(|c| c.execute("UPDATE env_files SET project_id=? WHERE id=?", params![tomb_id(&r.project_id), r.id]));
    }
    changed();
}

/// Some stored file still carries this project id (a new project must pick another).
pub fn id_in_use(e: &Engine, pid: &str) -> bool {
    e.store.with(|c| c.query_row("SELECT count(*) FROM env_files WHERE project_id=?", [pid], |r| r.get::<_, i64>(0))).unwrap_or(0) > 0
}

/// Rows from before per-file ids (sealed under their project id): each gets its own id and its versions are sealed
/// again under it, once per data folder and process.
fn upgrade_once(e: &Engine) {
    static DONE: OnceLock<Mutex<BTreeSet<PathBuf>>> = OnceLock::new();
    {
        let mut d = DONE.get_or_init(Default::default).lock().unwrap();
        if !d.insert(e.data.clone()) {
            return;
        }
    }
    for r in raw_recs(e).into_iter().filter(|r| r.uid.is_empty()) {
        let uid = new_uid();
        let new = FileRec { uid: uid.clone(), ..r.clone() };
        let s = e.vault.sealer();
        let vs: Vec<(i64, String)> = ver_rows(e, r.id, None).into_iter().filter_map(|v| open_version(e, &r, &v).map(|b| (v.n, s.seal_bytes(&b, &aad_of(&new))))).collect();
        let _ = e.store.with(|c| {
            let tx = c.unchecked_transaction()?;
            for (n, sealed) in &vs {
                tx.execute("UPDATE env_file_versions SET sealed=? WHERE file_id=? AND n=?", params![sealed, r.id, n])?;
            }
            tx.execute("UPDATE env_files SET uid=? WHERE id=?", params![uid, r.id])?;
            tx.commit()
        });
    }
}

fn new_uid() -> String {
    crate::vault::hex(&crate::vault::random_bytes::<16>())
}

fn ver_rows(e: &Engine, file_id: i64, n: Option<i64>) -> Vec<VerRec> {
    e.store
        .with(|c| {
            let mut st = c.prepare(
                "SELECT n, reason, sealed, fp, size, mtime, mode, shape, names, git, created_at FROM env_file_versions WHERE file_id=?1 AND (?2 IS NULL OR n=?2) ORDER BY n DESC",
            )?;
            st.query_map(params![file_id, n], |r| {
                Ok(VerRec {
                    n: r.get(0)?,
                    reason: r.get(1)?,
                    sealed: r.get(2)?,
                    fp: r.get(3)?,
                    size: r.get(4)?,
                    mtime: r.get(5)?,
                    mode: r.get(6)?,
                    shape: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or(json!({})),
                    names: serde_json::from_str(&r.get::<_, String>(8)?).unwrap_or_default(),
                    git: r.get(9)?,
                    created_at: r.get(10)?,
                })
            })?
            .collect()
        })
        .unwrap_or_default()
}

fn newest(e: &Engine, file_id: i64) -> Option<VerRec> {
    ver_rows(e, file_id, None).into_iter().next()
}

fn open_version(e: &Engine, r: &FileRec, v: &VerRec) -> Option<Vec<u8>> {
    e.vault.sealer().open_bytes(&v.sealed, &aad_of(r))
}

struct Taken {
    bytes: Vec<u8>,
    mtime: Option<i64>,
    mode: Option<i64>,
}

/// Reads a file without following a link: opened as the link itself (O_NOFOLLOW / FILE_FLAG_OPEN_REPARSE_POINT) and
/// checked on the open handle, so a link swapped in between two looks can't make Forge read a file elsewhere.
fn take(path: &Path) -> R<Taken> {
    use std::io::Read;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let not_there = |x: std::io::Error| if x.kind() == std::io::ErrorKind::NotFound { format!("{name} isn't in the folder any more.") } else { format!("Forge can't read {name} ({}).", plain_io(&x)) };
    if std::fs::symlink_metadata(path).map_err(not_there)?.file_type().is_symlink() {
        return Err("It's a link to another file: move the file it points to.".into());
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        o.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut f = o.open(path).map_err(|x| {
        #[cfg(unix)]
        if x.raw_os_error() == Some(libc::ELOOP) {
            return "It's a link to another file: move the file it points to.".to_string();
        }
        not_there(x)
    })?;
    let meta = f.metadata().map_err(not_there)?;
    if meta.file_type().is_symlink() {
        return Err("It's a link to another file: move the file it points to.".into());
    }
    if !meta.is_file() {
        return Err("It isn't a file.".into());
    }
    if meta.len() > MAX_SIZE {
        return Err("This is too big to be an env file.".into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    f.by_ref().take(MAX_SIZE + 1).read_to_end(&mut bytes).map_err(not_there)?;
    if bytes.len() as u64 > MAX_SIZE {
        return Err("This is too big to be an env file.".into());
    }
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as i64);
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        Some((meta.permissions().mode() & 0o777) as i64)
    };
    #[cfg(not(unix))]
    let mode = None;
    Ok(Taken { bytes, mtime, mode })
}

/// Keeps `t` as the newest version of `rel` (one transaction), unless the newest already holds these bytes. Then
/// opens it again and compares: the caller removes nothing unless this returns Ok. Returns (version n, new?).
#[allow(clippy::too_many_arguments)]
fn keep_version(e: &Engine, p: &Project, rel: &str, layer: &str, env: &str, t: &Taken, git: &str, reason: &str) -> R<(i64, bool)> {
    fence(e, p);
    let doc = dotenv::parse(&t.bytes);
    let fp = e.vault.sealer().fingerprint(&t.bytes);
    let rel = rec(e, p, rel).map(|r| r.rel).unwrap_or_else(|| rel.to_string());
    let sealer = e.vault.sealer();
    let now = crate::store::now();
    let path = slash(&p.path);
    let (n, new) = e.store.with(|c| {
        // The caller removes the other copy next: this commit must be on disk first, even if the power goes then
        // (NORMAL can lose the last commits after a power cut; FULL syncs the log when it commits).
        c.execute_batch("PRAGMA synchronous=FULL")?;
        let r: rusqlite::Result<(i64, bool)> = (|| {
            let tx = c.unchecked_transaction()?;
            tx.execute(
                "INSERT INTO env_files(project_id, project_path, rel_path, layer, env, on_disk, created_at, updated_at, uid) VALUES(?,?,?,?,?,1,?,?,?)
                 ON CONFLICT(project_id, rel_path) DO UPDATE SET layer=excluded.layer, env=excluded.env, updated_at=excluded.updated_at",
                params![p.id, path, rel, layer, env, now, now, new_uid()],
            )?;
            let fr: FileRec = tx.query_row("SELECT id, project_id, project_path, rel_path, layer, env, uid FROM env_files WHERE project_id=? AND rel_path=?", params![p.id, rel], |r| {
                Ok(FileRec { id: r.get(0)?, project_id: r.get(1)?, project_path: r.get(2)?, rel: r.get(3)?, layer: r.get(4)?, env: r.get(5)?, uid: r.get(6)? })
            })?;
            let id = fr.id;
            let last: Option<(i64, String)> = tx.query_row("SELECT n, fp FROM env_file_versions WHERE file_id=? ORDER BY n DESC LIMIT 1", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            if let Some((n, f)) = &last
                && *f == fp
            {
                tx.commit()?;
                return Ok((*n, false));
            }
            let n = last.as_ref().map(|x| x.0).unwrap_or(0) + 1;
            let reason = if reason == "moved" && last.is_some() { "moved again" } else { reason };
            let sealed = sealer.seal_bytes(&t.bytes, &aad_of(&fr));
            tx.execute(
                "INSERT INTO env_file_versions(file_id, n, reason, sealed, fp, size, mtime, mode, shape, names, git, created_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
                params![id, n, reason, sealed, fp, t.bytes.len() as i64, t.mtime, t.mode, json!(doc.shape).to_string(), json!(doc.names()).to_string(), git, now],
            )?;
            tx.execute("DELETE FROM env_file_versions WHERE file_id=? AND n<=?", params![id, n - KEEP_FILE_VERSIONS])?;
            tx.commit()?;
            Ok((n, true))
        })();
        let back = c.execute_batch("PRAGMA synchronous=NORMAL");
        let r = r?;
        back?;
        Ok(r)
    })?;
    // Proven before anything is removed: the copy opens to exactly these bytes.
    let r = rec(e, p, &rel).ok_or("the copy wasn't saved")?;
    let v = ver_rows(e, r.id, Some(n)).into_iter().next().ok_or("the copy wasn't saved")?;
    if open_version(e, &r, &v).as_deref() != Some(t.bytes.as_slice()) {
        return Err("Forge couldn't read its copy back, so nothing was removed.".into());
    }
    changed();
    Ok((n, new))
}

// rows -----------------------------------------------------------------------------------------------------------------

/// Rows the project's folder had before it came (back) into Forge under another id: adopted by path.
fn relink(e: &Engine, p: &Project) {
    fence(e, p);
    let path = slash(&p.path);
    let known: BTreeSet<String> = e.store.projects().into_iter().map(|x| x.id).collect();
    let mut mine: Vec<String> = recs(e, p).into_iter().map(|r| r.rel).collect();
    // Copies are sealed to their file's own id, so a new project id needs no sealing again.
    for r in all_recs(e).into_iter().filter(|r| !known.contains(&r.project_id) && same_path(&r.project_path, &path)) {
        if mine.iter().any(|m| same_path(m, &r.rel)) {
            continue;
        }
        if e.store.with(|c| c.execute("UPDATE env_files SET project_id=?, project_path=? WHERE id=?", params![p.id, path, r.id])).is_ok() {
            mine.push(r.rel.clone());
        }
        changed();
    }
}

struct Ctx {
    vals: BTreeMap<(String, String), Vals>,
}

impl Ctx {
    fn values(&mut self, e: &Engine, l: &Layer, env: &str) -> &Vals {
        self.vals.entry((l.file_owner(e), env.to_string())).or_insert_with(|| e.vault.values(&l.file_owner(e), env).unwrap_or_default())
    }
}

fn compose_mentions(root: &Path, rel: &str) -> bool {
    ["docker-compose.yml", "docker-compose.yaml", "compose.yml", "compose.yaml"].iter().any(|f| {
        std::fs::read_to_string(root.join(f)).is_ok_and(|t| t.contains("env_file") && (t.contains(&format!("./{rel}")) || t.lines().any(|l| l.trim().trim_start_matches("- ").trim_matches(|c| c == '"' || c == '\'') == rel)))
    })
}

/// Every env file of a project, on disk and in the vault, merged by path. Names, counts and states only.
pub fn scan(e: &Engine, p: &Project) -> Vec<Value> {
    relink(e, p);
    let root = Path::new(&p.path);
    let disk = disk_files(root);
    let stored = recs(e, p);
    let mut rels: Vec<String> = disk.iter().map(|d| d.0.clone()).collect();
    for r in &stored {
        if !rels.iter().any(|x| same_path(x, &r.rel)) {
            rels.push(r.rel.clone());
        }
    }
    rels.sort_by(|a, b| a.matches('/').count().cmp(&b.matches('/').count()).then(a.cmp(b)));
    let git = git_states(root, &disk.iter().filter(|d| d.1 == OnDisk::File).map(|d| d.0.clone()).collect::<Vec<_>>());
    let links: Vec<(String, String)> = disk.iter().filter_map(|(r, k)| if let OnDisk::Link(to) = k { Some((r.clone(), to.clone())) } else { None }).collect();
    let ops = undo_ops(e);
    let mut cx = Ctx { vals: BTreeMap::new() };
    let mut out = vec![];
    for rel in rels {
        let on = disk.iter().find(|d| same_path(&d.0, &rel)).map(|d| d.1.clone());
        let sr = stored.iter().find(|r| same_path(&r.rel, &rel)).cloned();
        let nv = sr.as_ref().and_then(|r| newest(e, r.id));
        let count = sr.as_ref().map(|r| ver_rows(e, r.id, None).len()).unwrap_or(0);
        if let Some(OnDisk::Link(to)) = &on {
            out.push(json!({"file": rel, "state": "link", "link": {"to": to}, "names": [], "count": 0, "movable": false, "why": "It's a link. Move the file it points to; this link keeps working once you put that back.", "warnings": [], "versions": count}));
            continue;
        }
        let (layer, env, gone) = match &sr {
            Some(r) => match Layer::parse(e, p, Some(&r.layer)) {
                Ok(l) => (l, (!r.env.is_empty()).then(|| r.env.clone()), false),
                Err(_) => (Layer::Project(p.id.clone()), (!r.env.is_empty()).then(|| r.env.clone()), true),
            },
            None => {
                let (l, env) = suggest_target(e, p, &rel);
                (l, env, false)
            }
        };
        let disk_bytes = on.as_ref().and_then(|_| take(&root.join(&rel)).ok());
        let doc = disk_bytes.as_ref().map(|t| dotenv::parse(&t.bytes));
        let disk_fp = disk_bytes.as_ref().map(|t| e.vault.sealer().fingerprint(&t.bytes));
        let state = match (&on, &nv) {
            (Some(_), Some(v)) if disk_fp.as_deref() == Some(v.fp.as_str()) => "both-same",
            (Some(_), Some(_)) => "both-changed",
            (Some(_), None) => "folder",
            (None, _) => "vault",
        };
        let names: Vec<String> = match &doc {
            Some(d) => d.names(),
            None => nv.as_ref().map(|v| v.names.clone()).unwrap_or_default(),
        };
        let mut conflicts: Vec<String> = vec![];
        if let (Some(d), Some(env)) = (&doc, &env)
            && matches!(state, "folder" | "both-changed")
        {
            let have = cx.values(e, &layer, env);
            conflicts = d.values().iter().filter(|(k, v)| have.get(*k).is_some_and(|x| x != *v)).map(|(k, _)| k.clone()).collect();
        }
        let mut warnings: Vec<&str> = vec![];
        let g = git.get(&rel).copied().unwrap_or(if on.is_some() { "none" } else { "" });
        if on.is_some() {
            if g == "tracked" {
                warnings.push("tracked");
            }
            if compose_mentions(root, &rel) {
                warnings.push("compose");
            }
        }
        if let Some(d) = &doc {
            if !d.shape.dups.is_empty() {
                warnings.push("dups");
            }
            if !d.shape.refs.is_empty() {
                warnings.push("refs");
            }
            if d.shape.encrypted {
                warnings.push("encrypted");
            }
        }
        if file_name(&rel) == ".env.keys" {
            warnings.push("keys");
        }
        if env.is_none() {
            warnings.push("notImported");
        }
        if gone {
            warnings.push("serviceGone");
        }
        let linked_here: Vec<&String> = links.iter().filter(|(l, to)| resolve_link(l, to).is_some_and(|x| same_path(&x, &rel))).map(|x| &x.0).collect();
        if !linked_here.is_empty() {
            warnings.push("linkedHere");
        }
        let held = layers::project_layers(e, p);
        let missing: Vec<&String> = if on.is_some() {
            let mut all: BTreeSet<String> = BTreeSet::new();
            for l in &held {
                for x in layers::env_slugs(e, p) {
                    all.extend(cx.values(e, l, &x).keys().cloned());
                }
            }
            names.iter().filter(|n| !all.contains(*n)).collect()
        } else {
            vec![]
        };
        out.push(json!({
            "file": rel, "state": state, "layer": layer.key(), "layerWords": layer_words(&layer), "env": env.clone().unwrap_or_default(),
            "names": names, "count": names.len(), "inVault": names.len() - missing.len(), "missing": missing, "conflicts": conflicts,
            "dups": doc.as_ref().map(|d| d.shape.dups.clone()).unwrap_or_default(),
            "multiline": doc.as_ref().map(|d| d.shape.multiline.len()).unwrap_or(0),
            "problems": doc.as_ref().map(|d| json!(d.problems)).unwrap_or(json!([])),
            "git": g, "size": disk_bytes.as_ref().map(|t| t.bytes.len() as i64).or(nv.as_ref().map(|v| v.size)),
            "versions": count, "newest": nv.as_ref().map(|v| json!({"n": v.n, "at": v.created_at, "reason": v.reason})),
            "movable": why_not_movable(&rel).is_none() && on.is_some(), "why": why_not_movable(&rel),
            "warnings": warnings, "linkedFrom": linked_here, "undo": ops.get(&(p.id.clone(), rel.clone())),
        }));
    }
    out
}

/// A link's target as a project path (`apps/web/.env -> ../../.env` = `.env`), None when it leaves the project.
fn resolve_link(link: &str, to: &str) -> Option<String> {
    if to.starts_with('/') || to.contains(':') {
        return None;
    }
    let mut parts: Vec<&str> = dir_of(link).split('/').filter(|x| !x.is_empty()).collect();
    for c in to.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    Some(parts.join("/"))
}

pub fn files_view(e: &Engine, p: &Project) -> Value {
    let root = Path::new(&p.path);
    json!({"files": scan(e, p), "gitRepo": root.join(".git").exists()})
}

// move -----------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct MoveReq {
    pub rel: String,
    pub layer: Option<String>,
    pub env: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Conflicts {
    #[default]
    KeepForge,
    UseFile,
}

#[derive(Clone, Debug)]
pub struct MoveOpts {
    pub conflicts: Conflicts,
    pub gitignore: bool,
    /// you | claude | find-projects
    pub source: &'static str,
}

/// `files: [{file, layer?, env?}] | ["rel"] | "all"` from a request body; "all" = every movable file in the folder.
pub fn reqs_from(e: &Engine, p: &Project, v: &Value) -> Vec<MoveReq> {
    match v {
        Value::Array(a) => a
            .iter()
            .filter_map(|x| match x {
                Value::String(s) => Some(MoveReq { rel: s.clone(), ..Default::default() }),
                Value::Object(_) => Some(MoveReq {
                    rel: x["file"].as_str()?.to_string(),
                    layer: x["layer"].as_str().filter(|s| !s.is_empty()).map(String::from),
                    env: x["env"].as_str().map(String::from),
                }),
                _ => None,
            })
            .collect(),
        _ => disk_files(Path::new(&p.path)).into_iter().filter(|(r, k)| *k == OnDisk::File && why_not_movable(r).is_none()).filter(|(r, _)| !in_vault_same(e, p, r)).map(|(rel, _)| MoveReq { rel, ..Default::default() }).collect(),
    }
}

fn in_vault_same(e: &Engine, p: &Project, rel: &str) -> bool {
    let Some(r) = rec(e, p, rel) else { return false };
    let Some(v) = newest(e, r.id) else { return false };
    take(&Path::new(&p.path).join(rel)).is_ok_and(|t| e.vault.sealer().fingerprint(&t.bytes) == v.fp)
}

struct Planned {
    req: MoveReq,
    layer: Option<Layer>,
    env: Option<String>,
    doc: Option<Doc>,
    err: Option<String>,
}

/// Each request planned, in the order values apply. Only env files the scan finds in the folder can move: never
/// `src/main.rs`, `package.json` or `.git/config`, whoever asks.
fn plan_all(e: &Engine, p: &Project, reqs: &[MoveReq]) -> Vec<Planned> {
    let disk = disk_files(Path::new(&p.path));
    ordered(reqs.iter().map(|r| plan_one(e, p, r, &disk)).collect())
}

fn plan_one(e: &Engine, p: &Project, r: &MoveReq, disk: &[(String, OnDisk)]) -> Planned {
    let mut pl = Planned { req: r.clone(), layer: None, env: None, doc: None, err: None };
    let path = match safe_path(Path::new(&p.path), &r.rel) {
        Ok(x) => x,
        Err(x) => {
            pl.err = Some(x);
            return pl;
        }
    };
    if !is_env_name(file_name(&r.rel)) {
        pl.err = Some(format!("{} isn't an env file. Only files like .env and .env.local can move into the vault.", r.rel));
        return pl;
    }
    match disk.iter().find(|d| same_path(&d.0, &r.rel)) {
        Some((_, OnDisk::File)) => {}
        Some((_, OnDisk::Link(_))) => {
            pl.err = Some("It's a link to another file: move the file it points to.".into());
            return pl;
        }
        None => {
            pl.err = Some(if std::fs::symlink_metadata(&path).is_ok() { format!("Forge doesn't look for env files in {} (too deep, or in a folder it skips).", r.rel) } else { format!("{} isn't in the folder any more.", r.rel) });
            return pl;
        }
    }
    if let Some(w) = why_not_movable(&r.rel) {
        pl.err = Some(w.into());
        return pl;
    }
    match take(&path) {
        Ok(t) => pl.doc = Some(dotenv::parse(&t.bytes)),
        Err(x) => {
            pl.err = Some(x);
            return pl;
        }
    }
    let stored = rec(e, p, &r.rel);
    let (sl, senv) = suggest_target(e, p, &r.rel);
    let layer = match r.layer.as_deref().or(stored.as_ref().map(|s| s.layer.as_str())) {
        Some(k) => Layer::parse(e, p, Some(k)),
        None => Ok(sl),
    };
    match layer {
        Ok(Layer::Group(_)) => pl.err = Some("Pick the whole project or one of its services.".into()),
        Ok(l) => pl.layer = Some(l),
        Err(x) => pl.err = Some(x),
    }
    pl.env = match r.env.as_deref().or(stored.as_ref().map(|s| s.env.as_str())) {
        Some("") => None,
        Some(x) if layers::valid_slug(x) => Some(x.to_string()),
        Some(x) => {
            pl.err = Some(format!("`{x}` is not an environment"));
            None
        }
        None => senv,
    };
    pl
}

/// Files of one request in the order their values apply: per section and environment, the framework's order.
fn ordered(mut v: Vec<Planned>) -> Vec<Planned> {
    v.sort_by_key(|x| (x.layer.as_ref().map(|l| l.key()).unwrap_or_default(), x.env.clone().unwrap_or_default(), precedence(&x.req.rel), x.req.rel.matches('/').count()));
    v
}

/// What moving would do, per file: where values go, names that differ from Forge's, duplicates, which file's value
/// wins when several files fill one section, and the warnings. Names only.
pub fn move_plan(e: &Engine, p: &Project, reqs: &[MoveReq]) -> Value {
    let planned = plan_all(e, p, reqs);
    let rels: Vec<String> = planned.iter().map(|x| x.req.rel.clone()).collect();
    let git = git_states(Path::new(&p.path), &rels);
    let mut cx = Ctx { vals: BTreeMap::new() };
    let mut winner: BTreeMap<(String, String, String), String> = BTreeMap::new();
    let mut seen: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    for x in &planned {
        if let (Some(l), Some(env), Some(d)) = (&x.layer, &x.env, &x.doc) {
            for n in d.values().keys() {
                let k = (l.key(), env.clone(), n.clone());
                *seen.entry(k.clone()).or_default() += 1;
                winner.insert(k, x.req.rel.clone());
            }
        }
    }
    let files: Vec<Value> = planned
        .iter()
        .map(|x| {
            let Some(d) = &x.doc else { return json!({"file": x.req.rel, "movable": false, "why": x.err}) };
            let mut conflicts = vec![];
            let mut precedence_notes = vec![];
            if let (Some(l), Some(env)) = (&x.layer, &x.env) {
                let have = cx.values(e, l, env).clone();
                for (k, v) in d.values() {
                    let key = (l.key(), env.clone(), k.clone());
                    if seen.get(&key).copied().unwrap_or(0) > 1 && winner.get(&key) != Some(&x.req.rel) {
                        precedence_notes.push(json!({"name": k, "from": winner[&key]}));
                    } else if have.get(&k).is_some_and(|h| *h != v) {
                        conflicts.push(k);
                    }
                }
            }
            let g = git.get(&x.req.rel).copied().unwrap_or("none");
            let mut warnings: Vec<&str> = vec![];
            if g == "tracked" {
                warnings.push("tracked");
            }
            if !d.shape.refs.is_empty() {
                warnings.push("refs");
            }
            if d.shape.encrypted {
                warnings.push("encrypted");
            }
            if compose_mentions(Path::new(&p.path), &x.req.rel) {
                warnings.push("compose");
            }
            if x.env.is_none() {
                warnings.push("notImported");
            }
            json!({
                "file": x.req.rel, "movable": x.err.is_none(), "why": x.err,
                "layer": x.layer.as_ref().map(|l| l.key()), "layerWords": x.layer.as_ref().map(layer_words), "env": x.env.clone().unwrap_or_default(),
                "names": d.names(), "count": d.names().len(), "conflicts": conflicts, "dups": d.shape.dups, "multiline": d.shape.multiline.len(),
                "refs": d.shape.refs.len(), "precedence": precedence_notes, "git": g, "warnings": warnings, "problems": d.problems,
            })
        })
        .collect();
    let sections: Vec<Value> = std::iter::once(json!({"layer": "project", "words": "Whole project"}))
        .chain(e.store.services(Some(&p.id)).into_iter().map(|s| json!({"layer": format!("service:{}", s.name), "words": format!("Only for {}", s.name)})))
        .collect();
    json!({"files": files, "sections": sections, "envs": layers::env_slugs(e, p), "envChoices": layers::env_choices(e, p), "gitRepo": Path::new(&p.path).join(".git").exists()})
}

// undo registry --------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct OpFile {
    project: String,
    rel: String,
    n: i64,
    layer: String,
    env: String,
    /// Each name the move set, with what it held before (None: it wasn't there). Values stay in this process only.
    before: Vec<(String, Option<String>)>,
    set: Vec<(String, String)>,
    gitignore: Option<String>,
}

#[derive(Clone, Debug)]
struct Op {
    data: PathBuf,
    at: Instant,
    files: Vec<OpFile>,
    undone: bool,
}

fn ops() -> &'static Mutex<BTreeMap<String, Op>> {
    static O: OnceLock<Mutex<BTreeMap<String, Op>>> = OnceLock::new();
    O.get_or_init(Default::default)
}

/// (project, file) -> the newest move that can still be undone.
fn undo_ops(e: &Engine) -> BTreeMap<(String, String), String> {
    let g = ops().lock().unwrap();
    let mut out = BTreeMap::new();
    for (id, op) in g.iter().filter(|(_, o)| o.data == e.data && !o.undone && o.at.elapsed() < UNDO_FOR) {
        for f in &op.files {
            out.insert((f.project.clone(), f.rel.clone()), id.clone());
        }
    }
    out
}

/// Moves files into the vault (7.1 of the spec, in that order: the copy is proven before the file goes).
pub fn move_files(e: &Engine, p: &Project, reqs: &[MoveReq], opt: &MoveOpts) -> Value {
    let (op, files) = move_inner(e, p, reqs, opt);
    let op = save_op(e, op);
    let moved = files.iter().filter(|f| f["moved"] == true).count();
    if opt.source == "claude" && moved > 0 {
        let text = format!("Claude moved {moved} env file{} of {} into the vault.", if moved == 1 { "" } else { "s" }, p.name);
        let _ = e.store.set_setting("envFileNotice", &json!({"at": crate::store::now(), "text": text, "op": op, "projectId": p.id}));
    }
    e.bump();
    json!({"op": op, "files": files})
}

fn save_op(e: &Engine, files: Vec<OpFile>) -> Option<String> {
    if files.is_empty() {
        return None;
    }
    let id = format!("envmove-{}-{}", crate::store::now(), crate::vault::hex(&crate::vault::random_bytes::<3>()));
    let mut g = ops().lock().unwrap();
    g.retain(|_, o| o.at.elapsed() < UNDO_FOR);
    g.insert(id.clone(), Op { data: e.data.clone(), at: Instant::now(), files, undone: false });
    Some(id)
}

fn move_inner(e: &Engine, p: &Project, reqs: &[MoveReq], opt: &MoveOpts) -> (Vec<OpFile>, Vec<Value>) {
    let root = Path::new(&p.path);
    let planned = plan_all(e, p, reqs);
    let git = git_states(root, &planned.iter().map(|x| x.req.rel.clone()).collect::<Vec<_>>());
    let mut op_files = vec![];
    let mut out = vec![];
    // Names this request already set per section/environment: a later file (nearer, in the framework's order) wins.
    let mut set_here: BTreeSet<(String, String, String)> = BTreeSet::new();
    for x in planned {
        let rel = x.req.rel.clone();
        let fail = |m: String| json!({"file": rel, "moved": false, "error": m});
        if let Some(m) = x.err {
            out.push(fail(m));
            continue;
        }
        let (Some(layer), Some(doc)) = (x.layer, x.doc) else { continue };
        let Ok(path) = safe_path(root, &rel) else { continue };
        // 2. Read once.
        let t = match take(&path) {
            Ok(t) => t,
            Err(m) => {
                out.push(fail(m));
                continue;
            }
        };
        let g = git.get(&rel).copied().unwrap_or("none");
        let env = x.env.clone().unwrap_or_default();
        // 4-5. The copy, proven.
        let n = match keep_version(e, p, &rel, &layer.key(), &env, &t, g, "moved") {
            Ok((n, _)) => n,
            Err(m) => {
                out.push(fail(m));
                continue;
            }
        };
        let stored_rel = rec(e, p, &rel).map(|r| r.rel).unwrap_or(rel.clone());
        // 6. Values, as one version of the section's history.
        let mut of = OpFile { project: p.id.clone(), rel: stored_rel.clone(), n, layer: layer.key(), env: env.clone(), before: vec![], set: vec![], gitignore: None };
        let (mut kept, mut used, mut added) = (vec![], vec![], vec![]);
        if !env.is_empty() {
            let vals = doc.values();
            let r = layers::change(e, &layer, &env, &format!("moved {rel} into the vault"), || {
                let now = e.vault.values(&layer.file_owner(e), &env)?;
                for (k, v) in &vals {
                    let mine = set_here.contains(&(layer.key(), env.clone(), k.clone()));
                    match now.get(k) {
                        Some(h) if h == v => continue,
                        Some(_) if !mine && opt.conflicts == Conflicts::KeepForge => {
                            kept.push(k.clone());
                            continue;
                        }
                        Some(h) => {
                            of.before.push((k.clone(), Some(h.clone())));
                            used.push(k.clone());
                        }
                        None => {
                            of.before.push((k.clone(), None));
                            added.push(k.clone());
                        }
                    }
                    e.vault.set(&layer.file_owner(e), &env, k, v)?;
                    of.set.push((k.clone(), v.clone()));
                    set_here.insert((layer.key(), env.clone(), k.clone()));
                }
                Ok(())
            });
            if let Err(m) = r {
                // The copy stays; so does the file.
                if !of.set.is_empty() {
                    op_files.push(of);
                }
                out.push(fail(format!("Values not saved: {m}. The file is still in the folder.")));
                continue;
            }
            if let Layer::Project(pid) = &layer {
                for (k, _) in &of.set {
                    e.secret_given(pid, k);
                }
            }
        }
        // 7. Out of git's way.
        if opt.gitignore && matches!(g, "untracked" | "tracked") {
            of.gitignore = ensure_ignored(root, &rel).ok().flatten();
        }
        // 8. Changed while we worked? Then it stays.
        let again = take(&path);
        if !again.as_ref().is_ok_and(|a| a.bytes == t.bytes && a.mtime == t.mtime) {
            op_files.push(of);
            out.push(fail(format!("{rel} changed while moving it. Nothing was removed; move it again.")));
            continue;
        }
        // 9. Out of the folder.
        let warnings: Vec<&str> = [(g == "tracked").then_some("tracked"), (!doc.shape.dups.is_empty()).then_some("dups"), env.is_empty().then_some("notImported")].into_iter().flatten().collect();
        let names = doc.names();
        if let Err(x) = std::fs::remove_file(&path) {
            op_files.push(of);
            out.push(json!({"file": rel, "moved": false, "kept": true, "error": format!("Forge has a copy, but couldn't remove the file ({x}). Close it in your editor, then use Remove from folder.")}));
            continue;
        }
        // 10. Said in names and counts.
        let to = if env.is_empty() { "kept, values not imported".to_string() } else { format!("{} names to {}, {env}", names.len(), match &layer { Layer::Service { name, .. } => name.clone(), _ => "the whole project".into() }) };
        e.store.add_event("env.file-moved", Some(&p.id), None, &format!("{}: {rel} moved into the vault ({to})", p.name));
        out.push(json!({"file": rel, "moved": true, "names": names, "count": names.len(), "layer": layer.key(), "layerWords": layer_words(&layer), "env": env, "kept": kept, "used": used, "added": added, "version": n, "warnings": warnings}));
        op_files.push(of);
    }
    (op_files, out)
}

/// Undoes moves (comma-separated op ids): files back where the path is free, values as they were, .gitignore lines
/// the move added taken out. The vault copy stays.
pub fn undo_move(e: &Engine, ids: &str) -> RE<Value> {
    let mut restored = vec![];
    let mut left = vec![];
    for id in ids.split(',').filter(|x| !x.is_empty()) {
        let op = {
            let g = ops().lock().unwrap();
            g.get(id).filter(|o| o.data == e.data).cloned()
        };
        let Some(op) = op else { return Err(nf("That move can't be undone any more.")) };
        if op.undone {
            continue;
        }
        if op.at.elapsed() > UNDO_FOR {
            return Err(conflict("That move can't be undone any more (it's been over 30 minutes). Put the files back instead."));
        }
        for f in op.files.iter().rev() {
            let Some(p) = e.store.project(&f.project) else {
                left.push(json!({"file": f.rel, "why": "Its project isn't in Forge any more."}));
                continue;
            };
            let root = Path::new(&p.path);
            // Values go back only when the file is in the folder again (or never left): otherwise they would be gone
            // from Forge and from the folder both.
            let back: Result<bool, String> = (|| {
                let r = rec(e, &p, &f.rel).ok_or("Forge doesn't have its copy any more, so its values stay in Forge.")?;
                let path = safe_path(root, &f.rel)?;
                if at_path(&path).map_err(|x| x.1)?.is_some() {
                    return Ok(false);
                }
                let v = ver_rows(e, r.id, Some(f.n)).into_iter().next().ok_or("That copy is gone (only the newest 10 are kept), so its values stay in Forge.")?;
                let bytes = open_version(e, &r, &v).ok_or("Forge can't open that copy, so its values stay in Forge.")?;
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                write_new(&path, &bytes, v.mode.map(|m| m as u32)).map_err(|x| x.1)?;
                Ok(true)
            })();
            match back {
                Ok(true) => restored.push(f.rel.clone()),
                Ok(false) => left.push(json!({"file": f.rel, "why": "A file is there now; Forge left it alone."})),
                Err(why) => {
                    left.push(json!({"file": f.rel, "why": why}));
                    continue;
                }
            }
            if !f.set.is_empty()
                && let Ok(l) = Layer::parse(e, &p, Some(&f.layer))
            {
                let _ = layers::change(e, &l, &f.env, &format!("undid moving {}", f.rel), || {
                    let now = e.vault.values(&l.file_owner(e), &f.env)?;
                    for (k, v) in &f.set {
                        if now.get(k) != Some(v) {
                            continue;
                        }
                        match f.before.iter().find(|b| &b.0 == k).and_then(|b| b.1.clone()) {
                            Some(old) => e.vault.set(&l.file_owner(e), &f.env, k, &old)?,
                            None => e.vault.remove(&l.file_owner(e), &f.env, k)?,
                        }
                    }
                    Ok(())
                });
            }
            if let Some(g) = &f.gitignore {
                unignore(root, g);
            }
            e.store.add_event("env.file-move-undone", Some(&p.id), None, &format!("{}: moving {} undone", p.name, f.rel));
        }
        if let Some(o) = ops().lock().unwrap().get_mut(id) {
            o.undone = true;
        }
    }
    changed();
    e.bump();
    Ok(json!({"restored": restored, "left": left}))
}

// put back ---------------------------------------------------------------------------------------------------------------

fn version_of(e: &Engine, r: &FileRec, n: Option<i64>) -> RE<VerRec> {
    match n {
        Some(n) => ver_rows(e, r.id, Some(n)).into_iter().next().ok_or_else(|| nf(format!("{} has no version {n}", r.rel))),
        None => newest(e, r.id).ok_or_else(|| nf(format!("Forge has no copy of {}", r.rel))),
    }
}

struct Restoring {
    rec: FileRec,
    ver: VerRec,
    bytes: Vec<u8>,
    since: Option<Value>,
    can_merge: bool,
}

/// The bytes a put-back would write and what changed in Forge since that version.
fn restoring(e: &Engine, p: &Project, rel: &str, n: Option<i64>, merged: bool, add_new: bool) -> RE<Restoring> {
    let r = rec(e, p, rel).ok_or_else(|| nf(format!("Forge has no copy of {rel}")))?;
    let ver = version_of(e, &r, n)?;
    let orig = open_version(e, &r, &ver).ok_or_else(|| conflict("Forge can't open this copy (the vault key changed)."))?;
    let doc = dotenv::parse(&orig);
    let layer = Layer::parse(e, p, Some(&r.layer)).ok();
    let now = match (&layer, r.env.is_empty()) {
        (Some(l), false) => e.vault.values(&l.file_owner(e), &r.env).ok(),
        _ => None,
    };
    let since = now.as_ref().map(|now| {
        let had = doc.values();
        let names = doc.names();
        json!({
            "changed": had.iter().filter(|(k, v)| now.get(*k).is_some_and(|x| x != *v)).map(|(k, _)| k).collect::<Vec<_>>(),
            "removed": had.keys().filter(|k| !now.contains_key(*k)).collect::<Vec<_>>(),
            "added": now.keys().filter(|k| !names.contains(k)).collect::<Vec<_>>(),
        })
    });
    let bytes = if merged {
        let Some(now) = &now else { return Err(bad("Only the file as it was can come back: the section its values went to is gone, or they were never imported.")) };
        dotenv::render_merged(&orig, &doc, now, add_new).0
    } else {
        orig
    };
    Ok(Restoring { rec: r, ver, bytes, since, can_merge: now.is_some() })
}

pub fn restore_plan(e: &Engine, p: &Project, rel: &str, n: Option<i64>, merged: bool, add_new: bool) -> RE<Value> {
    let x = restoring(e, p, rel, n, merged, add_new)?;
    let path = safe_path(Path::new(&p.path), &x.rec.rel).map_err(bad)?;
    let disk = at_path(&path)?;
    let target = match &disk {
        None => "free",
        Some(d) if *d == x.bytes => "same",
        Some(_) => "different",
    };
    let lines = match &disk {
        Some(d) if target == "different" => masked_diff(d, &x.bytes, &crate::redact::known_secrets(e)),
        _ => vec![],
    };
    Ok(json!({
        "file": x.rec.rel, "n": x.ver.n, "at": x.ver.created_at, "names": x.ver.names.len(), "target": target, "since": x.since,
        "canMerge": x.can_merge, "lines": lines, "fp": disk.as_ref().map(|d| e.vault.sealer().fingerprint(d)),
        "layer": x.rec.layer, "env": x.rec.env, "mode": if merged { "merged" } else { "original" },
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Existing {
    Refuse,
    Replace,
    SideBySide,
}

/// Writes the chosen version (or it with today's values) back to its path. The vault copy and the values stay.
#[allow(clippy::too_many_arguments)]
pub fn restore(e: &Engine, p: &Project, rel: &str, n: Option<i64>, merged: bool, add_new: bool, existing: Existing, expect_fp: Option<&str>) -> RE<Value> {
    let x = restoring(e, p, rel, n, merged, add_new)?;
    let root = Path::new(&p.path);
    let path = safe_path(root, &x.rec.rel).map_err(bad)?;
    let mut wrote_rel = x.rec.rel.clone();
    // Only "nothing there at all" is free: a file Forge can't read or a link is a 409, never written over.
    let disk = at_path(&path)?;
    if let Some(fp) = expect_fp {
        let now_fp = disk.as_ref().map(|d| e.vault.sealer().fingerprint(d)).unwrap_or_else(|| "none".into());
        if now_fp != fp {
            return Err(conflict(format!("{} changed since you looked. Look again before putting it back.", x.rec.rel)));
        }
    }
    let mode = x.ver.mode.map(|m| m as u32);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|x| bad(format!("Forge couldn't make the folder ({})", plain_io(&x))))?;
    }
    match &disk {
        None => write_new(&path, &x.bytes, mode)?,
        Some(d) if *d == x.bytes => return Ok(json!({"path": x.rec.rel, "wrote": false, "same": true, "warnings": []})),
        Some(d) => match existing {
            Existing::Refuse => return Err(conflict(format!("A different {} is already there. Replace it (Forge keeps that one as a version first) or save next to it.", x.rec.rel))),
            Existing::Replace => {
                let t = take(&path).map_err(conflict)?;
                if t.bytes != *d {
                    return Err(conflict(format!("{} changed since you looked. Look again before putting it back.", x.rec.rel)));
                }
                let g = git_states(root, std::slice::from_ref(&x.rec.rel)).get(&x.rec.rel).copied().unwrap_or("none");
                keep_version(e, p, &x.rec.rel, &x.rec.layer, &x.rec.env, &t, g, "kept before replace").map_err(bad)?;
                // Changed while Forge kept it? Then that change stays and nothing is replaced.
                if !take(&path).is_ok_and(|a| a.bytes == t.bytes && a.mtime == t.mtime) {
                    return Err(conflict(format!("{} changed while Forge was keeping it. Look again before putting it back.", x.rec.rel)));
                }
                write_atomic(&path, &x.bytes, mode).map_err(bad)?;
            }
            Existing::SideBySide => {
                // The next free name: `.env.forge-restored`, then `-2`, `-3` ...; never over a file already there.
                let mut done = None;
                for i in 1..100 {
                    let cand = if i == 1 { format!("{}.forge-restored", x.rec.rel) } else { format!("{}.forge-restored-{i}", x.rec.rel) };
                    let cp = safe_path(root, &cand).map_err(bad)?;
                    if std::fs::symlink_metadata(&cp).is_ok() {
                        continue;
                    }
                    match write_new(&cp, &x.bytes, mode) {
                        Ok(()) => {
                            done = Some(cand);
                            break;
                        }
                        Err((409, _)) => continue,
                        Err(other) => return Err(other),
                    }
                }
                wrote_rel = done.ok_or_else(|| conflict("There are too many saved copies next to it already. Tidy them up first."))?;
            }
        },
    }
    let g = git_states(root, std::slice::from_ref(&wrote_rel)).get(&wrote_rel).copied().unwrap_or("none");
    let warnings: Vec<&str> = if matches!(g, "untracked" | "tracked") { vec!["notIgnored"] } else { vec![] };
    let how = if merged { ", with today's values" } else { "" };
    e.store.add_event("env.file-restored", Some(&p.id), None, &format!("{}: {wrote_rel} put back (version {}{how})", p.name, x.ver.n));
    dismiss_ask(e, &p.id, &x.rec.rel);
    changed();
    e.bump();
    Ok(json!({"path": wrote_rel, "wrote": true, "version": x.ver.n, "warnings": warnings}))
}

/// A comment for the names-only diff. A commented-out entry (`# STRIPE_KEY=sk_live_old`, `#export A=1`) shows as its
/// name only: its old value is no known secret, so redacting wouldn't catch it. Any other text goes through the
/// known values and the pattern scrubber (keys, tokens, passwords in URLs).
fn masked_comment(c: &str, secrets: &[(String, String)]) -> String {
    let body = c.trim_start().trim_start_matches('#').trim_start();
    let (export, rest) = match body.strip_prefix("export") {
        Some(r) if r.starts_with([' ', '\t']) => ("export ", r.trim_start()),
        _ => ("", body),
    };
    let name_len = rest.find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))).unwrap_or(rest.len());
    let name = &rest[..name_len];
    let after = rest[name_len..].trim_start();
    if !name.is_empty() && !name.starts_with(|ch: char| ch.is_ascii_digit() || ch == '-' || ch == '.') && after.starts_with('=') {
        return format!("# {export}{name}=…");
    }
    crate::redact::redact(c, secrets)
}

/// What is on disk (`old`) against what would be written (`new`), masked: entries as `NAME` with "value differs" or
/// "same value", comments through `masked_comment` (redact + scrub; commented-out entries as their name), lines Forge
/// can't read as their line number only.
pub fn masked_diff(old: &[u8], new: &[u8], secrets: &[(String, String)]) -> Vec<Value> {
    #[derive(Clone, PartialEq)]
    enum Tok {
        Entry(String, Option<String>),
        Comment(String),
        Blank,
        Other(usize, Vec<u8>),
    }
    fn toks(b: &[u8]) -> Vec<Tok> {
        let d = dotenv::parse(b);
        d.items
            .iter()
            .map(|i| match i.kind {
                ItemKind::Entry(k) => Tok::Entry(d.entries[k].name.clone(), d.entries[k].value.clone()),
                ItemKind::Comment => Tok::Comment(String::from_utf8_lossy(&b[i.span.clone()]).trim_end_matches(['\r', '\n']).to_string()),
                ItemKind::Blank => Tok::Blank,
                ItemKind::Other => Tok::Other(i.line, b[i.span.clone()].to_vec()),
            })
            .collect()
    }
    let (a, b) = (toks(old), toks(new));
    let show = |t: &Tok, op: &str| -> Value {
        match t {
            Tok::Entry(n, _) => json!({"op": op, "kind": "entry", "name": n}),
            Tok::Comment(c) => json!({"op": op, "kind": "comment", "text": masked_comment(c, secrets)}),
            Tok::Blank => json!({"op": op, "kind": "blank"}),
            Tok::Other(l, _) => json!({"op": op, "kind": "other", "text": format!("(line {l}, not shown)")}),
        }
    };
    if a.len() > 3000 || b.len() > 3000 {
        return vec![json!({"op": "chg", "kind": "other", "text": "(too long to compare line by line)"})];
    }
    // Longest common subsequence, then a walk.
    let (n, m) = (a.len(), b.len());
    let mut l = vec![vec![0u16; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            l[i][j] = if a[i] == b[j] { l[i + 1][j + 1] + 1 } else { l[i + 1][j].max(l[i][j + 1]) };
        }
    }
    let mut script: Vec<(char, &Tok)> = vec![];
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            script.push(('=', &a[i]));
            i += 1;
            j += 1;
        } else if j < m && (i == n || l[i][j + 1] > l[i + 1][j]) {
            script.push(('+', &b[j]));
            j += 1;
        } else {
            script.push(('-', &a[i]));
            i += 1;
        }
    }
    // A removed and an added entry of one name inside one change block: one "changed" row.
    let mut out = vec![];
    let mut k = 0;
    while k < script.len() {
        if script[k].0 == '=' {
            let mut v = show(script[k].1, "same");
            if let Tok::Entry(..) = script[k].1 {
                v["note"] = json!("same value");
            }
            out.push(v);
            k += 1;
            continue;
        }
        let start = k;
        while k < script.len() && script[k].0 != '=' {
            k += 1;
        }
        let block = &script[start..k];
        let mut used: BTreeSet<usize> = BTreeSet::new();
        for (x, (op, t)) in block.iter().enumerate() {
            if used.contains(&x) {
                continue;
            }
            if let Tok::Entry(name, _) = t
                && let Some(y) = (0..block.len()).find(|y| *y != x && !used.contains(y) && block[*y].0 != *op && matches!(block[*y].1, Tok::Entry(n2, _) if n2 == name))
            {
                used.insert(y);
                out.push(json!({"op": "chg", "kind": "entry", "name": name, "note": "value differs"}));
                continue;
            }
            out.push(show(t, if *op == '+' { "add" } else { "del" }));
        }
    }
    out.truncate(400);
    out
}

// versions, forget, remove from folder -----------------------------------------------------------------------------------

pub fn versions(e: &Engine, p: &Project, rel: &str) -> RE<Value> {
    let r = rec(e, p, rel).ok_or_else(|| nf(format!("Forge has no copy of {rel}")))?;
    let vs = ver_rows(e, r.id, None);
    let rows: Vec<Value> = vs
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let older = vs.get(i + 1).map(|o| o.names.clone()).unwrap_or_default();
            json!({
                "n": v.n, "at": v.created_at, "reason": v.reason, "names": v.names, "size": v.size, "git": v.git, "shape": v.shape, "mtime": v.mtime,
                "changes": {"added": v.names.iter().filter(|x| !older.contains(x) && i + 1 < vs.len()).collect::<Vec<_>>(), "removed": older.iter().filter(|x| !v.names.contains(x)).collect::<Vec<_>>()},
                "opens": open_version(e, &r, v).is_some(),
            })
        })
        .collect();
    Ok(json!({"file": r.rel, "layer": r.layer, "env": r.env, "versions": rows, "keep": KEEP_FILE_VERSIONS}))
}

fn delete_rec(e: &Engine, id: i64) -> R<()> {
    e.store.with(|c| {
        c.execute("DELETE FROM env_file_versions WHERE file_id=?", [id])?;
        c.execute("DELETE FROM env_files WHERE id=?", [id])
    })?;
    changed();
    Ok(())
}

/// Deletes Forge's copy (all versions). Refused while the file is only in the vault unless `sure`.
pub fn forget(e: &Engine, p: &Project, rel: &str, sure: bool) -> RE<Value> {
    let r = rec(e, p, rel).ok_or_else(|| nf(format!("Forge has no copy of {rel}")))?;
    let on_disk = safe_path(Path::new(&p.path), &r.rel).is_ok_and(|x| std::fs::symlink_metadata(x).is_ok_and(|m| m.is_file()));
    if !on_disk && !sure {
        return Err(conflict(format!("Forge has the only copy of {}. Forget it anyway?", r.rel)));
    }
    delete_rec(e, r.id).map_err(bad)?;
    dismiss_ask(e, &p.id, &r.rel);
    e.store.add_event("env.file-forgotten", Some(&p.id), None, &format!("{}: Forge's copy of {} deleted", p.name, r.rel));
    e.bump();
    Ok(json!({"forgot": true}))
}

/// Takes the file out of the folder, only when it is exactly Forge's newest copy.
pub fn remove_from_folder(e: &Engine, p: &Project, rel: &str) -> RE<Value> {
    let r = rec(e, p, rel).ok_or_else(|| nf(format!("Forge has no copy of {rel}")))?;
    let v = newest(e, r.id).ok_or_else(|| nf("no copy"))?;
    let path = safe_path(Path::new(&p.path), &r.rel).map_err(bad)?;
    let t = take(&path).map_err(bad)?;
    if e.vault.sealer().fingerprint(&t.bytes) != v.fp {
        return Err(conflict(format!("{} in the folder is different from Forge's copy. Move it again instead.", r.rel)));
    }
    std::fs::remove_file(&path).map_err(|x| conflict(format!("Forge couldn't take {} out of the folder ({}). Close it in your editor and try again.", r.rel, plain_io(&x))))?;
    e.store.add_event("env.file-moved", Some(&p.id), None, &format!("{}: {} removed from the folder (Forge has it)", p.name, r.rel));
    changed();
    e.bump();
    Ok(json!({"removed": true}))
}

/// Files of a project that exist only in the vault now.
pub fn only_in_vault(e: &Engine, pid: &str) -> Vec<String> {
    let Some(p) = e.store.project(pid) else { return vec![] };
    recs(e, &p).into_iter().filter(|r| !in_folder(Path::new(&p.path), &r.rel)).map(|r| r.rel).collect()
}

/// A plain file is at the stored path (a link or nothing: not).
fn in_folder(root: &Path, rel: &str) -> bool {
    safe_path(root, rel).is_ok_and(|x| std::fs::symlink_metadata(x).is_ok_and(|m| m.is_file()))
}

/// Find projects' Undo: the copies its move made are forgotten once their file is back in the folder exactly
/// (as if the import never happened). Copies that differ from the file there stay (Settings lists them).
pub fn forget_put_back(e: &Engine, p: &Project) {
    let root = Path::new(&p.path);
    for r in recs(e, p) {
        let same = newest(e, r.id).is_some_and(|v| safe_path(root, &r.rel).ok().and_then(|x| take(&x).ok()).is_some_and(|t| e.vault.sealer().fingerprint(&t.bytes) == v.fp));
        if same {
            let _ = delete_rec(e, r.id);
        }
    }
}

/// Puts every vault-only file of a project back as it was (before the project is removed).
pub fn restore_all(e: &Engine, p: &Project) -> R<Vec<String>> {
    let mut done = vec![];
    for rel in only_in_vault(e, &p.id) {
        restore(e, p, &rel, None, false, false, Existing::Refuse, None).map_err(|x| x.1)?;
        done.push(rel);
    }
    Ok(done)
}

/// Copies whose project is no longer in Forge, whether or not the file is in its old folder too (`inFolder`): every
/// copy Forge keeps can be seen and forgotten.
pub fn orphans(e: &Engine) -> Vec<Value> {
    let known: BTreeSet<String> = e.store.projects().into_iter().map(|p| p.id).collect();
    all_recs(e)
        .into_iter()
        .filter(|r| !known.contains(&r.project_id))
        .map(|r| {
            let v = newest(e, r.id);
            json!({"id": r.id, "project": shown_id(&r.project_id), "projectPath": r.project_path, "file": r.rel, "at": v.as_ref().map(|v| v.created_at), "names": v.as_ref().map(|v| v.names.len()).unwrap_or(0), "folderThere": Path::new(&r.project_path).is_dir(), "inFolder": in_folder(Path::new(&r.project_path), &r.rel)})
        })
        .collect()
}

/// An orphan back to its old folder (as it was), or forgotten.
pub fn orphan_action(e: &Engine, id: i64, put_back: bool) -> RE<Value> {
    let known: BTreeSet<String> = e.store.projects().into_iter().map(|p| p.id).collect();
    let r = all_recs(e).into_iter().find(|r| r.id == id && !known.contains(&r.project_id)).ok_or_else(|| nf("no such copy"))?;
    if !put_back {
        delete_rec(e, r.id).map_err(bad)?;
        e.bump();
        return Ok(json!({"forgot": true}));
    }
    let root = Path::new(&r.project_path);
    if !root.is_dir() {
        return Err(conflict(format!("{} isn't there any more.", r.project_path)));
    }
    let path = safe_path(root, &r.rel).map_err(bad)?;
    if at_path(&path)?.is_some() {
        return Err(conflict(format!("A {} is already there.", r.rel)));
    }
    let v = newest(e, r.id).ok_or_else(|| nf("no copy"))?;
    let bytes = open_version(e, &r, &v).ok_or_else(|| conflict("Forge can't open this copy (the vault key changed)."))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|x| bad(format!("Forge couldn't make the folder ({})", plain_io(&x))))?;
    }
    write_new(&path, &bytes, v.mode.map(|m| m as u32))?;
    e.store.add_event("env.file-restored", None, None, &format!("{} put back in {}", r.rel, r.project_path));
    e.bump();
    Ok(json!({"path": path.to_string_lossy(), "wrote": true}))
}

/// Every project's files (for the sheet across projects): `state` folder | vault | all.
pub fn all_projects(e: &Engine, state: &str) -> Value {
    let mut totals = json!({"folder": 0, "vault": 0});
    let projects: Vec<Value> = e
        .store
        .projects()
        .into_iter()
        .filter_map(|p| {
            let all = scan(e, &p);
            // Totals over every file, whatever the filter: the sheet shows both counts on its tabs.
            for f in &all {
                let s = f["state"].as_str().unwrap_or("");
                if matches!(s, "folder" | "both-changed") && f["movable"] == true {
                    totals["folder"] = json!(totals["folder"].as_i64().unwrap_or(0) + 1);
                } else if s == "vault" {
                    totals["vault"] = json!(totals["vault"].as_i64().unwrap_or(0) + 1);
                }
            }
            let files: Vec<Value> = all
                .into_iter()
                .filter(|f| {
                    let s = f["state"].as_str().unwrap_or("");
                    let folder = matches!(s, "folder" | "both-changed") && f["movable"] == true;
                    match state {
                        "folder" => folder,
                        "vault" => s == "vault",
                        _ => true,
                    }
                })
                .collect();
            (!files.is_empty()).then(|| json!({"id": p.id, "name": p.name, "files": files}))
        })
        .collect();
    json!({"projects": projects, "totals": totals, "orphans": orphans(e)})
}

/// Per project, how many of its files exist only in the vault (the live state's badge; projects with none are left
/// out). Cached a minute, and until the next move, restore or forget here: every state rebuild asked the disk about
/// each stored file. A file put back by hand shows within the minute.
pub fn only_in_vault_counts(e: &Engine) -> serde_json::Map<String, Value> {
    type C = Mutex<Option<(PathBuf, u64, Instant, serde_json::Map<String, Value>)>>;
    static CACHE: OnceLock<C> = OnceLock::new();
    let c = CACHE.get_or_init(Default::default);
    let generation = GENERATION.load(Ordering::SeqCst);
    if let Some((d, g, at, m)) = &*c.lock().unwrap()
        && *d == e.data
        && *g == generation
        && at.elapsed() < Duration::from_secs(60)
    {
        return m.clone();
    }
    let m: serde_json::Map<String, Value> = e.store.projects().iter().map(|p| (p.id.clone(), json!(only_in_vault(e, &p.id).len()))).filter(|x| x.1 != 0).collect();
    *c.lock().unwrap() = Some((e.data.clone(), generation, Instant::now(), m.clone()));
    m
}

/// Movable env files still in project folders (the Projects menu label). Cached a minute.
pub fn in_folders_count(e: &Engine) -> usize {
    type C = Mutex<Option<(PathBuf, u64, Instant, usize)>>;
    static CACHE: OnceLock<C> = OnceLock::new();
    let c = CACHE.get_or_init(Default::default);
    let generation = GENERATION.load(Ordering::SeqCst);
    if let Some((d, g, at, n)) = &*c.lock().unwrap()
        && *d == e.data
        && *g == generation
        && at.elapsed() < Duration::from_secs(60)
    {
        return *n;
    }
    let mut n = 0;
    for p in e.store.projects() {
        let stored = recs(e, &p);
        for (rel, k) in disk_files(Path::new(&p.path)) {
            if k == OnDisk::File && why_not_movable(&rel).is_none() && !stored.iter().any(|r| same_path(&r.rel, &rel)) {
                n += 1;
            }
        }
    }
    *c.lock().unwrap() = Some((e.data.clone(), generation, Instant::now(), n));
    n
}

/// Values of every kept copy of every file (also the ones never imported), so agents' logs hide them too.
/// Cached 10 s; a move, restore or forget starts again.
pub fn blob_values(e: &Engine) -> Vec<(String, String)> {
    type C = Mutex<Option<(PathBuf, u64, Instant, Vec<(String, String)>)>>;
    static CACHE: OnceLock<C> = OnceLock::new();
    let c = CACHE.get_or_init(Default::default);
    let generation = GENERATION.load(Ordering::SeqCst);
    if let Some((d, g, at, v)) = &*c.lock().unwrap()
        && *d == e.data
        && *g == generation
        && at.elapsed() < Duration::from_secs(10)
    {
        return v.clone();
    }
    let mut out: Vec<(String, String)> = vec![];
    let mut seen: BTreeSet<String> = BTreeSet::new();
    // Every version, not only the newest: an older one or one kept before a replace can be put back and printed.
    for r in all_recs(e) {
        for v in ver_rows(e, r.id, None) {
            let Some(b) = open_version(e, &r, &v) else { continue };
            for en in dotenv::parse(&b).entries {
                if let Some(v) = en.value
                    && seen.insert(v.clone())
                {
                    out.push((en.name, v));
                }
            }
        }
    }
    *c.lock().unwrap() = Some((e.data.clone(), generation, Instant::now(), out.clone()));
    out
}

// asks from agents (request_env_restore) -------------------------------------------------------------------------------

/// Put-backs an agent asked the person for: `{projectId, file, why, at}`, oldest first, at most 20.
pub fn asks(e: &Engine) -> Vec<Value> {
    e.store.setting("envFileAsks").and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

pub fn ask_restore(e: &Engine, p: &Project, rel: &str, why: Option<&str>) -> R<Value> {
    let r = rec(e, p, rel).ok_or_else(|| format!("Forge has no copy of {rel} (env_files lists the ones it has)"))?;
    let mut q = asks(e);
    let why: Option<String> = why.map(|w| w.chars().filter(|c| !c.is_control()).take(200).collect());
    match q.iter_mut().find(|x| x["projectId"] == p.id.as_str() && x["file"] == r.rel.as_str()) {
        Some(x) => x["why"] = json!(why),
        None => q.push(json!({"projectId": p.id, "file": r.rel, "why": why, "at": crate::store::now()})),
    }
    let over = q.len().saturating_sub(20);
    q.drain(..over);
    e.store.set_setting("envFileAsks", &json!(q))?;
    e.bump();
    Ok(json!({"asked": true, "where": format!("Forge window > {} > Keys and settings > Env files", p.name), "note": "The person decides. You won't get the file's contents either way."}))
}

pub fn dismiss_ask(e: &Engine, pid: &str, rel: &str) {
    let mut q = asks(e);
    let n = q.len();
    q.retain(|x| !(x["projectId"] == pid && x["file"].as_str().is_some_and(|f| same_path(f, rel))));
    if q.len() != n {
        let _ = e.store.set_setting("envFileAsks", &json!(q));
        e.bump();
    }
}

/// Put-back asks whose project is no longer in Forge, or older than `ASK_MAX_AGE_MS`, leave the list. How many left.
pub fn prune_asks(e: &Engine, now: i64) -> usize {
    let mut q = asks(e);
    let n = q.len();
    q.retain(|x| !x["at"].as_i64().is_some_and(|at| now - at > crate::engine::ASK_MAX_AGE_MS) && x["projectId"].as_str().is_some_and(|p| e.store.project(p).is_some()));
    let gone = n - q.len();
    if gone > 0 {
        let _ = e.store.set_setting("envFileAsks", &json!(q));
        e.bump();
    }
    gone
}

// import (MCP import_env and the Keys tab's button)------------------------------------------------------------------------

/// Values from the project's env files into its sections (by section and environment, like a move, `env` forcing
/// one environment), names Forge already has kept. The files stay. Names only out.
pub fn import_values(e: &Engine, p: &Project, env: Option<&str>, files: Option<&[String]>, names: Option<&[String]>) -> R<Value> {
    let reqs: Vec<MoveReq> = disk_files(Path::new(&p.path))
        .into_iter()
        .filter(|(r, k)| *k == OnDisk::File && why_not_movable(r).is_none() && files.is_none_or(|f| f.iter().any(|x| same_path(x, r))))
        .map(|(rel, _)| MoveReq { rel, layer: None, env: env.map(String::from) })
        .collect();
    let planned = plan_all(e, p, &reqs);
    let mut imported: Vec<String> = vec![];
    let mut kept: Vec<String> = vec![];
    let mut here: BTreeSet<(String, String, String)> = BTreeSet::new();
    for x in planned {
        let (Some(l), Some(env), Some(d)) = (x.layer, x.env, x.doc) else { continue };
        let have = e.vault.values(&l.file_owner(e), &env)?;
        for (k, v) in d.values() {
            if names.is_some_and(|o| !o.contains(&k)) {
                continue;
            }
            let key = (l.key(), env.clone(), k.clone());
            if have.contains_key(&k) && !here.contains(&key) {
                if !kept.contains(&k) {
                    kept.push(k);
                }
                continue;
            }
            e.vault.set(&l.file_owner(e), &env, &k, &v)?;
            if let Layer::Project(pid) = &l {
                e.secret_given(pid, &k);
            }
            here.insert(key);
            if !imported.contains(&k) {
                imported.push(k);
            }
        }
    }
    e.bump();
    Ok(json!({"imported": imported, "kept": kept}))
}

#[cfg(test)]
mod tests;
