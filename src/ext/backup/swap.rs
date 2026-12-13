//! Getting data out of a live Forge and putting a restored copy in place. The swap never happens under a running
//! engine: it is prepared, the engine exits, and the next engine does it before opening anything (`apply_pending`).
//! Every step can be repeated after a power cut, and any failure puts the old files back.
//!
//! All of it lives under `<data>/backups/`, which the agent hook already refuses to open: the safety copies and the
//! prepared restore hold the raw keys, just as the data folder does.

use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const DB: &str = "forge.db";
/// Key files that open what the database holds sealed. `relay.key` is not one: it belongs to this computer's relay.
pub const KEYS: &[&str] = &["secret.key", "authenticator.key"];
/// Everything that gets replaced together. The two SQLite side files only ever move out of the way.
const LIVE: &[&str] = &[DB, "forge.db-wal", "forge.db-shm", "secret.key", "authenticator.key"];

const READY: &str = "READY";
const MOVED: &str = ".moved";
const RESULT: &str = "restore-result.json";
/// How many safety copies stay (the one to undo with, and the state an undo replaced).
const KEEP_SAFETY: usize = 2;

pub fn root(data: &Path) -> PathBuf {
    data.join("backups")
}
fn pending(data: &Path) -> PathBuf {
    root(data).join("restore-pending")
}
fn safety_root(data: &Path) -> PathBuf {
    root(data).join("safety")
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// A folder only its owner can enter, where the OS has that.
pub fn private_dir(p: &Path) -> Result<(), String> {
    std::fs::create_dir_all(p).map_err(text)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)).map_err(text)?;
    }
    Ok(())
}

/// A working folder that disappears with this value, whatever happens in between.
pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(data: &Path) -> Result<Self, String> {
        let p = root(data).join(format!(".work-{}", crate::vault::hex(&crate::vault::random_bytes::<8>())));
        private_dir(&p)?;
        Ok(Scratch(p))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A consistent copy of the database and the key files in `to`: the names of what is there.
/// A second connection and VACUUM INTO, so Forge keeps writing meanwhile and the copy still is one moment in time.
pub fn snapshot(data: &Path, to: &Path) -> Result<Vec<String>, String> {
    private_dir(to)?;
    let c = Connection::open(data.join(DB)).map_err(text)?;
    c.busy_timeout(std::time::Duration::from_secs(30)).map_err(text)?;
    let out = to.join(DB);
    let out_s = out.to_str().ok_or("the data folder's path can't be used")?;
    c.execute("VACUUM INTO ?1", [out_s]).map_err(|x| format!("couldn't copy the database: {x}"))?;
    drop(c);
    restrict(&out)?;
    let mut names = vec![DB.to_string()];
    for k in KEYS {
        if let Ok(bytes) = std::fs::read(data.join(k)) {
            crate::vault::write_private(&to.join(k), &bytes)?;
            names.push((*k).to_string());
        }
    }
    Ok(names)
}

fn restrict(_p: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(_p, std::fs::Permissions::from_mode(0o600)).map_err(text)?;
    }
    Ok(())
}

// safety copies ---------------------------------------------------------------------------------------------------------

/// What's here now, kept in case the restore turns out to be the wrong one.
pub fn safety_copy(data: &Path) -> Result<PathBuf, String> {
    let dir = safety_root(data);
    private_dir(&dir)?;
    let tmp = dir.join(format!(".new-{}", crate::vault::hex(&crate::vault::random_bytes::<8>())));
    snapshot(data, &tmp).inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&tmp);
    })?;
    // Two in the same millisecond would collide; a name is only ever taken by the newest.
    let mut at = crate::store::now();
    while dir.join(at.to_string()).exists() {
        at += 1;
    }
    let to = dir.join(at.to_string());
    std::fs::rename(&tmp, &to).map_err(text)?;
    let all = safety_list(data);
    for (_, old) in all.iter().skip(KEEP_SAFETY) {
        let _ = std::fs::remove_dir_all(old);
    }
    Ok(to)
}

/// The safety copies, newest first.
pub fn safety_list(data: &Path) -> Vec<(i64, PathBuf)> {
    let mut v: Vec<(i64, PathBuf)> = std::fs::read_dir(safety_root(data))
        .map(|rd| rd.flatten().filter_map(|x| x.file_name().to_str().and_then(|n| n.parse::<i64>().ok()).map(|at| (at, x.path()))).collect())
        .unwrap_or_default();
    v.sort_by_key(|x| std::cmp::Reverse(x.0));
    v
}

pub fn forget_safety(data: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(safety_root(data)) {
        Err(x) if x.kind() != std::io::ErrorKind::NotFound => Err(text(x)),
        _ => Ok(()),
    }
}

// the swap --------------------------------------------------------------------------------------------------------------

/// Moves a checked restore (`scratch`, holding `names`) to where the next start finds it. Nothing happens until
/// `arm` too has run: an engine that dies in between leaves the old data, and the leftovers are cleared at start.
pub fn prepare(data: &Path, scratch: Scratch, names: &[String], from: &Value, undo: bool) -> Result<(), String> {
    let p = pending(data);
    if p.exists() {
        std::fs::remove_dir_all(&p).map_err(text)?;
    }
    private_dir(&p)?;
    let plan = json!({"files": names, "from": from, "undo": undo});
    crate::vault::write_private(&p.join("plan.json"), plan.to_string().as_bytes())?;
    std::fs::rename(&scratch.0, p.join("stage")).map_err(text)?;
    // Renamed away: nothing left for the guard to clean up.
    std::mem::forget(scratch);
    Ok(())
}

/// Called last, when nothing is writing any more: from here the next start replaces the data.
pub fn arm(data: &Path) -> Result<(), String> {
    let f = std::fs::File::create(pending(data).join(READY)).map_err(text)?;
    f.sync_all().map_err(text)
}

/// At the very start of an engine, before the database is opened. Does a prepared restore, or clears what an
/// unfinished one left. An error means the old files could not be put back; every other outcome starts normally,
/// and `last_result` tells the window how it went.
pub fn apply_pending(data: &Path) -> Result<(), String> {
    let p = pending(data);
    if let Ok(rd) = std::fs::read_dir(root(data)) {
        for x in rd.flatten().filter(|x| x.file_name().to_string_lossy().starts_with(".work-")) {
            let _ = std::fs::remove_dir_all(x.path());
        }
    }
    if !p.join(READY).is_file() {
        if p.exists() {
            let _ = std::fs::remove_dir_all(&p);
        }
        return Ok(());
    }
    let plan: Value = std::fs::read(p.join("plan.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null);
    let names: Vec<String> = plan["files"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(String::from)).collect();
    let outcome = if names.is_empty() { Err("the prepared restore was unreadable".to_string()) } else { roll_forward(data, &p, &names).and_then(|_| opens(data)) };
    let result = match outcome {
        Ok(()) => json!({"ok": true, "at": crate::store::now(), "from": plan["from"], "undo": plan["undo"]}),
        Err(why) => {
            roll_back(data, &p).map_err(|x| format!("The restore failed ({why}) and the old files could not be put back ({x}). They are in {}.", p.display()))?;
            json!({"ok": false, "at": crate::store::now(), "error": why, "from": plan["from"], "undo": plan["undo"]})
        }
    };
    // Past this point the data is settled: a result that can't be written must not keep the engine from starting.
    let _ = crate::vault::write_private(&root(data).join(RESULT), result.to_string().as_bytes());
    // READY first: if clearing the rest fails, the next start must not run this restore again.
    let _ = std::fs::remove_file(p.join(READY));
    let _ = std::fs::remove_dir_all(&p);
    Ok(())
}

/// Would an engine start on what is in place now? Everything was checked before the swap, but the files have been
/// on disk since then, and this is the last moment the old data can still be put back.
fn opens(data: &Path) -> Result<(), String> {
    let store = crate::store::Store::open(&data.join(DB)).map_err(|x| format!("the restored database doesn't open: {x}"))?;
    // Same rule as the engine's start (L10): a missing key with sealed rows is an error, never a new key.
    crate::vault::Sealer::load_with(data, store.has_sealed_rows()).map_err(|x| format!("the restored key can't be read: {x}"))?;
    let ok: String = store.with(|c| c.query_row("PRAGMA quick_check", [], |r| r.get(0))).map_err(|x| format!("the restored database doesn't open: {x}"))?;
    if ok != "ok" {
        return Err("the restored database is damaged".into());
    }
    Ok(())
}

/// Old files out, new files in. Repeatable: a file already moved is left alone, so a start after a power cut carries on.
fn roll_forward(data: &Path, p: &Path, names: &[String]) -> Result<(), String> {
    let (old, stage) = (p.join("old"), p.join("stage"));
    private_dir(&old)?;
    if !old.join(MOVED).exists() {
        for f in LIVE {
            let (live, kept) = (data.join(f), old.join(f));
            if live.exists() && !kept.exists() {
                std::fs::rename(&live, &kept).map_err(|x| format!("{f}: {x}"))?;
            }
        }
        std::fs::File::create(old.join(MOVED)).map_err(text)?;
    }
    for n in names {
        if !LIVE.contains(&n.as_str()) {
            return Err(format!("{n} isn't something a restore may replace"));
        }
        let (from, to) = (stage.join(n), data.join(n));
        if from.exists() {
            std::fs::rename(&from, &to).map_err(|x| format!("{n}: {x}"))?;
        } else if !to.exists() {
            return Err(format!("{n} is missing from the prepared restore"));
        }
    }
    Ok(())
}

/// Puts the old files back. A live file with no old one to replace it came from the restore, so it goes; that only
/// holds once everything old has been moved out (`MOVED`), since before that a live file is simply not moved yet.
fn roll_back(data: &Path, p: &Path) -> Result<(), String> {
    let old = p.join("old");
    let moved = old.join(MOVED).exists();
    for f in LIVE {
        let (live, kept) = (data.join(f), old.join(f));
        if kept.exists() {
            std::fs::rename(&kept, &live).map_err(|x| format!("{f}: {x}"))?;
        } else if moved && live.exists() {
            std::fs::remove_file(&live).map_err(|x| format!("{f}: {x}"))?;
        }
    }
    Ok(())
}

/// How the last restore went (None: there hasn't been one here).
pub fn last_result(data: &Path) -> Option<Value> {
    std::fs::read(root(data).join(RESULT)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// The restore never got as far as the next start: the window still has to hear why.
#[cfg_attr(test, allow(dead_code))]
pub fn record_failure(data: &Path, why: &str) {
    let v = json!({"ok": false, "at": crate::store::now(), "error": why});
    let _ = crate::vault::write_private(&root(data).join(RESULT), v.to_string().as_bytes());
}

pub fn clear_result(data: &Path) {
    let _ = std::fs::remove_file(root(data).join(RESULT));
}

#[cfg(test)]
pub(super) mod test_hooks {
    use super::*;
    pub fn pending_dir(data: &Path) -> PathBuf {
        pending(data)
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;

    /// L10: a restored database with sealed values and no `secret.key` is an error, never a quietly made new key.
    #[test]
    fn a_restore_without_its_key_never_makes_a_new_one() {
        let dir = std::env::temp_dir().join(format!("forge-l10-{}", crate::vault::hex(&crate::vault::random_bytes::<6>())));
        std::fs::create_dir_all(&dir).unwrap();
        let store = crate::store::Store::open(&dir.join(DB)).unwrap();
        // Sealed data outside the old four tables: a paired computer's secret row.
        store.with(|c| c.execute("INSERT INTO settings(key,value,updated_at) VALUES(?1,?2,1)", rusqlite::params!["remote.lanKey", "\"sealed-blob\""])).unwrap();
        assert!(store.has_sealed_rows());
        drop(store);
        let m = opens(&dir).unwrap_err();
        assert!(m.contains("the restored key can't be read"), "{m}");
        assert!(!dir.join("secret.key").exists(), "no key was made");
        // With nothing sealed, a fresh key is fine (a new install).
        let empty = dir.join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        opens(&empty).unwrap();
        assert!(empty.join("secret.key").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
