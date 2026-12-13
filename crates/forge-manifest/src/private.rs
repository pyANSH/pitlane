//! Private mode: keep `forge.toml` and `.forge/` out of git without touching history.
//!
//! Owner's rule: nothing Forge writes into a project is committed unless the person allows it, so
//! private is the default. Forge only edits `.git/info/exclude` (a local, never-committed file) and
//! only runs read-only git commands (`ls-files`, `check-ignore`) to look.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MARKER: &str = "# Forge private mode: keeps Forge's files out of git (remove with Allow commit in Forge)";
const ENTRIES: [&str; 2] = ["forge.toml", ".forge/"];

/// What [`ensure_private`] found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrivateReport {
    /// Git repositories that were looked at (their top folders).
    pub repos: Vec<PathBuf>,
    /// Lines added, as `<exclude file>: <line>`.
    pub added: Vec<String>,
    /// Files git already tracks (committed before). Private mode can't hide those; the person
    /// decides whether to remove them from git.
    pub tracked: Vec<PathBuf>,
}

impl PrivateReport {
    /// True when there is no repository at all (nothing can be committed).
    pub fn no_repo(&self) -> bool {
        self.repos.is_empty()
    }
}

struct Repo {
    top: PathBuf,
    exclude: PathBuf,
    /// Prefix of the project folder inside this repo, with `/` at the end, or empty.
    prefix: String,
}

impl Repo {
    fn patterns(&self) -> Vec<String> {
        ENTRIES.iter().map(|e| format!("/{}{e}", self.prefix)).collect()
    }
    /// Paths relative to the repo top, for git commands (a file inside `.forge/` stands for the folder).
    fn probes(&self) -> Vec<String> {
        vec![format!("{}forge.toml", self.prefix), format!("{}.forge/x", self.prefix)]
    }
}

/// Hide `forge.toml` and `.forge/` from git for this project: in the repo that holds the folder, and
/// in each repo directly inside it (a folder of several repos). Lines already present, or paths
/// already ignored by the project's own rules, are left alone.
pub fn ensure_private(project_root: &Path) -> io::Result<PrivateReport> {
    let _one_at_a_time = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut report = PrivateReport::default();
    for repo in repos(project_root)? {
        refuse_links(&repo.exclude)?;
        let existing = std::fs::read_to_string(&repo.exclude).unwrap_or_default();
        let nl = if existing.contains("\r\n") { "\r\n" } else { "\n" };
        let lines: Vec<&str> = existing.lines().map(str::trim).collect();
        let mut add: Vec<String> = Vec::new();
        for (pat, probe) in repo.patterns().into_iter().zip(repo.probes()) {
            let tracked_path = if probe.ends_with("/x") { probe.trim_end_matches('x').to_string() } else { probe.clone() };
            if git_tracks(&repo.top, &tracked_path) {
                report.tracked.push(repo.top.join(tracked_path.trim_end_matches('/')));
            }
            if lines.contains(&pat.as_str()) || git_ignores(&repo.top, &probe) {
                continue;
            }
            add.push(pat);
        }
        if !add.is_empty() {
            let mut text = existing.clone();
            if !text.is_empty() && !text.ends_with('\n') {
                text.push_str(nl);
            }
            if !lines.contains(&MARKER) {
                text.push_str(MARKER);
                text.push_str(nl);
            }
            for a in &add {
                text.push_str(a);
                text.push_str(nl);
                report.added.push(format!("{}: {a}", repo.exclude.display()));
            }
            if let Some(dir) = repo.exclude.parent() {
                std::fs::create_dir_all(dir)?;
            }
            write_whole(&repo.exclude, &text)?;
        }
        report.repos.push(repo.top);
    }
    Ok(report)
}

/// True when git won't pick up Forge's files here: every repo has them excluded or ignored and none
/// is tracked. A folder with no repository is private (there is nothing to commit to).
pub fn is_private(project_root: &Path) -> bool {
    let Ok(repos) = repos(project_root) else { return false };
    repos.iter().all(|repo| {
        let existing = std::fs::read_to_string(&repo.exclude).unwrap_or_default();
        repo.patterns().iter().zip(repo.probes()).all(|(pat, probe)| {
            let tracked_path = probe.trim_end_matches('x');
            let listed = existing.lines().any(|l| l.trim() == pat);
            (listed || git_ignores(&repo.top, &probe)) && !git_tracks(&repo.top, tracked_path)
        })
    })
}

/// Let the person commit Forge's files: remove the lines Forge added. Returns how many lines went.
/// Never changes the person's own ignore rules or git history.
pub fn allow_commit(project_root: &Path) -> io::Result<usize> {
    let _one_at_a_time = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut removed = 0;
    for repo in repos(project_root)? {
        refuse_links(&repo.exclude)?;
        let Ok(existing) = std::fs::read_to_string(&repo.exclude) else { continue };
        let pats = repo.patterns();
        // Lines with their own endings, so the person's lines are kept byte for byte.
        let mut kept: Vec<&str> = existing.split_inclusive('\n').filter(|l| !pats.iter().any(|p| p == l.trim())).collect();
        // Drop the marker too, unless another project folder in the same repo still has lines.
        let still_used = kept.iter().any(|l| {
            let t = l.trim();
            t.starts_with('/') && ENTRIES.iter().any(|e| t.ends_with(&format!("/{e}")))
        });
        if !still_used {
            kept.retain(|l| l.trim() != MARKER);
        }
        removed += existing.split_inclusive('\n').count() - kept.len();
        let text = kept.concat();
        if text != existing {
            write_whole(&repo.exclude, &text)?;
        }
    }
    Ok(removed)
}

/// One edit of an exclude file at a time in this process (two project folders in one repo would
/// otherwise lose each other's lines).
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Refuse an exclude file (or its `info` folder) that is a link: writing would change whatever
/// file it points at.
fn refuse_links(exclude: &Path) -> io::Result<()> {
    for p in [Some(exclude), exclude.parent()].into_iter().flatten() {
        if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(io::Error::other(format!(
                "{} is a link to another file, so Forge won't change it. Replace the link with a plain file, then try again.",
                p.display()
            )));
        }
    }
    Ok(())
}

/// Write the whole file at once: a new file next to it, then a rename, so a crash never leaves
/// the person's exclude file half written.
fn write_whole(path: &Path, text: &str) -> io::Result<()> {
    let tmp = path.with_file_name(format!(".exclude.forge-{}.tmp", std::process::id()));
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// The repo holding `root` (searching upward), plus repos directly inside `root`.
fn repos(root: &Path) -> io::Result<Vec<Repo>> {
    let root = std::fs::canonicalize(root)?;
    let mut out = Vec::new();
    let mut cur: Option<&Path> = Some(&root);
    while let Some(dir) = cur {
        let found = git_dir(dir);
        if found.is_none() && std::fs::symlink_metadata(dir.join(".git")).is_ok() {
            // A `.git` that is not a usable git folder: git itself stops here too.
            break;
        }
        if let Some(gitdir) = found {
            let rel = root.strip_prefix(dir).unwrap_or(Path::new(""));
            let mut prefix = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect::<Vec<_>>().join("/");
            if !prefix.is_empty() {
                prefix.push('/');
            }
            out.push(Repo { top: dir.to_path_buf(), exclude: gitdir.join("info").join("exclude"), prefix });
            break;
        }
        cur = dir.parent();
    }
    if let Ok(rd) = std::fs::read_dir(&root) {
        let mut kids: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir()).collect();
        kids.sort();
        for k in kids {
            if let Some(gitdir) = git_dir(&k) {
                out.push(Repo { top: k, exclude: gitdir.join("info").join("exclude"), prefix: String::new() });
            }
        }
    }
    Ok(out)
}

/// The folder that holds `info/exclude` for the repo whose top is `dir`: `.git/`, or for a worktree
/// (`.git` is a file) the main repo's common folder.
///
/// Only a folder that looks like a real git folder (it has `HEAD`) is returned, so a `.git` file
/// pointing somewhere else can't make Forge create `info/exclude` in any folder it names.
fn git_dir(dir: &Path) -> Option<PathBuf> {
    git_dir_unchecked(dir).filter(|g| g.join("HEAD").is_file())
}

fn git_dir_unchecked(dir: &Path) -> Option<PathBuf> {
    let dotgit = dir.join(".git");
    if dotgit.is_dir() {
        return Some(dotgit);
    }
    let text = std::fs::read_to_string(&dotgit).ok()?;
    let target = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    let gd = if Path::new(target).is_absolute() { PathBuf::from(target) } else { dir.join(target) };
    match std::fs::read_to_string(gd.join("commondir")) {
        Ok(c) => {
            let c = c.trim();
            Some(if Path::new(c).is_absolute() { PathBuf::from(c) } else { gd.join(c) })
        }
        Err(_) => Some(gd),
    }
}

fn git(top: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(top)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
}

/// Read-only: is this path (or folder, ending in `/`) in git's index?
fn git_tracks(top: &Path, rel: &str) -> bool {
    git(top, &["ls-files", "--", rel]).is_some_and(|o| o.status.success() && !o.stdout.is_empty())
}

/// Read-only: would git ignore this path?
fn git_ignores(top: &Path, rel: &str) -> bool {
    git(top, &["check-ignore", "-q", "--no-index", "--", rel]).is_some_and(|o| o.status.success())
}
