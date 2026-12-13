//! Git plumbing of checkpoints. A checkpoint of a repo is a commit of its folder as it is (uncommitted changes and
//! untracked files that aren't ignored included; big untracked files left out) on top of HEAD, kept as the hidden ref
//! `refs/forge/checkpoints/<id>`. The tree is built in a temporary index (`GIT_INDEX_FILE`, a copy of the repo's own),
//! so the person's index, HEAD and branch are never touched, and a normal push never carries it. Going back writes
//! the checkpoint's files through another temporary index (`checkout-index`) and removes the files it didn't have;
//! the index and HEAD stay. Every git gets `ext::git::safe_git_args` (no program a repo's config names runs).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const REFS: &str = "refs/forge/checkpoints";

/// Runs git in `repo`; stdout trimmed, or the error with git's last line.
pub fn git(repo: &Path, args: &[&str], env: &[(&str, &str)], input: Option<Vec<u8>>) -> Result<String, String> {
    git_raw(repo, args, env, input).map(|s| s.trim_end().to_string())
}

/// `git`, stdout as it came.
pub fn git_raw(repo: &Path, args: &[&str], env: &[(&str, &str)], input: Option<Vec<u8>>) -> Result<String, String> {
    let mut c = Command::new("git");
    c.arg("-C").arg(repo).args(crate::ext::git::safe_git_args(repo)).args(args);
    c.env("GIT_TERMINAL_PROMPT", "0").env("GIT_OPTIONAL_LOCKS", "0");
    for (k, v) in env {
        c.env(k, v);
    }
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let mut child = c.spawn().map_err(|x| format!("git: {x}"))?;
    let writer = input.and_then(|b| {
        let mut si = child.stdin.take()?;
        Some(std::thread::spawn(move || {
            let _ = si.write_all(&b);
        }))
    });
    let out = child.wait_with_output().map_err(|x| format!("git: {x}"))?;
    if let Some(w) = writer {
        let _ = w.join();
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("failed").trim().to_string();
        return Err(format!("git {}: {last}", args.first().copied().unwrap_or("")));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The repo's top folder, when `dir` is inside one.
pub fn toplevel(dir: &Path) -> Option<PathBuf> {
    if !dir.is_dir() {
        return None;
    }
    git(dir, &["rev-parse", "--show-toplevel"], &[], None).ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}

/// The folder as a tree, and what it sits on.
#[derive(Clone, Debug, PartialEq)]
pub struct Snap {
    pub tree: String,
    /// HEAD's commit (None: no commit yet).
    pub base: Option<String>,
    pub branch: String,
    /// Untracked files over the size limit, left out.
    pub left_out: Vec<String>,
}

fn temp_dir() -> Result<PathBuf, String> {
    let d = std::env::temp_dir().join(format!("forge-checkpoint-{}", crate::vault::hex(&crate::vault::random_bytes::<8>())));
    std::fs::create_dir_all(&d).map_err(|x| x.to_string())?;
    Ok(d)
}

/// The folder as it is now, as a git tree, built in a copy of the repo's index (its stat cache means only changed
/// files are read again). The repo's own index is only read.
pub fn folder_tree(repo: &Path, max_bytes: u64) -> Result<Snap, String> {
    let base = git(repo, &["rev-parse", "-q", "--verify", "HEAD^{commit}"], &[], None).ok().filter(|b| !b.is_empty());
    let branch = git(repo, &["symbolic-ref", "-q", "--short", "HEAD"], &[], None).ok().filter(|b| !b.is_empty()).unwrap_or_else(|| "detached HEAD".into());
    let tmp = temp_dir()?;
    let r = (|| {
        let idx = tmp.join("index").to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE", idx.as_str())];
        let own = git(repo, &["rev-parse", "--git-path", "index"], &[], None)?;
        let own = if Path::new(&own).is_absolute() { PathBuf::from(own) } else { repo.join(own) };
        if std::fs::copy(&own, &idx).is_err()
            && let Some(b) = &base
        {
            git(repo, &["read-tree", b], &env, None)?;
        }
        git(repo, &["add", "-u"], &env, None)?;
        let o = git_raw(repo, &["ls-files", "-z", "--others", "--exclude-standard"], &env, None)?;
        // `dir/` is a repo of its own inside this one: not this repo's files.
        let (mut add, mut left_out) = (vec![], vec![]);
        for f in o.split('\0').filter(|f| !f.is_empty() && !f.ends_with('/')) {
            match std::fs::symlink_metadata(repo.join(f)) {
                Ok(m) if m.len() <= max_bytes => add.push(f),
                Ok(_) => left_out.push(f.to_string()),
                Err(_) => {}
            }
        }
        if !add.is_empty() {
            let mut input = add.join("\0").into_bytes();
            input.push(0);
            git(repo, &["update-index", "--add", "-z", "--stdin"], &env, Some(input))?;
        }
        let tree = git(repo, &["write-tree"], &env, None)?;
        Ok(Snap { tree, base: base.clone(), branch: branch.clone(), left_out })
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    r
}

fn forge_env(at_ms: i64) -> Vec<(&'static str, String)> {
    let date = format!("@{} +0000", at_ms / 1000);
    vec![
        ("GIT_AUTHOR_NAME", "Forge".into()),
        ("GIT_AUTHOR_EMAIL", "forge@localhost".into()),
        ("GIT_COMMITTER_NAME", "Forge".into()),
        ("GIT_COMMITTER_EMAIL", "forge@localhost".into()),
        ("GIT_AUTHOR_DATE", date.clone()),
        ("GIT_COMMITTER_DATE", date),
    ]
}

/// Commits `snap` as `refs/forge/checkpoints/<id>` (never over an existing ref): the commit.
pub fn commit(repo: &Path, snap: &Snap, id: &str, message: &str, at_ms: i64) -> Result<String, String> {
    let env = forge_env(at_ms);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut args = vec!["commit-tree", "--no-gpg-sign", snap.tree.as_str()];
    if let Some(b) = &snap.base {
        args.extend(["-p", b.as_str()]);
    }
    args.extend(["-m", message]);
    let sha = git(repo, &args, &env, None)?;
    git(repo, &["update-ref", &format!("{REFS}/{id}"), &sha, ""], &[], None)?;
    Ok(sha)
}

/// Whether the ref is there.
pub fn has_ref(repo: &Path, id: &str) -> bool {
    git(repo, &["rev-parse", "-q", "--verify", &format!("{REFS}/{id}^{{commit}}")], &[], None).is_ok()
}

pub fn delete_ref(repo: &Path, id: &str) -> Result<(), String> {
    git(repo, &["update-ref", "-d", &format!("{REFS}/{id}")], &[], None).map(|_| ())
}

/// One changed path between two trees or commits: `A` (only in `to`), `M`, `D` (only in `from`), `T`.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Change {
    pub status: char,
    pub path: String,
}

/// What differs from `from` to `to` (trees or commits), renames as delete + add.
pub fn changes(repo: &Path, from: &str, to: &str) -> Result<Vec<Change>, String> {
    let o = git_raw(repo, &["diff-tree", "-r", "-z", "--no-renames", "--name-status", from, to], &[], None)?;
    let mut it = o.split('\0').filter(|s| !s.is_empty());
    let mut out = vec![];
    while let (Some(st), Some(p)) = (it.next(), it.next()) {
        out.push(Change { status: st.chars().next().unwrap_or('M'), path: p.to_string() });
    }
    Ok(out)
}

/// The patch from `from` to `to` (at most `max` bytes, cut at a line) and its stat.
pub fn patch(repo: &Path, from: &str, to: &str, max: usize) -> Result<(String, String, bool), String> {
    let stat = git(repo, &["diff-tree", "-r", "--stat=200", from, to], &[], None)?;
    let p = git_raw(repo, &["diff-tree", "-r", "-p", "--no-color", "--no-ext-diff", from, to], &[], None)?;
    if p.len() <= max {
        return Ok((stat, p, false));
    }
    let cut = p[..max].rfind('\n').unwrap_or(max);
    let mut end = cut;
    while !p.is_char_boundary(end) {
        end -= 1;
    }
    Ok((stat, p[..end].to_string(), true))
}

/// Makes the folder hold `target`'s files, given that it holds `current` (a tree of it as it is now): writes what
/// differs through a temporary index and removes what `target` doesn't have. The index and HEAD stay.
pub fn restore(repo: &Path, current: &str, target: &str) -> Result<Vec<Change>, String> {
    let ch = changes(repo, current, target)?;
    let write: Vec<&str> = ch.iter().filter(|c| c.status != 'D').map(|c| c.path.as_str()).collect();
    if !write.is_empty() {
        let tmp = temp_dir()?;
        let r = (|| {
            let idx = tmp.join("index").to_string_lossy().into_owned();
            let env = [("GIT_INDEX_FILE", idx.as_str())];
            git(repo, &["read-tree", target], &env, None)?;
            let mut input = write.join("\0").into_bytes();
            input.push(0);
            git(repo, &["checkout-index", "-f", "-z", "--stdin"], &env, Some(input)).map(|_| ())
        })();
        let _ = std::fs::remove_dir_all(&tmp);
        r?;
    }
    for c in ch.iter().filter(|c| c.status == 'D') {
        let f = repo.join(&c.path);
        // Only inside the repo, never through a link out of it.
        if c.path.split('/').any(|x| x == "..") {
            continue;
        }
        if std::fs::symlink_metadata(&f).is_ok_and(|m| !m.is_dir()) {
            let _ = std::fs::remove_file(&f);
            let mut d = f.parent().map(Path::to_path_buf);
            while let Some(dir) = d {
                if dir == repo || std::fs::remove_dir(&dir).is_err() {
                    break;
                }
                d = dir.parent().map(Path::to_path_buf);
            }
        }
    }
    Ok(ch)
}
