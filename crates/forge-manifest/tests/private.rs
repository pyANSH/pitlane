use std::path::{Path, PathBuf};
use std::process::Command;

use forge_manifest::{allow_commit, ensure_private, is_private};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("forge-manifest-private-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap().status.success();
    assert!(ok, "git {args:?}");
}

fn init(dir: &Path) {
    git(dir, &["init", "-q"]);
}

fn exclude(dir: &Path) -> String {
    std::fs::read_to_string(dir.join(".git/info/exclude")).unwrap_or_default()
}

fn status(dir: &Path) -> String {
    let o = Command::new("git").arg("-C").arg(dir).args(["status", "--porcelain", "-uall"]).output().unwrap();
    String::from_utf8(o.stdout).unwrap()
}

#[test]
fn single_repo_round_trip() {
    let d = tmp("single");
    init(&d);
    std::fs::write(d.join("forge.toml"), "name = \"x\"\n").unwrap();
    std::fs::create_dir_all(d.join(".forge/scripts")).unwrap();
    std::fs::write(d.join(".forge/scripts/a.sh"), "echo\n").unwrap();
    std::fs::write(d.join("app.js"), "").unwrap();
    assert!(!is_private(&d));
    let r = ensure_private(&d).unwrap();
    assert_eq!(r.added.len(), 2, "{r:?}");
    assert!(r.tracked.is_empty());
    assert!(is_private(&d));
    assert!(exclude(&d).contains("/forge.toml\n/.forge/\n"));
    assert_eq!(status(&d), "?? app.js\n");
    // Twice is a no-op.
    let before = exclude(&d);
    assert!(ensure_private(&d).unwrap().added.is_empty());
    assert_eq!(exclude(&d), before);
    // Allow commit removes exactly Forge's lines.
    assert_eq!(allow_commit(&d).unwrap(), 3);
    assert!(!exclude(&d).contains("forge"), "{}", exclude(&d));
    assert!(!is_private(&d));
    assert!(status(&d).contains("forge.toml"));
}

#[test]
fn keeps_the_persons_lines() {
    let d = tmp("keep");
    init(&d);
    std::fs::write(d.join(".git/info/exclude"), "# mine\n*.log").unwrap();
    ensure_private(&d).unwrap();
    assert!(exclude(&d).starts_with("# mine\n*.log\n# Forge"));
    allow_commit(&d).unwrap();
    assert_eq!(exclude(&d), "# mine\n*.log\n");
}

#[test]
fn already_ignored_adds_nothing() {
    let d = tmp("ignored");
    init(&d);
    std::fs::write(d.join(".gitignore"), "forge.toml\n.forge/\n").unwrap();
    let r = ensure_private(&d).unwrap();
    assert!(r.added.is_empty(), "{r:?}");
    assert!(is_private(&d));
}

#[test]
fn tracked_file_is_reported() {
    let d = tmp("tracked");
    init(&d);
    std::fs::write(d.join("forge.toml"), "name = \"x\"\n").unwrap();
    git(&d, &["add", "forge.toml"]);
    let r = ensure_private(&d).unwrap();
    assert_eq!(r.tracked.len(), 1, "{r:?}");
    assert!(!is_private(&d));
}

#[test]
fn folder_of_repos_and_subfolder() {
    // storefront shape: outer folder has no .git, the repos are inside it.
    let outer = tmp("outer");
    for r in ["api", "web"] {
        std::fs::create_dir_all(outer.join(r)).unwrap();
        init(&outer.join(r));
    }
    std::fs::create_dir_all(outer.join("notes")).unwrap();
    let r = ensure_private(&outer).unwrap();
    assert_eq!(r.repos.len(), 2);
    assert!(exclude(&outer.join("api")).contains("/forge.toml"));
    assert!(is_private(&outer));
    allow_commit(&outer).unwrap();
    assert!(!exclude(&outer.join("web")).contains("forge"));

    // A project folder inside a bigger repo: the lines carry the sub-path.
    let big = tmp("big");
    init(&big);
    std::fs::create_dir_all(big.join("apps/shop")).unwrap();
    ensure_private(&big.join("apps/shop")).unwrap();
    assert!(exclude(&big).contains("/apps/shop/forge.toml\n/apps/shop/.forge/\n"));
    std::fs::write(big.join("apps/shop/forge.toml"), "").unwrap();
    assert!(!status(&big).contains("forge.toml"));

    // No repo anywhere: nothing to do, and private.
    let plain = std::env::temp_dir().join(format!("forge-manifest-plain-{}", std::process::id()));
    std::fs::create_dir_all(&plain).unwrap();
    if !Command::new("git").arg("-C").arg(&plain).args(["rev-parse"]).output().unwrap().status.success() {
        assert!(ensure_private(&plain).unwrap().no_repo());
        assert!(is_private(&plain));
    }
}

#[test]
fn worktree_uses_the_main_exclude() {
    let d = tmp("wt");
    init(&d);
    git(&d, &["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "x"]);
    let wt = d.join("wt");
    git(&d, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    ensure_private(&wt).unwrap();
    assert!(exclude(&d).contains("/forge.toml"));
    std::fs::write(wt.join("forge.toml"), "").unwrap();
    assert!(!status(&wt).contains("forge.toml"));
}

/// A `.git/info/exclude` that is a link must not be written through: it could point at any file.
#[cfg(unix)]
#[test]
fn exclude_link_is_not_followed() {
    let d = tmp("exlink");
    init(&d);
    let victim = tmp("exlink-victim").join("victim.txt");
    std::fs::write(&victim, "keep\n").unwrap();
    let ex = d.join(".git/info/exclude");
    let _ = std::fs::remove_file(&ex);
    std::os::unix::fs::symlink(&victim, &ex).unwrap();
    let r = ensure_private(&d);
    assert!(r.is_err(), "{r:?}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep\n");
    std::fs::write(&victim, "keep\n/forge.toml\n").unwrap();
    assert!(allow_commit(&d).is_err());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep\n/forge.toml\n");
}

/// A `.git` file whose `gitdir:` points at a folder that is not a git folder must not get an
/// `info/exclude` written into it.
#[test]
fn gitdir_pointer_to_a_plain_folder_is_ignored() {
    let d = tmp("gitptr");
    let victim = tmp("gitptr-victim");
    std::fs::write(d.join(".git"), format!("gitdir: {}\n", victim.display())).unwrap();
    let r = ensure_private(&d).unwrap();
    assert!(!victim.join("info").exists());
    assert!(r.added.is_empty(), "{r:?}");
}

/// Allow commit only drops Forge's lines: the person's own lines keep their CRLF endings.
#[test]
fn allow_commit_keeps_the_persons_line_endings() {
    let d = tmp("crlf");
    init(&d);
    std::fs::write(d.join(".git/info/exclude"), "a\r\nb\r\n").unwrap();
    ensure_private(&d).unwrap();
    assert!(allow_commit(&d).unwrap() > 0);
    assert_eq!(exclude(&d), "a\r\nb\r\n");
}
