//! The worktrees package against real temporary git repos (never the person's): new from the environment's base,
//! limits, adoption, status, Check (with a fake runner), preview and merge (plumbing and in-folder, merge / squash /
//! rebase, stop at the first conflict), cleanup, seeding and the gates.

use super::core::{self, MergeOpts, RemoveOpts};
use super::Worktrees;
use crate::authority::{self, Caller, ToolGate};
use crate::engine::{AddOpts, Engine};
use crate::instances::fake::Fake;
use crate::packages;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

fn sh(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git").arg("-C").arg(dir).args(args).env("GIT_TERMINAL_PROMPT", "0").output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str, msg: &str) {
    std::fs::write(dir.join(file), text).unwrap();
    sh(dir, &["add", file]);
    sh(dir, &["commit", "-q", "--no-verify", "-m", msg]);
}

struct T {
    e: Engine,
    tmp: PathBuf,
    repo: PathBuf,
}

impl T {
    /// Repo `shop` on `main` (README), with `develop` one commit ahead; project `shop` registered, no services; the
    /// package installed and dev's base `develop`, prod's `main`.
    fn new(tag: &str) -> T {
        let tmp = std::env::temp_dir().join(format!("forge-wt-{tag}-{}", crate::vault::random_hex(4)));
        let repo = tmp.join("shop");
        std::fs::create_dir_all(&repo).unwrap();
        sh(&repo, &["init", "-q"]);
        sh(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        for (k, v) in [("user.name", "Test"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")] {
            sh(&repo, &["config", k, v]);
        }
        commit(&repo, "README", "hello\n", "first");
        sh(&repo, &["branch", "develop"]);
        sh(&repo, &["checkout", "-q", "develop"]);
        commit(&repo, "dev.txt", "dev\n", "dev work");
        sh(&repo, &["checkout", "-q", "main"]);
        let mut e = Engine::open(tmp.join("d")).unwrap();
        Fake::install(&mut e);
        let p = e.add_project_with(&repo.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
        assert_eq!(p.id, "shop");
        for s in e.store.services(Some("shop")) {
            e.store.delete_service(&s.id).unwrap();
        }
        assert!(packages::refusal(&e, "worktree_new").is_some(), "not installed: refused");
        packages::install(&e, "worktrees", None).unwrap();
        assert!(packages::refusal(&e, "worktree_new").is_none());
        let t = T { e, tmp, repo };
        t.config(json!({"base_branches": {"dev": "develop", "prod": "main"}}));
        t
    }
    fn config(&self, values: Value) {
        let p = self.e.project("shop").unwrap();
        packages::config_set(&self.e, &Worktrees, Some(&p), &values, None, false).unwrap();
    }
    fn call(&self, name: &str, a: Value) -> Result<Value, String> {
        authority::with_caller(Caller::Window, || packages::call(&self.e, name, &a).unwrap())
    }
    fn new_wt(&self, name: &str, env: &str) -> Value {
        self.call("worktree_new", json!({"projectId": "shop", "name": name, "env": env, "owner": "agent-1"})).unwrap()
    }
    fn get(&self, id: &str) -> Value {
        let l = core::list(&self.e, Some("shop")).unwrap();
        l["worktrees"].as_array().unwrap().iter().find(|w| w["id"] == id).cloned().unwrap_or(Value::Null)
    }
    fn done(self) {
        self.e.shutdown();
        let _ = std::fs::remove_dir_all(self.tmp);
    }
}

#[test]
fn a_new_worktree_starts_from_its_environments_base_with_owner_and_instance() {
    let t = T::new("new");
    let v = t.new_wt("feat-a", "dev");
    assert_eq!(v["id"], "shop:feat-a");
    assert_eq!((v["base"].as_str(), v["env"].as_str(), v["owner"].as_str(), v["ownerKind"].as_str()), (Some("develop"), Some("dev"), Some("agent-1"), Some("person")));
    let path = PathBuf::from(v["path"].as_str().unwrap());
    assert!(path.starts_with(crate::instances::norm(&t.e.data.join("worktrees").join("shop"))), "under Forge's folder: {path:?}");
    assert_eq!(sh(&t.repo, &["rev-parse", "feat-a"]), sh(&t.repo, &["rev-parse", "develop"]), "branched from develop");
    assert!(path.join("dev.txt").is_file());
    let inst = v["instance"].as_str().expect("its own instance (ports, database tenant)").to_string();
    assert!(crate::instances::get(&t.e, &inst).is_some());
    assert_eq!((v["ahead"].as_u64(), v["behind"].as_u64(), v["dirty"].as_u64(), v["merged"].as_bool(), v["stale"].as_bool()), (Some(0), Some(0), Some(0), Some(false), Some(false)));

    // prod starts from main; a thread owns it.
    let w = t.call("worktree_new", json!({"projectId": "shop", "name": "hotfix", "env": "prod", "thread": "t3-thread-9"})).unwrap();
    assert_eq!((w["base"].as_str(), w["owner"].as_str(), w["ownerKind"].as_str()), (Some("main"), Some("t3-thread-9"), Some("thread")));
    assert_eq!(sh(&t.repo, &["rev-parse", "hotfix"]), sh(&t.repo, &["rev-parse", "main"]));

    // A base that doesn't exist falls back to the repo's branch, with a note.
    t.config(json!({"base_branches": {"dev": "nope", "staging": "nope"}}));
    let s = t.new_wt("feat-b", "staging");
    assert_eq!(s["base"], "main");
    assert!(s["notes"].to_string().contains("has no branch nope"), "{s}");

    // Bad names and taken branches.
    assert!(t.call("worktree_new", json!({"projectId": "shop", "name": "bad..name"})).unwrap_err().contains("isn't a branch name"));
    assert!(t.call("worktree_new", json!({"projectId": "shop", "name": "main"})).unwrap_err().contains("checked out already"));
    // An instance is not a main project.
    assert!(t.call("worktree_new", json!({"projectId": inst, "name": "x"})).unwrap_err().contains("give the main project"));
    t.done();
}

#[test]
fn the_limit_refuses_a_new_worktree_beyond_max() {
    let t = T::new("limit");
    t.config(json!({"max_worktrees": 2}));
    t.new_wt("a", "dev");
    t.new_wt("b", "dev");
    let err = t.call("worktree_new", json!({"projectId": "shop", "name": "c"})).unwrap_err();
    assert!(err.contains("its limit is 2"), "{err}");
    assert!(!t.e.data.join("worktrees/shop/c").exists(), "nothing made");
    t.done();
}

#[test]
fn worktrees_made_outside_forge_are_adopted_and_gone_ones_dropped() {
    let t = T::new("adopt");
    let plain = t.tmp.join("plain-wt");
    sh(&t.repo, &["worktree", "add", "-q", "-b", "by-hand", &plain.to_string_lossy()]);
    let cc = t.repo.join(".claude/worktrees/agent-x");
    sh(&t.repo, &["worktree", "add", "-q", "-b", "claude/agent-x", &cc.to_string_lossy()]);
    let r = core::scan(&t.e);
    assert_eq!(r["adopted"].as_array().unwrap().len(), 2, "{r}");
    let l = t.call("worktrees", json!({"projectId": "shop"})).unwrap();
    let ws = l["worktrees"].as_array().unwrap();
    let by = |b: &str| ws.iter().find(|w| w["branch"] == b).cloned().unwrap();
    assert_eq!((by("by-hand")["owner"].as_str(), by("by-hand")["origin"].as_str(), by("by-hand")["source"].as_str()), (Some("unknown"), Some("adopted"), Some("git")));
    assert_eq!(by("claude/agent-x")["source"], "claude-code");
    assert_eq!(by("by-hand")["base"], "develop", "the dev base");
    assert!(core::scan(&t.e)["adopted"].as_array().unwrap().is_empty(), "adopted once");

    // Forge's own new one isn't adopted again.
    t.new_wt("mine", "dev");
    assert!(core::scan(&t.e)["adopted"].as_array().unwrap().is_empty());

    // Deleted by hand: dropped at the next scan.
    std::fs::remove_dir_all(&plain).unwrap();
    sh(&t.repo, &["worktree", "prune"]);
    let r = core::scan(&t.e);
    assert_eq!(r["gone"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(core::items(&t.e, Some("shop")).len(), 2);
    t.done();
}

#[test]
fn status_tracks_ahead_behind_dirty_stale_and_remote() {
    let t = T::new("status");
    let v = t.new_wt("feat", "dev");
    let id = v["id"].as_str().unwrap().to_string();
    let wt = PathBuf::from(v["path"].as_str().unwrap());
    commit(&wt, "a.txt", "a\n", "feat 1");
    commit(&wt, "b.txt", "b\n", "feat 2");
    std::fs::write(wt.join("scratch.txt"), "x").unwrap();
    sh(&t.repo, &["checkout", "-q", "develop"]);
    commit(&t.repo, "d2.txt", "d\n", "dev 2");
    sh(&t.repo, &["checkout", "-q", "main"]);
    let w = t.get(&id);
    assert_eq!((w["ahead"].as_u64(), w["behind"].as_u64(), w["dirty"].as_u64()), (Some(2), Some(1), Some(1)), "{w}");
    assert_eq!(w["lastCommit"]["subject"], "feat 2");
    assert_eq!((w["stale"].as_bool(), w["merged"].as_bool(), w["running"].as_bool()), (Some(false), Some(false), Some(false)));
    // stale_after_days 0: any commit is old enough.
    t.config(json!({"stale_after_days": 0}));
    assert_eq!(t.get(&id)["stale"], true);
    // An upstream: ahead / behind the remote.
    let remote = t.tmp.join("remote.git");
    sh(&t.tmp, &["init", "-q", "--bare", &remote.to_string_lossy()]);
    sh(&t.repo, &["remote", "add", "origin", &remote.to_string_lossy()]);
    sh(&wt, &["push", "-q", "-u", "origin", "feat"]);
    commit(&wt, "c.txt", "c\n", "feat 3");
    let w = t.get(&id);
    assert_eq!((w["remote"]["ahead"].as_u64(), w["remote"]["behind"].as_u64()), (Some(1), Some(0)), "{w}");
    t.done();
}

fn fake_runner(cmd: &str, dir: &Path) -> (i32, String) {
    assert!(dir.is_dir());
    if cmd.contains("fail") { (1, format!("{cmd}: 2 tests failed")) } else { (0, format!("{cmd}: ok")) }
}

#[test]
fn check_runs_the_commands_in_the_worktree_and_records_the_result() {
    let t = T::new("check");
    core::set_runner(Some(fake_runner));
    let id = t.new_wt("feat", "dev")["id"].as_str().unwrap().to_string();
    // Nothing configured and no stack: no checks.
    let r = t.call("worktree_check", json!({"id": id, "wait": true})).unwrap();
    assert_eq!(r["check"]["state"], "no-checks");
    t.config(json!({"check_commands": ["lint ok", "test fail", "never"]}));
    let r = t.call("worktree_check", json!({"id": id, "wait": true, "qaReview": true})).unwrap();
    assert_eq!(r["check"]["state"], "failed", "{r}");
    let res = r["check"]["results"].as_array().unwrap();
    assert_eq!(res.len(), 2, "stops at the first failure: {r}");
    assert_eq!(res[1]["tail"], "test fail: 2 tests failed");
    assert_eq!(r["handoff"]["kind"], "qa-review");
    assert!(r["handoff"]["checklist"].as_array().unwrap().len() >= 3);
    let w = t.get(&id);
    assert_eq!((w["check"]["state"].as_str(), w["handoff"]["kind"].as_str()), (Some("failed"), Some("qa-review")));
    t.config(json!({"check_commands": ["lint ok", "test ok"]}));
    assert_eq!(t.call("worktree_check", json!({"id": id, "wait": true})).unwrap()["check"]["state"], "passed");
    // Commands picked from the stack.
    let s = core::settings(&t.e, None);
    std::fs::write(t.tmp.join("package.json"), r#"{"scripts": {"test": "vitest", "lint": "eslint ."}}"#).unwrap();
    std::fs::write(t.tmp.join("Cargo.toml"), "").unwrap();
    assert_eq!(core::check_commands(&s, &t.tmp), ["npm run lint", "npm test", "cargo test"]);
    core::set_runner(None);
    t.done();
}

#[test]
fn merge_previews_then_merges_in_order_and_stops_at_the_first_conflict() {
    let t = T::new("merge");
    let a = t.new_wt("a", "dev");
    let b = t.new_wt("b", "dev");
    let c = t.new_wt("c", "dev");
    let p = |v: &Value| PathBuf::from(v["path"].as_str().unwrap());
    commit(&p(&a), "a.txt", "a\n", "a work");
    commit(&p(&b), "dev.txt", "b's version\n", "b changes dev.txt");
    commit(&p(&c), "c.txt", "c\n", "c work");
    // develop moves on and touches dev.txt too: b conflicts.
    sh(&t.repo, &["checkout", "-q", "develop"]);
    commit(&t.repo, "dev.txt", "develop's version\n", "develop changes dev.txt");
    sh(&t.repo, &["checkout", "-q", "main"]);

    let pv = t.call("worktree_merge", json!({"ids": ["shop:a", "shop:b"], "preview": true})).unwrap();
    let (pa, pb) = (&pv["previews"][0], &pv["previews"][1]);
    assert_eq!((pa["clean"].as_bool(), pa["ahead"].as_u64(), pa["files"].as_u64()), (Some(true), Some(1), Some(1)), "{pa}");
    assert_eq!(pb["clean"], false);
    assert_eq!(pb["conflicts"], json!(["dev.txt"]));
    let before = sh(&t.repo, &["rev-parse", "develop"]);
    assert_eq!(before, sh(&t.repo, &["rev-parse", "develop"]), "a preview changes nothing");

    let r = core::merge(&t.e, &["shop:a".into(), "shop:b".into(), "shop:c".into()], &MergeOpts { mode: "merge".into(), hand_conflicts: true, cleanup: false }).unwrap();
    assert_eq!(r["merged"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(r["stoppedAt"], "shop:b");
    assert_eq!(r["conflicts"], json!(["dev.txt"]));
    assert_eq!(r["notMerged"], json!(["shop:c"]));
    assert_eq!(r["handoff"]["kind"], "conflicts");
    // develop (checked out nowhere) got a merge commit with two parents; main's folder untouched.
    let head = sh(&t.repo, &["rev-parse", "develop"]);
    assert_ne!(head, before);
    assert_eq!(sh(&t.repo, &["rev-list", "--parents", "-n", "1", "develop"]).split_whitespace().count(), 3, "a merge commit");
    assert!(sh(&t.repo, &["ls-tree", "--name-only", "develop"]).contains("a.txt"));
    assert_eq!(sh(&t.repo, &["symbolic-ref", "--short", "HEAD"]), "main");
    assert_eq!(sh(&t.repo, &["status", "--porcelain", "--untracked-files=no"]), "", "main's folder clean");
    // The checkpoint ref points at where develop was.
    let cp = r["merged"][0]["checkpoint"]["ref"].as_str().unwrap().to_string();
    assert_eq!(sh(&t.repo, &["rev-parse", &cp]), before);
    assert_eq!(t.get("shop:a")["merged"], true);
    assert_eq!(t.get("shop:c")["merged"], false);
    // Nothing to merge twice.
    let again = core::merge(&t.e, &["shop:a".into()], &MergeOpts { mode: "merge".into(), hand_conflicts: false, cleanup: false }).unwrap();
    assert!(again["error"].as_str().unwrap().contains("nothing to merge"), "{again}");

    // Cleanup of merged ones: a goes with its branch, instance and folder; b and c stay.
    let inst = t.get("shop:a")["instance"].as_str().unwrap().to_string();
    let cl = core::cleanup(&t.e, Some("shop"), "merged").unwrap();
    assert_eq!(cl["removed"].as_array().unwrap().len(), 1, "{cl}");
    assert!(!p(&a).exists());
    assert!(t.e.store.project(&inst).is_none(), "instance removed");
    assert!(!sh(&t.repo, &["branch", "--list", "a"]).contains('a'), "merged branch deleted");
    assert_eq!(core::items(&t.e, Some("shop")).len(), 2);
    t.done();
}

#[test]
fn squash_into_a_checked_out_base_and_rebase() {
    let t = T::new("squash");
    let a = t.new_wt("sq", "prod");
    let pa = PathBuf::from(a["path"].as_str().unwrap());
    commit(&pa, "x.txt", "1\n", "x1");
    commit(&pa, "y.txt", "2\n", "x2");
    // main is checked out in the project's folder, with an uncommitted change: refused.
    std::fs::write(t.repo.join("README"), "edited\n").unwrap();
    let r = core::merge(&t.e, &["shop:sq".into()], &MergeOpts { mode: "squash".into(), hand_conflicts: false, cleanup: false }).unwrap();
    assert!(r["error"].as_str().unwrap().contains("uncommitted changes"), "{r}");
    sh(&t.repo, &["checkout", "--", "README"]);
    let before = sh(&t.repo, &["rev-parse", "main"]);
    let r = core::merge(&t.e, &["shop:sq".into()], &MergeOpts { mode: "squash".into(), hand_conflicts: false, cleanup: true }).unwrap();
    assert_eq!(r["merged"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(sh(&t.repo, &["rev-list", "--count", &format!("{before}..main")]), "1", "one squashed commit");
    assert!(t.repo.join("y.txt").is_file(), "merged in the checked-out folder");
    assert!(r["merged"][0]["cleanup"]["removed"].is_string(), "cleaned up: {r}");
    assert!(sh(&t.repo, &["branch", "--list", "sq"]).is_empty(), "a squash-merged branch Forge recorded is deleted");

    // Rebase: the branch is replayed on its base, then the base fast-forwards.
    let b = t.new_wt("rb", "dev");
    let pb = PathBuf::from(b["path"].as_str().unwrap());
    commit(&pb, "r.txt", "r\n", "r1");
    sh(&t.repo, &["checkout", "-q", "develop"]);
    commit(&t.repo, "other.txt", "o\n", "develop moves");
    sh(&t.repo, &["checkout", "-q", "main"]);
    let r = t.call("worktree_merge", json!({"id": "shop:rb", "mode": "rebase"})).unwrap();
    assert_eq!(r["merged"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(sh(&t.repo, &["rev-parse", "develop"]), sh(&t.repo, &["rev-parse", "rb"]), "fast-forwarded");
    assert_eq!(sh(&t.repo, &["rev-list", "--parents", "-n", "1", "develop"]).split_whitespace().count(), 2, "linear");
    assert_eq!(t.get("shop:rb")["merged"], true);
    t.done();
}

#[test]
fn remove_keeps_work_and_unmerged_branches() {
    let t = T::new("remove");
    let v = t.new_wt("w", "dev");
    let wt = PathBuf::from(v["path"].as_str().unwrap());
    commit(&wt, "w.txt", "w\n", "w1");
    std::fs::write(wt.join("w.txt"), "changed\n").unwrap();
    let err = core::remove(&t.e, "shop:w", RemoveOpts { delete_branch: true }).unwrap_err();
    assert!(err.contains("uncommitted change"), "{err}");
    assert!(wt.is_dir());
    sh(&wt, &["checkout", "--", "w.txt"]);
    // Stale cleanup: the folder goes, the unmerged branch stays.
    t.config(json!({"stale_after_days": 0}));
    let r = t.call("worktree_remove", json!({"projectId": "shop", "stale": true})).unwrap();
    assert_eq!(r["removed"].as_array().unwrap().len(), 1, "{r}");
    assert!(r.to_string().contains("Kept the branch w"), "{r}");
    assert!(!wt.exists());
    assert_eq!(sh(&t.repo, &["branch", "--list", "w"]).trim_start_matches(['*', ' ']), "w");
    // A fresh branch with no commits isn't merged (not removed by "remove merged").
    t.new_wt("fresh", "dev");
    assert!(core::cleanup(&t.e, Some("shop"), "merged").unwrap()["removed"].as_array().unwrap().is_empty());
    t.done();
}

#[test]
fn a_seed_script_fills_the_new_worktree() {
    let t = T::new("seed");
    t.config(json!({"seed_script": "echo seeded > seeded.txt"}));
    let v = t.new_wt("s", "dev");
    assert!(PathBuf::from(v["path"].as_str().unwrap()).join("seeded.txt").is_file(), "{v}");
    assert!(v["notes"].to_string().contains("Seeded its database"), "{v}");
    t.config(json!({"seed_script": "", "seed_from_checkpoint": true}));
    let v = t.new_wt("s2", "dev");
    assert!(v["notes"].to_string().contains("wasn't seeded from a checkpoint"), "the hook says why: {v}");
    t.done();
}

#[test]
fn agents_need_the_person_to_merge_or_remove() {
    let t = T::new("gate");
    let v = t.new_wt("g", "dev");
    commit(&PathBuf::from(v["path"].as_str().unwrap()), "g.txt", "g\n", "g1");
    let gate = |name: &str, a: Value| authority::with_caller(Caller::agent(), || authority::tool_gate(&t.e, name, &a));
    assert!(matches!(gate("worktree_new", json!({"projectId": "shop", "name": "x"})), ToolGate::Free));
    assert!(matches!(gate("worktrees", json!({})), ToolGate::Free));
    assert!(matches!(gate("worktree_check", json!({"id": "shop:g"})), ToolGate::Free));
    assert!(matches!(gate("worktree_merge", json!({"id": "shop:g", "preview": true})), ToolGate::Free));
    assert!(matches!(gate("worktree_merge", json!({"id": "shop:g", "mode": "pr"})), ToolGate::Free));
    match gate("worktree_merge", json!({"id": "shop:g"})) {
        ToolGate::Ask(sp) => {
            assert!(sp.title.contains("merge g into develop"), "{}", sp.title);
            assert!(sp.lines.iter().any(|l| l.contains("1 commits")), "{:?}", sp.lines);
        }
        _ => panic!("a merge asks"),
    }
    assert!(matches!(gate("worktree_remove", json!({"id": "shop:g"})), ToolGate::Ask(_)));
    assert!(matches!(gate("worktree_remove", json!({"projectId": "shop", "merged": true})), ToolGate::Ask(_)));
    assert!(matches!(gate("worktree_merge", json!({"id": "shop:nope"})), ToolGate::Refuse(_)));
    // pr mode goes through the git package's pull requests: this repo has no remote, so it says so.
    let r = t.call("worktree_merge", json!({"id": "shop:g", "mode": "pr"})).unwrap();
    assert!(r["pullRequests"][0]["error"].as_str().unwrap().contains("no remote"), "{r}");
    t.done();
}

#[test]
fn package_checks_want_base_branches() {
    use crate::packages::Package;
    let mut m = serde_json::Map::new();
    m.insert("base_branches".into(), json!({"dev": "develop"}));
    m.insert("max_worktrees".into(), json!(3));
    let e = Engine::open(std::env::temp_dir().join(format!("forge-wt-chk-{}", crate::vault::random_hex(4)))).unwrap();
    assert!(Worktrees.checks(&e, &m).iter().all(|c| c.ok));
    m.insert("base_branches".into(), json!({}));
    assert!(!Worktrees.checks(&e, &m).iter().all(|c| c.ok));
    let d = e.data.clone();
    e.shutdown();
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn adopted_worktrees_get_their_owner_when_forge_can_tell() {
    let t = T::new("owners");
    let session = t.repo.join(".claude/worktrees/4f0c2a9e-1b2c-4d5e-8f90-0123456789AB");
    sh(&t.repo, &["worktree", "add", "-q", "-b", "claude/session", &session.to_string_lossy()]);
    let sub = t.repo.join(".claude/worktrees/agent-a1b2c3");
    sh(&t.repo, &["worktree", "add", "-q", "-b", "worktree-agent-a1b2c3", &sub.to_string_lossy()]);
    // T3 Code: its own database says which thread made the folder.
    let t3wt = t.tmp.join("h/.t3/worktrees/shop/t3-0011aabb-1122334455667788");
    sh(&t.repo, &["worktree", "add", "-q", "-b", "t3/fix-cart", &t3wt.to_string_lossy()]);
    let db = t.e.data.join("home/.t3/userdata");
    std::fs::create_dir_all(&db).unwrap();
    let c = rusqlite::Connection::open(db.join("statev2.sqlite")).unwrap();
    c.execute_batch("CREATE TABLE projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, worktree_path TEXT, deleted_at TEXT);").unwrap();
    c.execute("INSERT INTO projection_threads VALUES('thread-42', 'p', ?, NULL)", [t3wt.to_string_lossy()]).unwrap();
    drop(c);
    let r = core::scan(&t.e);
    assert_eq!(r["adopted"].as_array().unwrap().len(), 3, "one scan: {r}");
    let items = core::items(&t.e, Some("shop"));
    let by = |b: &str| items.iter().find(|i| i.branch.as_deref() == Some(b)).cloned().unwrap();
    let o = |b: &str| (by(b).owner, by(b).owner_kind);
    assert_eq!(o("claude/session"), ("claude:4f0c2a9e-1b2c-4d5e-8f90-0123456789ab".to_string(), "thread".to_string()));
    assert_eq!(o("worktree-agent-a1b2c3"), ("claude-code:agent-a1b2c3".to_string(), "agent".to_string()));
    assert_eq!(o("t3/fix-cart"), ("thread-42".to_string(), "thread".to_string()));
    assert_eq!(by("t3/fix-cart").source, "t3");
    t.done();
}
