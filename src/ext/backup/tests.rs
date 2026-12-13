use super::*;
use crate::store::{Project, now};
use std::path::PathBuf;

const PASS: &str = "correct horse battery staple";
const CANARY: &str = "canary-value-that-must-never-show";

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("forge-backup-{tag}-{}", crate::vault::hex(&crate::vault::random_bytes::<6>())));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn project(id: &str, path: &Path) -> Project {
    Project { id: id.into(), name: id.to_uppercase(), path: path.join(id).to_string_lossy().into_owned(), stack: "node".into(), stacks: vec![], kind: "app".into(), group_id: None, run_env: "dev".into(), folder: "personal".into(), created_at: now() }
}

/// A Forge with a project, a sealed value, a setting, an Authenticator key and a pairing.
fn seeded(tag: &str) -> (Engine, PathBuf) {
    let root = temp(tag);
    let e = Engine::open(root.join("data")).unwrap();
    e.store.insert_project(&project("shop", &root)).unwrap();
    e.vault.set("project:shop", "dev", "API_KEY", CANARY).unwrap();
    e.store.set_setting("editor", &json!("helix")).unwrap();
    std::fs::write(e.data.join("authenticator.key"), [7u8; 32]).unwrap();
    e.store.with(|c| c.execute("INSERT INTO remote_devices(id, name, secret, paired_at) VALUES('peer', 'Desk', 'sealed', 1)", [])).unwrap();
    let _ = crate::engine::my_id(&e);
    (e, root)
}

fn fresh(tag: &str) -> (Engine, PathBuf) {
    let root = temp(tag);
    let e = Engine::open(root.join("data")).unwrap();
    e.store.insert_project(&project("other", &root)).unwrap();
    e.vault.set("project:other", "dev", "MINE", "value-of-the-other-computer").unwrap();
    (e, root)
}

fn saved(e: &Engine, root: &Path) -> PathBuf {
    let f = root.join("out.forgebackup");
    save(e, f.to_str().unwrap(), PASS, false).unwrap();
    f
}

/// Stops this engine and starts the next, the way a real restart would finish the restore.
fn restart(e: Engine) -> Engine {
    let data = e.data.clone();
    drop(e);
    Engine::open(data).unwrap()
}

fn value(e: &Engine, owner: &str, name: &str) -> Option<String> {
    e.vault.values(owner, "dev").unwrap().get(name).cloned()
}

fn nothing_changed(e: &Engine) {
    assert!(!swap::test_hooks::pending_dir(&e.data).exists(), "nothing prepared");
    assert!(swap::safety_list(&e.data).is_empty(), "no safety copy needed");
    assert!(e.store.project("other").is_some());
    assert_eq!(value(e, "project:other", "MINE").as_deref(), Some("value-of-the-other-computer"));
}

fn ls(root: &Path) -> Vec<String> {
    let mut out = vec![];
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for x in std::fs::read_dir(d).unwrap().flatten() {
            if x.path().is_dir() {
                stack.push(x.path());
            } else {
                out.push(x.path().strip_prefix(root).unwrap().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    out
}

#[test]
fn round_trip_onto_a_new_computer() {
    let (a, ra) = seeded("rt-a");
    let f = saved(&a, &ra);
    let key_a = std::fs::read(a.data.join("secret.key")).unwrap();
    let (b, rb) = fresh("rt-b");
    let id_b = crate::engine::my_id(&b);
    let r = restore(&b, f.to_str().unwrap(), PASS, false).unwrap();
    assert_eq!(r["pairingsKept"], false);
    assert_eq!(r["from"]["forge"], env!("CARGO_PKG_VERSION"));
    let b = restart(b);
    // Everything from A, nothing left of B, and the values open with A's key.
    assert!(b.store.project("shop").is_some() && b.store.project("other").is_none());
    assert_eq!(value(&b, "project:shop", "API_KEY").as_deref(), Some(CANARY));
    assert_eq!(b.store.setting("editor"), Some(json!("helix")));
    assert_eq!(std::fs::read(b.data.join("secret.key")).unwrap(), key_a);
    assert_eq!(std::fs::read(b.data.join("authenticator.key")).unwrap(), vec![7u8; 32]);
    // Pairings stay with the computer they were made on.
    let peers: i64 = b.store.with(|c| c.query_row("SELECT COUNT(*) FROM remote_devices", [], |r| r.get(0))).unwrap();
    assert_eq!(peers, 0);
    assert_ne!(crate::engine::my_id(&b), crate::engine::my_id(&a), "not the old computer's identity");
    let result = swap::last_result(&b.data).unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(result["from"]["forge"], env!("CARGO_PKG_VERSION"));
    let _ = id_b;
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn restoring_on_the_same_forge_keeps_its_pairings() {
    let (a, ra) = seeded("same");
    let f = saved(&a, &ra);
    a.vault.set("project:shop", "dev", "API_KEY", "changed-after-the-backup").unwrap();
    let id = crate::engine::my_id(&a);
    assert_eq!(restore(&a, f.to_str().unwrap(), PASS, false).unwrap()["pairingsKept"], true);
    let a = restart(a);
    assert_eq!(value(&a, "project:shop", "API_KEY").as_deref(), Some(CANARY));
    assert_eq!(crate::engine::my_id(&a), id);
    let peers: i64 = a.store.with(|c| c.query_row("SELECT COUNT(*) FROM remote_devices", [], |r| r.get(0))).unwrap();
    assert_eq!(peers, 1);
    let _ = std::fs::remove_dir_all(ra);
}

#[test]
fn undo_puts_back_what_was_there_and_can_itself_be_undone() {
    let (a, ra) = seeded("undo-a");
    let f = saved(&a, &ra);
    let (b, rb) = fresh("undo-b");
    restore(&b, f.to_str().unwrap(), PASS, false).unwrap();
    let b = restart(b);
    assert!(b.store.project("shop").is_some());
    undo(&b, false).unwrap();
    let b = restart(b);
    assert!(b.store.project("other").is_some() && b.store.project("shop").is_none());
    assert_eq!(value(&b, "project:other", "MINE").as_deref(), Some("value-of-the-other-computer"));
    assert_eq!(swap::last_result(&b.data).unwrap()["undo"], true);
    // And back again: an undo left a safety copy of what it replaced.
    undo(&b, false).unwrap();
    let b = restart(b);
    assert_eq!(value(&b, "project:shop", "API_KEY").as_deref(), Some(CANARY));
    assert_eq!(swap::safety_list(&b.data).len(), 2, "kept to two");
    swap::forget_safety(&b.data).unwrap();
    assert!(undo(&b, false).is_err(), "nothing left to go back to");
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn wrong_passphrase_changes_nothing() {
    let (a, ra) = seeded("wrong-a");
    let f = saved(&a, &ra);
    let (b, rb) = fresh("wrong-b");
    let (_, m) = restore(&b, f.to_str().unwrap(), "not the right passphrase", false).unwrap_err();
    assert_eq!(m, format::WRONG);
    nothing_changed(&b);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn a_flipped_byte_anywhere_changes_nothing() {
    let (a, ra) = seeded("flip-a");
    let f = saved(&a, &ra);
    let good = std::fs::read(&f).unwrap();
    let (b, rb) = fresh("flip-b");
    for at in [3, 11, 40, good.len() / 2, good.len() - 1] {
        let mut bad = good.clone();
        bad[at] ^= 1;
        let p = rb.join("bad.forgebackup");
        std::fs::write(&p, &bad).unwrap();
        assert!(restore(&b, p.to_str().unwrap(), PASS, false).is_err(), "byte {at}");
        nothing_changed(&b);
    }
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn a_cut_off_file_changes_nothing() {
    let (a, ra) = seeded("cut-a");
    let f = saved(&a, &ra);
    let good = std::fs::read(&f).unwrap();
    let (b, rb) = fresh("cut-b");
    for keep in [0, 20, 60, good.len() / 2, good.len() - 16] {
        let p = rb.join("cut.forgebackup");
        std::fs::write(&p, &good[..keep]).unwrap();
        assert!(restore(&b, p.to_str().unwrap(), PASS, false).is_err(), "cut to {keep}");
        nothing_changed(&b);
    }
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

/// A backup whose manifest or data claims to be from later on.
fn forged(a: &Engine, root: &Path, forge: &str, migration: Option<&str>) -> PathBuf {
    let work = Scratch::new(&a.data).unwrap();
    let names = swap::snapshot(&a.data, &work.0).unwrap();
    if let Some(m) = migration {
        let c = rusqlite::Connection::open(work.0.join(swap::DB)).unwrap();
        c.execute("INSERT INTO _migrations(name, at) VALUES(?, 1)", [m]).unwrap();
    }
    let mut manifest = manifest_of(a, &work.0, &names).unwrap();
    manifest.forge = forge.into();
    let p = root.join(format!("forged-{forge}.forgebackup"));
    let mut w = std::fs::File::create(&p).unwrap();
    write_archive(&mut w, PASS, &manifest, &work.0).unwrap();
    p
}

#[test]
fn a_backup_from_a_newer_forge_is_refused_with_a_message() {
    let (a, ra) = seeded("newer-a");
    let (b, rb) = fresh("newer-b");
    let by_version = forged(&a, &ra, "99.0.0", None);
    let (_, m) = restore(&b, by_version.to_str().unwrap(), PASS, false).unwrap_err();
    assert!(m.contains("newer") && m.contains("99.0.0"), "{m}");
    nothing_changed(&b);
    // Same version number, but a migration this build has never heard of.
    let by_schema = forged(&a, &ra, env!("CARGO_PKG_VERSION"), Some("ext-from-the-future"));
    let (_, m) = restore(&b, by_schema.to_str().unwrap(), PASS, false).unwrap_err();
    assert!(m.contains("newer"), "{m}");
    nothing_changed(&b);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn a_file_naming_something_else_is_never_written() {
    let (a, ra) = seeded("names-a");
    let (b, rb) = fresh("names-b");
    let work = Scratch::new(&a.data).unwrap();
    let names = swap::snapshot(&a.data, &work.0).unwrap();
    let mut manifest = manifest_of(&a, &work.0, &names).unwrap();
    manifest.files[0].name = "../../escaped".into();
    std::fs::copy(work.0.join(swap::DB), work.0.join("../../escaped")).unwrap();
    let p = ra.join("escape.forgebackup");
    let mut w = std::fs::File::create(&p).unwrap();
    write_archive(&mut w, PASS, &manifest, &work.0).unwrap();
    let _ = std::fs::remove_file(work.0.join("../../escaped"));
    assert!(restore(&b, p.to_str().unwrap(), PASS, false).is_err());
    nothing_changed(&b);
    assert!(!b.data.join("backups/escaped").exists() && !b.data.join("escaped").exists());
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn a_restore_failing_midway_leaves_the_old_data_intact() {
    let (a, ra) = seeded("mid-a");
    let f = saved(&a, &ra);
    let (b, rb) = fresh("mid-b");
    let key_b = std::fs::read(b.data.join("secret.key")).unwrap();
    restore(&b, f.to_str().unwrap(), PASS, false).unwrap();
    // The swap will move the database in, then find the key missing.
    let stage = swap::test_hooks::pending_dir(&b.data).join("stage");
    std::fs::remove_file(stage.join("secret.key")).unwrap();
    let b = restart(b);
    assert!(b.store.project("other").is_some() && b.store.project("shop").is_none(), "the old database is back");
    assert_eq!(std::fs::read(b.data.join("secret.key")).unwrap(), key_b, "the old key is back");
    assert_eq!(value(&b, "project:other", "MINE").as_deref(), Some("value-of-the-other-computer"));
    assert!(!b.data.join("authenticator.key").exists(), "nothing of the backup stays behind");
    let result = swap::last_result(&b.data).unwrap();
    assert_eq!(result["ok"], false);
    assert!(result["error"].as_str().unwrap().contains("secret.key"));
    assert!(!swap::test_hooks::pending_dir(&b.data).exists());
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

/// A restore that goes wrong in the next engine's start: `break_it` damages what was prepared. The existing data must
/// come back byte for byte, the engine must start on it, and a later restore must still work.
fn survives_a_failed_start(tag: &str, break_it: impl FnOnce(&Path)) -> String {
    let (a, ra) = seeded(&format!("{tag}-a"));
    let f = saved(&a, &ra);
    let (b, rb) = fresh(&format!("{tag}-b"));
    restore(&b, f.to_str().unwrap(), PASS, false).unwrap();
    let data = b.data.clone();
    drop(b);
    let db = std::fs::read(data.join("forge.db")).unwrap();
    let key = std::fs::read(data.join("secret.key")).unwrap();
    break_it(&swap::test_hooks::pending_dir(&data));

    let b = Engine::open(data.clone()).expect("the engine still starts");
    assert_eq!(std::fs::read(data.join("forge.db")).unwrap(), db, "the database, byte for byte");
    assert_eq!(std::fs::read(data.join("secret.key")).unwrap(), key, "the key, byte for byte");
    assert!(!data.join("authenticator.key").exists(), "nothing of the backup stayed");
    assert!(b.store.project("other").is_some() && b.store.project("shop").is_none());
    assert_eq!(value(&b, "project:other", "MINE").as_deref(), Some("value-of-the-other-computer"));
    assert!(!swap::test_hooks::pending_dir(&data).exists(), "it won't be tried again");
    let result = swap::last_result(&data).unwrap();
    assert_eq!(result["ok"], false);
    let why = result["error"].as_str().unwrap().to_string();
    // Still a working Forge: it can change its data and take another restore.
    b.vault.set("project:other", "dev", "AFTER", "set-after-the-failure").unwrap();
    assert_eq!(value(&b, "project:other", "AFTER").as_deref(), Some("set-after-the-failure"));
    restore(&b, f.to_str().unwrap(), PASS, false).unwrap();
    let b = restart(b);
    assert_eq!(value(&b, "project:shop", "API_KEY").as_deref(), Some(CANARY));
    assert_eq!(swap::last_result(&data).unwrap()["ok"], true);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
    why
}

#[test]
fn a_restored_database_that_will_not_open_puts_the_old_data_back() {
    let why = survives_a_failed_start("garbage", |p| std::fs::write(p.join("stage").join("forge.db"), vec![0x5au8; 8192]).unwrap());
    assert!(why.contains("doesn't open") || why.contains("damaged"), "{why}");
}

#[test]
fn a_file_missing_from_the_prepared_restore_puts_the_old_data_back() {
    let why = survives_a_failed_start("missing", |p| std::fs::remove_file(p.join("stage").join("secret.key")).unwrap());
    assert!(why.contains("secret.key"), "{why}");
}

#[test]
fn an_unreadable_plan_changes_nothing() {
    let why = survives_a_failed_start("plan", |p| std::fs::write(p.join("plan.json"), b"{ not json").unwrap());
    assert!(why.contains("unreadable"), "{why}");
}

#[test]
fn a_plan_naming_another_file_touches_nothing_outside() {
    let why = survives_a_failed_start("names", |p| {
        std::fs::write(p.join("plan.json"), json!({"files": ["forge.db", "../../escaped"]}).to_string()).unwrap();
    });
    assert!(why.contains("isn't something"), "{why}");
}

#[test]
fn a_start_after_a_power_cut_finishes_the_swap() {
    let (a, ra) = seeded("power-a");
    let f = saved(&a, &ra);
    let (b, rb) = fresh("power-b");
    restore(&b, f.to_str().unwrap(), PASS, false).unwrap();
    let data = b.data.clone();
    drop(b);
    // Cut off after the first old file moved out and before anything came in.
    let p = swap::test_hooks::pending_dir(&data);
    std::fs::create_dir_all(p.join("old")).unwrap();
    std::fs::rename(data.join("forge.db"), p.join("old/forge.db")).unwrap();
    let b = Engine::open(data).unwrap();
    assert!(b.store.project("shop").is_some());
    assert_eq!(value(&b, "project:shop", "API_KEY").as_deref(), Some(CANARY));
    assert_eq!(swap::last_result(&b.data).unwrap()["ok"], true);
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn a_prepared_restore_that_was_never_armed_is_dropped() {
    let (a, ra) = seeded("unarmed-a");
    let f = saved(&a, &ra);
    let (b, rb) = fresh("unarmed-b");
    restore(&b, f.to_str().unwrap(), PASS, false).unwrap();
    // The engine died before it could arm: READY never got written.
    std::fs::remove_file(swap::test_hooks::pending_dir(&b.data).join("READY")).unwrap();
    let b = restart(b);
    assert!(b.store.project("other").is_some() && b.store.project("shop").is_none());
    assert!(!swap::test_hooks::pending_dir(&b.data).exists());
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn no_secret_in_the_files_plain_bytes() {
    let (a, ra) = seeded("plain");
    let f = saved(&a, &ra);
    let bytes = std::fs::read(&f).unwrap();
    let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
    let key = std::fs::read(a.data.join("secret.key")).unwrap();
    assert!(!has(CANARY.as_bytes()));
    assert!(!has(&key), "the vault key");
    assert!(!has(&[7u8; 32]), "the Authenticator key");
    assert!(!has(b"SQLite format 3"), "the database");
    assert!(!has(b"helix") && !has(b"SHOP"), "settings and project names");
    assert!(!has(PASS.as_bytes()), "the passphrase");
    assert!(!has(env!("CARGO_PKG_VERSION").as_bytes()), "not even which Forge wrote it");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let _ = std::fs::remove_dir_all(ra);
}

#[test]
fn saving_leaves_no_copy_behind_and_is_careful_about_where() {
    let (a, ra) = seeded("where");
    let before = ls(&ra);
    let short = save(&a, ra.join("x").to_str().unwrap(), "short", false).unwrap_err();
    assert!(short.contains("at least 12"), "{short}");
    assert_eq!(ls(&ra), before, "nothing written for a refused passphrase");
    for bad in ["", "relative/file.forgebackup", "/no/such/folder/file.forgebackup"] {
        assert!(save(&a, bad, PASS, false).is_err(), "{bad}");
    }
    assert!(save(&a, a.data.join("x.forgebackup").to_str().unwrap(), PASS, false).unwrap_err().contains("outside"));
    assert!(save(&a, ra.to_str().unwrap(), PASS, false).unwrap_err().contains("folder"));
    let f = saved(&a, &ra);
    assert!(save(&a, f.to_str().unwrap(), PASS, false).unwrap_err().contains("already exists"));
    save(&a, f.to_str().unwrap(), PASS, true).unwrap();
    let after = ls(&ra);
    assert_eq!(after.iter().filter(|n| n.contains(".tmp") || n.contains(".work-")).count(), 0, "{after:?}");
    assert_eq!(a.store.setting(LAST).unwrap()["path"].as_str(), f.to_str());
    let _ = std::fs::remove_dir_all(ra);
}

#[test]
fn a_restore_says_what_is_running_and_stops_it_only_when_told() {
    let (a, ra) = seeded("running-a");
    let f = saved(&a, &ra);
    let (b, rb) = fresh("running-b");
    let cmd = if cfg!(windows) { "ping -n 30 127.0.0.1 >NUL" } else { "sleep 30" };
    b.sup.start(crate::supervisor::Spec { project: "other".into(), service: "web".into(), cmd: cmd.into(), cwd: std::env::temp_dir(), env: BTreeMap::new(), port: None, restart_on_crash: false }).unwrap();
    let (code, m) = restore(&b, f.to_str().unwrap(), PASS, false).unwrap_err();
    assert_eq!(code, 409);
    assert!(m.contains("OTHER"), "{m}");
    assert_eq!(status(&b)["running"], json!(["OTHER"]));
    nothing_changed(&b);
    assert!(restore(&b, f.to_str().unwrap(), "a wrong passphrase here", true).is_err());
    assert!(matches!(b.sup.status("other", "web").unwrap().state, crate::supervisor::State::Starting | crate::supervisor::State::Running), "a failed restore stops nothing");
    restore(&b, f.to_str().unwrap(), PASS, true).unwrap();
    assert!(running_projects(&b).is_empty());
    let b = restart(b);
    assert!(b.store.project("shop").is_some());
    let _ = std::fs::remove_dir_all(ra);
    let _ = std::fs::remove_dir_all(rb);
}

#[test]
fn only_the_person_at_this_window_can_reach_it() {
    let (a, ra) = seeded("guard");
    let q = BTreeMap::new();
    let body = json!({"path": "/tmp/x", "passphrase": PASS});
    for (m, path) in [(Method::Get, vec!["api", "backup"]), (Method::Post, vec!["api", "backup", "save"]), (Method::Post, vec!["api", "backup", "restore"]), (Method::Post, vec!["api", "backup", "undo"]), (Method::Delete, vec!["api", "backup", "safety"])] {
        assert!(crate::authority::person_only(&m, &path, &q), "{path:?}");
        assert_eq!(route(&a, &m, &path, &q, &body).unwrap().unwrap_err().0, 403, "{path:?}: not from the window");
    }
    let status = crate::api::as_window(|| route(&a, &Method::Get, &["api", "backup"], &q, &json!({})).unwrap().unwrap());
    assert_eq!(status["minPassphrase"], 12);
    assert!(status["lastBackup"].is_null());
    assert!(route(&a, &Method::Get, &["api", "projects"], &q, &json!({})).is_none(), "leaves other routes alone");
    let names: Vec<String> = crate::mcp::tools().as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    assert!(!names.iter().any(|n| n.contains("backup")), "no MCP tool");
    let _ = std::fs::remove_dir_all(ra);
}
