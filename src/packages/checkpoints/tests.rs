//! Checkpoints on temp git repos with a recording database dumper (no Docker).

use super::*;
use crate::authority::{Caller, with_caller};
use std::process::Command;

fn sh_git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

/// A recording dumper: a dump writes `kind` into the file, a restore records the file's text.
#[derive(Default)]
struct Rec {
    restored: Mutex<Vec<String>>,
}

impl db::Dumper for Rec {
    fn dump(&self, _e: &Engine, project: &str, kind: &str, dir: &Path) -> Result<String, String> {
        let name = format!("{kind}.dump");
        std::fs::write(dir.join(&name), format!("{project}:{kind}:{}", crate::store::now())).map_err(|x| x.to_string())?;
        Ok(name)
    }
    fn restore(&self, _e: &Engine, _project: &str, kind: &str, file: &Path) -> Result<(), String> {
        let t = std::fs::read_to_string(file).map_err(|x| x.to_string())?;
        self.restored.lock().unwrap().push(format!("{kind}={t}"));
        Ok(())
    }
}

struct T {
    e: Engine,
    p: Project,
    dir: PathBuf,
    tmp: PathBuf,
    rec: Arc<Rec>,
}

impl Drop for T {
    fn drop(&mut self) {
        self.e.sup.stop_all();
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

fn setup(tag: &str) -> T {
    let tmp = std::env::temp_dir().join(format!("forge-cp-{tag}-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
    let dir = tmp.join("shop");
    std::fs::create_dir_all(&dir).unwrap();
    sh_git(&dir, &["init", "-q"]);
    sh_git(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    std::fs::write(dir.join(".gitignore"), "node_modules/\n.env\n").unwrap();
    std::fs::write(dir.join("app.js"), "console.log('v1')\n").unwrap();
    std::fs::write(dir.join("package.json"), "{\"dependencies\": {}}\n").unwrap();
    std::fs::write(dir.join("old.txt"), "old\n").unwrap();
    sh_git(&dir, &["add", "-A"]);
    sh_git(&dir, &["commit", "-q", "-m", "first"]);
    let e = Engine::open(tmp.join("d")).unwrap();
    crate::packages::install(&e, NAME, None).unwrap();
    let p = e.add_project_with(&dir.to_string_lossy(), crate::engine::AddOpts { group: None, index: false }).unwrap();
    for s in e.store.services(Some(&p.id)) {
        e.store.delete_service(&s.id).unwrap();
    }
    let rec = Arc::new(Rec::default());
    db::set_dumper(&e, rec.clone());
    T { e, p, dir, tmp, rec }
}

fn with_postgres(t: &T) {
    t.e.store
        .insert_resource(&crate::store::Resource { id: "r1".into(), project_id: Some(t.p.id.clone()), kind: "postgres".into(), name: "db".into(), mode: "shared".into(), info: json!({}) })
        .unwrap();
}

#[test]
fn a_checkpoint_keeps_uncommitted_and_untracked_files_without_touching_index_or_head() {
    let t = setup("take");
    std::fs::write(t.dir.join("app.js"), "console.log('v2')\n").unwrap();
    std::fs::write(t.dir.join("new.js"), "new\n").unwrap();
    std::fs::create_dir_all(t.dir.join("node_modules")).unwrap();
    std::fs::write(t.dir.join("node_modules/x.js"), "ignored\n").unwrap();
    std::fs::write(t.dir.join(".env"), "SECRET=abc\n").unwrap();
    // Something staged: the person's index must stay as it is.
    std::fs::write(t.dir.join("staged.txt"), "staged\n").unwrap();
    sh_git(&t.dir, &["add", "staged.txt"]);
    let head = sh_git(&t.dir, &["rev-parse", "HEAD"]);
    let status = sh_git(&t.dir, &["status", "--porcelain"]);
    let cached = sh_git(&t.dir, &["diff", "--cached", "--name-only"]);

    let v = take(&t.e, &t.p, "test", true).unwrap().unwrap();
    let id = v["id"].as_str().unwrap();
    assert_eq!(v["status"], "pending");
    assert_eq!(sh_git(&t.dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(sh_git(&t.dir, &["status", "--porcelain"]), status);
    assert_eq!(sh_git(&t.dir, &["diff", "--cached", "--name-only"]), cached);
    let files = sh_git(&t.dir, &["ls-tree", "-r", "--name-only", &format!("refs/forge/checkpoints/{id}")]);
    assert!(files.contains("new.js") && files.contains("staged.txt") && files.contains("app.js"), "{files}");
    assert!(!files.contains("node_modules") && !files.contains(".env"), "ignored files stay out: {files}");
    assert_eq!(sh_git(&t.dir, &["show", &format!("refs/forge/checkpoints/{id}:app.js")]), "console.log('v2')");
    // Not on any branch: a push never carries it.
    assert!(sh_git(&t.dir, &["branch", "--contains", &format!("refs/forge/checkpoints/{id}")]).is_empty());
    // The interval skips an unchanged folder; a forced one doesn't.
    assert!(take(&t.e, &t.p, "interval", false).unwrap().is_none());
    std::fs::write(t.dir.join("new.js"), "newer\n").unwrap();
    assert!(take(&t.e, &t.p, "interval", false).unwrap().is_some());
    assert_eq!(list(&t.e, &t.p.id, 10).len(), 2);
}

#[test]
fn env_names_and_database_copies_never_values() {
    let t = setup("names");
    with_postgres(&t);
    t.e.vault.set(&t.e.vault_owner(&t.p.id), &t.p.run_env, "DATABASE_URL", "postgres://u:very-secret-pw@x/db").unwrap();
    let v = take(&t.e, &t.p, "test", true).unwrap().unwrap();
    assert_eq!(v["envNames"], json!(["DATABASE_URL"]));
    assert_eq!(v["databases"][0]["kind"], "postgres");
    assert!(v["databases"][0]["error"].is_null());
    assert!(!v.to_string().contains("very-secret-pw"));
    let row: String = t.e.store.with(|c| c.query_row("SELECT env_names || manifest || dbs FROM checkpoint_points", [], |r| r.get(0))).unwrap();
    assert!(!row.contains("very-secret-pw"));
    // Off: no copy.
    set_settings(&t.e, &t.p, &json!({"includeDatabases": false})).unwrap();
    let v = take(&t.e, &t.p, "test", true).unwrap().unwrap();
    assert_eq!(v["databases"], json!([]));
}

#[test]
fn going_back_restores_files_and_databases_and_keeps_the_broken_state() {
    let t = setup("back");
    with_postgres(&t);
    std::fs::write(t.dir.join("wip.js"), "work in progress\n").unwrap();
    let good = take(&t.e, &t.p, "test", true).unwrap().unwrap();
    let good_id = good["id"].as_str().unwrap().to_string();
    set_status(&t.e, &good_id, "working");
    // It breaks: a file changes, one is added (with a dependency change), one is removed.
    std::fs::write(t.dir.join("app.js"), "throw new Error('boom')\n").unwrap();
    std::fs::write(t.dir.join("package.json"), "{\"dependencies\": {\"left-pad\": \"1\"}}\n").unwrap();
    std::fs::create_dir_all(t.dir.join("src/deep")).unwrap();
    std::fs::write(t.dir.join("src/deep/added.js"), "added\n").unwrap();
    std::fs::remove_file(t.dir.join("old.txt")).unwrap();
    let head = sh_git(&t.dir, &["rev-parse", "HEAD"]);
    let cached = sh_git(&t.dir, &["diff", "--cached", "--name-only"]);

    let pv = preview(&t.e, &t.p, &point(&t.e, &good_id).unwrap()).unwrap();
    assert_eq!(pv["fileCount"], 4, "{pv}");
    assert_eq!(pv["deps"], json!(["package.json"]));
    assert_eq!(pv["databases"], json!(["postgres"]));
    assert!(pv["lines"][0].as_str().unwrap().contains("4 files change"));

    let r = with_caller(Caller::Window, || go_back(&t.e, &t.p, &good_id)).unwrap();
    assert!(r["runId"].is_string());
    assert_eq!(std::fs::read_to_string(t.dir.join("app.js")).unwrap(), "console.log('v1')\n");
    assert_eq!(std::fs::read_to_string(t.dir.join("old.txt")).unwrap(), "old\n");
    assert_eq!(std::fs::read_to_string(t.dir.join("wip.js")).unwrap(), "work in progress\n");
    assert!(!t.dir.join("src/deep/added.js").exists() && !t.dir.join("src").exists(), "added files and their empty folders go");
    assert_eq!(sh_git(&t.dir, &["rev-parse", "HEAD"]), head);
    assert_eq!(sh_git(&t.dir, &["diff", "--cached", "--name-only"]), cached);
    assert_eq!(t.rec.restored.lock().unwrap().len(), 1);
    assert!(t.rec.restored.lock().unwrap()[0].starts_with("postgres="));
    let ov = overview(&t.e, &t.p, 10);
    assert_eq!(ov["goBack"]["done"], true);
    assert_eq!(ov["goBack"]["ok"], true, "{ov}");
    let saved = ov["goBack"]["result"]["saved"].as_str().unwrap().to_string();
    assert_eq!(point(&t.e, &saved).unwrap().status, "broken");
    // The broken state is still there.
    assert_eq!(sh_git(&t.dir, &["show", &format!("refs/forge/checkpoints/{saved}:app.js")]), "throw new Error('boom')");

    // Try again: the change working -> broken, secrets redacted.
    t.e.vault.set(&t.e.vault_owner(&t.p.id), &t.p.run_env, "API_KEY", "sk-live-abcdef0123456789").unwrap();
    std::fs::write(t.dir.join("app.js"), "const k = 'sk-live-abcdef0123456789'\n").unwrap();
    let broken2 = with_caller(Caller::Window, || take_locked(&t.e, &t.p, "test", true, "broken")).unwrap().unwrap();
    let r = try_again(&t.e, &t.p, None, broken2["id"].as_str()).unwrap();
    let brief = r["brief"].as_str().unwrap();
    assert!(brief.contains("app.js") && brief.contains("```diff"), "{brief}");
    assert!(!brief.contains("sk-live-abcdef0123456789"), "{brief}");
    assert!(brief.contains("- [ ]"));
    assert_eq!(overview(&t.e, &t.p, 10)["tryAgain"]["result"]["broken"], broken2["id"]);
}

#[test]
fn a_running_project_restarts_after_going_back_and_its_health_is_checked() {
    let t = setup("run");
    with_caller(Caller::Window, || t.e.add_service(&t.p.id, "api", "sleep 30", ".", None)).unwrap();
    let good = take(&t.e, &t.p, "test", true).unwrap().unwrap();
    let id = good["id"].as_str().unwrap().to_string();
    set_status(&t.e, &id, "working");
    with_caller(Caller::Window, || t.e.start(&t.p.id, None, None)).unwrap();
    std::fs::write(t.dir.join("app.js"), "broken\n").unwrap();
    with_caller(Caller::Window, || go_back(&t.e, &t.p, &id)).unwrap();
    let ov = overview(&t.e, &t.p, 10);
    assert_eq!(ov["goBack"]["result"]["started"], true, "{ov}");
    assert_eq!(ov["goBack"]["result"]["health"], "healthy", "{ov}");
    assert_eq!(ov["goBack"]["ok"], true);
    assert!(t.e.any_running(&t.p.id));
}

#[test]
fn working_and_broken_follow_health() {
    let t = setup("judge");
    with_caller(Caller::Window, || t.e.add_service(&t.p.id, "api", "sleep 30", ".", None)).unwrap();
    let a = take(&t.e, &t.p, "test", true).unwrap().unwrap();
    let a_id = a["id"].as_str().unwrap().to_string();
    // Nothing runs: it can't be judged yet.
    judge_with(&t.e, &t.p, 0);
    assert_eq!(point(&t.e, &a_id).unwrap().status, "pending");
    with_caller(Caller::Window, || t.e.start(&t.p.id, None, None)).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while t.e.health.project(&t.p.id) != crate::health::Level::Healthy && Instant::now() < end {
        crate::health::tick(&t.e);
        std::thread::sleep(Duration::from_millis(100));
    }
    judge_with(&t.e, &t.p, 0);
    assert_eq!(point(&t.e, &a_id).unwrap().status, "working");
    // A newer one, and the folder changes before it is judged, with a newer one after it: unverified.
    std::fs::write(t.dir.join("app.js"), "v3\n").unwrap();
    let b = take(&t.e, &t.p, "test", true).unwrap().unwrap();
    std::fs::write(t.dir.join("app.js"), "v4\n").unwrap();
    let _c = take(&t.e, &t.p, "test", true).unwrap().unwrap();
    judge_with(&t.e, &t.p, 3_600_000);
    assert_eq!(point(&t.e, b["id"].as_str().unwrap()).unwrap().status, "unverified");
    assert_eq!(last_working(&t.e, &t.p.id, None).unwrap().id, a_id);
}

#[test]
fn pruning_keeps_the_last_working_and_the_newest() {
    let t = setup("prune");
    let mut ids = vec![];
    for i in 0..3 {
        std::fs::write(t.dir.join("app.js"), format!("v{i}\n")).unwrap();
        ids.push(take(&t.e, &t.p, "test", true).unwrap().unwrap()["id"].as_str().unwrap().to_string());
    }
    set_status(&t.e, &ids[0], "working");
    // All three are old.
    t.e.store.with(|c| c.execute("UPDATE checkpoint_points SET created_at = created_at - 30 * 86400000", [])).unwrap();
    let n = prune(&t.e, &t.p, crate::store::now());
    assert_eq!(n, 1);
    assert!(point(&t.e, &ids[1]).is_none());
    assert!(!git::has_ref(&t.dir, &ids[1]));
    assert!(git::has_ref(&t.dir, &ids[0]) && git::has_ref(&t.dir, &ids[2]));
}

#[test]
fn tools_go_back_asks_the_person_and_preview_does_not() {
    let t = setup("mcp");
    let v = crate::mcp::call(&t.e, "checkpoint", &json!({"projectId": t.p.id, "note": "before a refactor"})).unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    assert!(v["reason"].as_str().unwrap().contains("before a refactor"));
    let l = crate::mcp::call(&t.e, "checkpoints", &json!({"projectId": t.p.id})).unwrap();
    assert_eq!(l["checkpoints"].as_array().unwrap().len(), 1);
    // No working one yet.
    assert!(crate::mcp::call(&t.e, "go_back", &json!({"projectId": t.p.id})).unwrap_err().contains("no working checkpoint"));
    set_status(&t.e, &id, "working");
    std::fs::write(t.dir.join("app.js"), "changed\n").unwrap();
    let pv = crate::mcp::call(&t.e, "go_back", &json!({"projectId": t.p.id, "preview": true})).unwrap();
    assert_eq!(pv["fileCount"], 1);
    // An agent: the person is asked; nothing changes meanwhile.
    let r = crate::mcp::call(&t.e, "go_back", &json!({"projectId": t.p.id})).unwrap();
    assert_eq!(r["pending"], true, "{r}");
    assert_eq!(std::fs::read_to_string(t.dir.join("app.js")).unwrap(), "changed\n");
    // Not installed: no tools.
    crate::packages::uninstall(&t.e, NAME, false).unwrap();
    assert!(crate::mcp::call(&t.e, "checkpoints", &json!({"projectId": t.p.id})).is_err());
    assert!(checkpoint_before(&t.e, &t.p.id, "merge").unwrap().is_none());
}

#[test]
fn checkpoint_before_follows_the_switch() {
    let t = setup("before");
    let v = checkpoint_before(&t.e, &t.p.id, "deploy").unwrap().unwrap();
    assert_eq!(v["reason"], "before deploy");
    set_settings(&t.e, &t.p, &json!({"enabled": false})).unwrap();
    assert!(checkpoint_before(&t.e, &t.p.id, "deploy").unwrap().is_none());
    // The defaults: the package's config file.
    set_defaults(&t.e, &json!({"everyMinutes": 15, "newProjects": false})).unwrap();
    assert_eq!(defaults(&t.e).every_minutes, 15);
    assert!(set_defaults(&t.e, &json!({"keepDays": 0})).is_err());
}

/// Other packages reach checkpoints through it: cleanup keeps data only with a checkpoint, the agents hooks take and
/// restore, "try again" becomes an agent job when agents is installed, a worktree database seeds from a Postgres copy.
#[test]
fn other_packages_use_checkpoints() {
    let t = setup("wired");
    with_postgres(&t);
    // cleanup: a checkpoint id, and none for a volume of no project.
    let id = crate::packages::cleanup::checkpoint_before(&t.e, Some(&t.p.id), "cleanup: pgdata").unwrap();
    assert_eq!(point(&t.e, &id).unwrap().reason, "before cleanup: pgdata");
    assert!(crate::packages::cleanup::checkpoint_before(&t.e, None, "x").is_err());
    // agents hooks.
    let h = crate::packages::agents::hooks::checkpoints();
    let id2 = h.take(&t.e, &t.p.id, "automation").unwrap();
    assert!(point(&t.e, &id2).is_some());
    assert!(h.restore(&t.e, Some("other"), &id2).is_err());
    // seeding: the newest copy with Postgres goes into the other tenant.
    let note = seed_database(&t.e, &t.p.id, "shop-wt").unwrap();
    assert!(note.contains("Seeded"), "{note}");
    assert_eq!(t.rec.restored.lock().unwrap().len(), 1);
    // try again: without agents a recorded request; with it a try_again job.
    assert!(request_agent_task(&t.e, &t.p, "t", "brief")["job"].is_null());
    crate::packages::install(&t.e, "agents", None).unwrap();
    let r = request_agent_task(&t.e, &t.p, "t", "- [ ] redo it");
    let job = crate::packages::agents::jobs::get(&t.e, r["job"].as_str().unwrap()).unwrap();
    assert_eq!((job["kind"].as_str(), job["source"].as_str()), (Some("try_again"), Some("checkpoints")));
    // Without the package: nothing taken, data kept.
    crate::packages::uninstall(&t.e, NAME, false).unwrap();
    assert!(crate::packages::cleanup::checkpoint_before(&t.e, Some(&t.p.id), "x").unwrap_err().starts_with("kept"));
    assert!(h.take(&t.e, &t.p.id, "x").is_err());
}

#[test]
fn ids_sort_by_time() {
    let a = new_id(1_765_620_900_000);
    assert!(a.starts_with("20251213T"), "{a}");
    assert!(new_id(1_765_620_900_000) < new_id(1_765_620_960_000));
}

#[test]
fn project_settings_live_in_the_projects_file_with_the_database_as_cache() {
    let t = setup("files");
    let file = project_file(&t.p);
    assert!(!file.exists());
    // No file: the defaults (reading tolerates a missing file).
    assert_eq!(settings(&t.e, &t.p.id), defaults(&t.e));
    set_settings(&t.e, &t.p, &json!({"enabled": false, "everyMinutes": 45})).unwrap();
    let doc = crate::packages::config::read(&file).unwrap().unwrap();
    assert_eq!((doc.front["enabled"].clone(), doc.front["every_minutes"].clone()), (json!(false), json!(45)));
    assert!(doc.front.get("keep_days").is_none(), "only what was set: {:?}", doc.front);
    assert!(doc.body.contains("## Log"));
    let s = settings(&t.e, &t.p.id);
    assert!(!s.enabled && s.every_minutes == 45 && s.keep_days == defaults(&t.e).keep_days);
    // The file wins and is what a teammate edits: the cache follows it.
    std::fs::write(&file, std::fs::read_to_string(&file).unwrap().replace("enabled: false", "enabled: true").replace("every_minutes: 45", "every_minutes: 60")).unwrap();
    let s = settings(&t.e, &t.p.id);
    assert!(s.enabled && s.every_minutes == 60);
    assert_eq!(own_from_cache(&t.e, &t.p.id).unwrap().every_minutes, Some(60));
    // The same file through the package manager (an agent's package_config_set with projectId).
    crate::packages::config_set(&t.e, crate::packages::get(NAME).unwrap(), Some(&t.p), &json!({"keep_days": 3}), Some("kept shorter"), false).unwrap();
    assert_eq!(settings(&t.e, &t.p.id).keep_days, 3);
    // A file that went away: the defaults again.
    std::fs::remove_file(&file).unwrap();
    assert_eq!(settings(&t.e, &t.p.id), defaults(&t.e));
}

#[test]
fn rows_from_before_the_files_move_to_files_once() {
    let t = setup("migrate");
    MIGRATED.lock().unwrap().retain(|d| d != &t.e.data);
    let _ = t.e.store.with(|c| c.execute("DELETE FROM _migrations WHERE name=?", [FILES_MIGRATION]));
    t.e.store
        .with(|c| {
            c.execute("INSERT OR REPLACE INTO checkpoint_projects(project_id, enabled, keep_days) VALUES(?, 0, 2)", [&t.p.id])?;
            c.execute("INSERT OR REPLACE INTO checkpoint_projects(project_id, enabled) VALUES('gone', 1)", [])
        })
        .unwrap();
    assert_eq!(migrate_settings_to_files(&t.e), 1);
    let doc = crate::packages::config::read(&project_file(&t.p)).unwrap().unwrap();
    assert_eq!((doc.front["enabled"].clone(), doc.front["keep_days"].clone()), (json!(false), json!(2)));
    assert!(doc.body.contains("moved here from Forge's database"));
    let s = settings(&t.e, &t.p.id);
    assert!(!s.enabled && s.keep_days == 2);
    // Once: recorded, never again (a later edit of the file is never overwritten from the database).
    MIGRATED.lock().unwrap().retain(|d| d != &t.e.data);
    std::fs::remove_file(project_file(&t.p)).unwrap();
    assert_eq!(migrate_settings_to_files(&t.e), 0);
    assert!(!project_file(&t.p).exists());
}

#[test]
fn uninstalling_a_package_keeps_its_projects_in_a_checkpoint_unless_deleted() {
    let t = setup("uninstall");
    let pkgs = |e: &Engine| crate::packages::installed_set(e);
    crate::packages::install(&t.e, "security", None).unwrap();
    std::fs::create_dir_all(t.dir.join(".forge")).unwrap();
    crate::packages::config_set(&t.e, crate::packages::get("security").unwrap(), Some(&t.p), &json!({}), Some("project settings"), false).unwrap();
    assert_eq!(crate::packages::projects_with_data(&t.e, crate::packages::get("security").unwrap()).len(), 1);
    let job = crate::packages::job(&t.e, "security");
    assert!(job.alive());
    let r = crate::packages::uninstall(&t.e, "security", false).unwrap();
    assert_eq!(r["checkpoints"][0]["project"], t.p.id.as_str(), "{r}");
    let id = r["checkpoints"][0]["checkpoint"].as_str().unwrap();
    assert!(point(&t.e, id).unwrap().reason.contains("before uninstalling the Security package"));
    // Its background jobs end now, without an engine restart; an install again starts a new generation.
    assert!(!job.alive());
    let at = Instant::now();
    assert!(!job.sleep(Duration::from_secs(30)));
    assert!(at.elapsed() < Duration::from_secs(2));
    assert!(!pkgs(&t.e).contains("security"));
    crate::packages::install(&t.e, "security", None).unwrap();
    assert!(crate::packages::job(&t.e, "security").alive() && !job.alive());
    // delete: true takes none.
    let before = list(&t.e, &t.p.id, 100).len();
    let r = crate::packages::uninstall(&t.e, "security", true).unwrap();
    assert_eq!(r["checkpoints"], json!([]));
    assert_eq!(list(&t.e, &t.p.id, 100).len(), before);
}
