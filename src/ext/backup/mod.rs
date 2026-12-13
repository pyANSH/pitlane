//! Encrypted backup and restore: everything Forge knows on this computer in one file, for here or a new computer.
//!
//!   GET    /api/backup               {lastBackup, running, safety, lastRestore, minPassphrase}
//!   POST   /api/backup/save          {path, passphrase, overwrite?}
//!   POST   /api/backup/restore       {path, passphrase, stopRunning?}  the engine restarts to finish
//!   POST   /api/backup/undo          {stopRunning?}                    back to the safety copy
//!   DELETE /api/backup/safety        forgets the safety copies
//!
//! In the file: a snapshot of the database (sealed values, settings, projects, Authenticator entries) and the key
//! files that open them. The whole API is the person's, from the window (`authority::route_class` and the check in
//! `route`): a backup holds every key, so no agent gets near it.
//! There is no MCP tool and no command-line verb, on purpose.

pub mod format;
pub mod swap;

use super::Routed;
use crate::engine::Engine;
use format::{Open, Seal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use swap::Scratch;
use tiny_http::Method;

pub use swap::apply_pending;

/// The last backup made here: when and where. A path is not a secret; the file is what matters.
const LAST: &str = "backup.last";
const MAX_MANIFEST: u32 = 1 << 20;

/// First thing inside the encrypted stream.
#[derive(Serialize, Deserialize, Debug, Clone)]
struct Manifest {
    /// The Forge that wrote it. A newer one than this is refused: its data may mean things this one doesn't know.
    forge: String,
    created_at: i64,
    /// Which computer it came from, in words (shown after a restore).
    host: String,
    /// That Forge's pairing id: pairings only move with a restore onto the same Forge.
    device: String,
    files: Vec<Entry>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct Entry {
    name: String,
    size: u64,
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn check_passphrase(p: &str) -> Result<(), String> {
    if p.chars().count() < format::MIN_PASSPHRASE {
        return Err(format!("Use a passphrase of at least {} characters.", format::MIN_PASSPHRASE));
    }
    Ok(())
}

/// `C:\Users\me\x` from a window on Windows, when this engine runs inside WSL.
fn from_windows_path(p: &str) -> Option<PathBuf> {
    let b = p.as_bytes();
    if !crate::platform::in_wsl() || b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || !matches!(b[2], b'\\' | b'/') {
        return None;
    }
    Some(PathBuf::from(format!("/mnt/{}/{}", (b[0] as char).to_ascii_lowercase(), p[3..].replace('\\', "/"))))
}

/// The path the person typed, as this engine must open it.
fn resolve(raw: &str) -> Result<PathBuf, String> {
    let t = raw.trim().trim_matches('"');
    if t.is_empty() {
        return Err("Say where the backup file is.".into());
    }
    let p = from_windows_path(t).unwrap_or_else(|| crate::platform::native_path(t));
    if !p.is_absolute() {
        return Err("Type the file's full path, for example ~/forge.forgebackup".into());
    }
    Ok(p)
}

/// The file, its folder checked. The file goes outside Forge's own folder: a backup kept with the data is lost with it.
fn destination(data: &Path, raw: &str, overwrite: bool) -> Result<PathBuf, String> {
    let p = resolve(raw)?;
    let parent = p.parent().filter(|x| !x.as_os_str().is_empty()).ok_or("Type the file's full path.")?;
    let real = parent.canonicalize().map_err(|_| format!("The folder {} doesn't exist.", parent.display()))?;
    if data.canonicalize().is_ok_and(|d| real.starts_with(&d)) {
        return Err("Pick a place outside Forge's own data folder: a backup kept with the data is lost with it.".into());
    }
    if p.is_dir() {
        return Err(format!("{} is a folder. Add a file name.", p.display()));
    }
    if p.exists() && !overwrite {
        return Err(format!("{} already exists.", p.display()));
    }
    p.file_name().ok_or("Type a file name.")?;
    Ok(p)
}

/// A new file nobody else can open, where the OS has that (under a Windows profile it inherits the user-only ACL).
fn create_private(p: &Path) -> Result<std::fs::File, String> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(p).map_err(|x| format!("Can't write there: {x}"))
}

/// Seals `files` (in `from`) behind `manifest` into `to`.
fn write_archive(to: &mut impl Write, passphrase: &str, manifest: &Manifest, from: &Path) -> Result<(), String> {
    let mut seal = Seal::new(to, passphrase)?;
    let m = serde_json::to_vec(manifest).map_err(text)?;
    seal.write_all(&(m.len() as u32).to_be_bytes()).map_err(text)?;
    seal.write_all(&m).map_err(text)?;
    for f in &manifest.files {
        let mut src = std::fs::File::open(from.join(&f.name)).map_err(|x| format!("{}: {x}", f.name))?;
        std::io::copy(&mut src, &mut seal).map_err(text)?;
    }
    seal.finish().map_err(text)?;
    Ok(())
}

fn manifest_of(e: &Engine, from: &Path, names: &[String]) -> Result<Manifest, String> {
    let mut files = vec![];
    for n in names {
        files.push(Entry { name: n.clone(), size: std::fs::metadata(from.join(n)).map_err(text)?.len() });
    }
    Ok(Manifest { forge: env!("CARGO_PKG_VERSION").into(), created_at: crate::store::now(), host: crate::engine::my_name(e), device: crate::engine::my_id(e), files })
}

fn read_manifest(open: &mut impl Read) -> Result<Manifest, String> {
    let mut n = [0u8; 4];
    open.read_exact(&mut n).map_err(text)?;
    let n = u32::from_be_bytes(n);
    if n > MAX_MANIFEST {
        return Err(format::DAMAGED.into());
    }
    let mut b = vec![0u8; n as usize];
    open.read_exact(&mut b).map_err(text)?;
    serde_json::from_slice(&b).map_err(|_| format::DAMAGED.to_string())
}

/// Makes the file. Written beside its final name, read back in full, and only then given that name: what appears
/// at the path the person picked is a backup known to open.
pub fn save(e: &Engine, raw: &str, passphrase: &str, overwrite: bool) -> Result<Value, String> {
    check_passphrase(passphrase)?;
    let dest = destination(&e.data, raw, overwrite)?;
    let work = Scratch::new(&e.data)?;
    let names = swap::snapshot(&e.data, &work.0)?;
    let manifest = manifest_of(e, &work.0, &names)?;
    let tmp = dest.with_file_name(format!(".{}.{}.tmp", dest.file_name().unwrap_or_default().to_string_lossy(), crate::vault::hex(&crate::vault::random_bytes::<4>())));
    let written = (|| -> Result<(), String> {
        let file = create_private(&tmp)?;
        let mut w = BufWriter::new(file);
        write_archive(&mut w, passphrase, &manifest, &work.0)?;
        let file = w.into_inner().map_err(|x| text(x.error()))?;
        file.sync_all().map_err(text)?;
        drop(file);
        verify(&tmp, passphrase)?;
        std::fs::rename(&tmp, &dest).map_err(text)
    })();
    if let Err(m) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(m);
    }
    let shown = dest.to_string_lossy().into_owned();
    let at = manifest.created_at;
    let _ = e.store.set_setting(LAST, &json!({"at": at, "path": shown}));
    e.store.add_event("forge.backup", None, None, "Backup saved");
    e.bump();
    Ok(json!({"ok": true, "path": shown, "at": at, "size": std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)}))
}

/// Reads the whole file with the passphrase: every frame opens, and it holds what its manifest says.
fn verify(path: &Path, passphrase: &str) -> Result<(), String> {
    let f = std::fs::File::open(path).map_err(text)?;
    let mut open = Open::new(BufReader::new(f), passphrase)?;
    let m = read_manifest(&mut open)?;
    let want: u64 = m.files.iter().map(|x| x.size).sum();
    let got = std::io::copy(&mut open, &mut std::io::sink()).map_err(text)?;
    if got != want {
        return Err(format::DAMAGED.into());
    }
    Ok(())
}

/// A backup, decrypted and checked, in a private folder: what a restore would put in place.
struct Prepared {
    work: Scratch,
    names: Vec<String>,
    manifest: Manifest,
}

/// Decrypts and checks the file, changing nothing of the live data.
fn unpack(e: &Engine, raw: &str, passphrase: &str) -> Result<Prepared, String> {
    let path = resolve(raw)?;
    let f = std::fs::File::open(&path).map_err(|_| format!("Can't open {}.", path.display()))?;
    let mut open = Open::new(BufReader::new(f), passphrase)?;
    let manifest = read_manifest(&mut open)?;
    if crate::update::manifest::newer(&manifest.forge, env!("CARGO_PKG_VERSION")) {
        return Err(format!("This backup was made by Forge {}, newer than this Forge ({}). Update Forge here first.", manifest.forge, env!("CARGO_PKG_VERSION")));
    }
    let work = Scratch::new(&e.data)?;
    let mut names = vec![];
    for x in &manifest.files {
        // A name in a backup never becomes a path of its own choosing.
        if x.name != swap::DB && !swap::KEYS.contains(&x.name.as_str()) {
            return Err(format::DAMAGED.into());
        }
        let mut out = create_private(&work.0.join(&x.name))?;
        let got = std::io::copy(&mut (&mut open).take(x.size), &mut out).map_err(text)?;
        if got != x.size {
            return Err(format::DAMAGED.into());
        }
        out.sync_all().map_err(text)?;
        names.push(x.name.clone());
    }
    // One more read: this is what checks the last frame, which says the file ended where it should.
    let mut end = [0u8; 1];
    if open.read(&mut end).map_err(text)? != 0 {
        return Err(format::DAMAGED.into());
    }
    if !names.iter().any(|n| n == swap::DB) || !names.iter().any(|n| n == "secret.key") {
        return Err(format::DAMAGED.into());
    }
    Ok(Prepared { work, names, manifest })
}

/// Would this data open in this Forge? Runs the same migrations the next start would, on the copy: a restore must
/// never swap in a database that then stops the engine from starting.
fn check_stage(dir: &Path, forget_pairings: bool) -> Result<(), String> {
    const NEWER_DATA: &str = "This backup holds data from a newer Forge. Update Forge on this computer, then try again.";
    let db = dir.join(swap::DB);
    {
        let c = rusqlite::Connection::open(&db).map_err(|_| format::DAMAGED.to_string())?;
        let ok: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0)).map_err(|_| format::DAMAGED.to_string())?;
        if ok != "ok" {
            return Err(format::DAMAGED.into());
        }
        let known: Vec<String> = crate::store::migrations().into_iter().map(|m| m.0).collect();
        let mut st = c.prepare("SELECT name FROM _migrations").map_err(|_| format::DAMAGED.to_string())?;
        let done: Vec<String> = st.query_map([], |r| r.get(0)).and_then(|x| x.collect()).map_err(|_| format::DAMAGED.to_string())?;
        if done.iter().any(|m| !known.contains(m)) {
            return Err(NEWER_DATA.into());
        }
    }
    let store = crate::store::Store::open(&db)?;
    // L10: a missing key with sealed rows stops here, it never makes a new key.
    let sealer = crate::vault::Sealer::load_with(dir, store.has_sealed_rows())?;
    // The key really opens what the database holds (a mismatch here would otherwise only show up later, as lost values).
    let sample: Option<String> = store.with(|c| c.query_row("SELECT sealed FROM vault LIMIT 1", [], |r| r.get(0)).map(Some).or_else(|x| if matches!(x, rusqlite::Error::QueryReturnedNoRows) { Ok(None) } else { Err(x) }))?;
    if sample.is_some_and(|s| sealer.open(&s).is_none()) {
        return Err(format::DAMAGED.into());
    }
    if forget_pairings {
        // Pairings are pinned to the computer they were made on (its Tailscale node) and a second computer claiming
        // the same id would fight the first; a new computer pairs again. The next start makes itself a new id.
        store.with(|c| c.execute_batch("DELETE FROM remote_devices; DELETE FROM settings WHERE key LIKE 'remote.%' OR key IN ('alerts.book', 'phone.shell');"))?;
    }
    // One plain file: the swap moves exactly the files it lists.
    store.with(|c| c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); PRAGMA journal_mode=DELETE;"))?;
    Ok(())
}

/// Projects with something running right now (the things a restore stops).
fn running_projects(e: &Engine) -> Vec<String> {
    use crate::supervisor::State;
    let known = e.store.projects();
    let mut out = vec![];
    for s in e.sup.all() {
        if matches!(s.state, State::Stopped | State::Stopping) {
            continue;
        }
        if let Some(p) = known.iter().find(|p| p.id == s.project)
            && !out.contains(&p.name)
        {
            out.push(p.name.clone());
        }
    }
    out
}

fn refuse_if_running(e: &Engine, stop: bool) -> Result<(), (u16, String)> {
    let running = running_projects(e);
    if !running.is_empty() && !stop {
        return Err((409, format!("Still running: {}. A restore stops them.", running.join(", "))));
    }
    Ok(())
}

/// Hand over to the next engine: everything stops, the swap is armed, this process ends. The window starts a new
/// engine as soon as this one is gone (it does the same after any engine exit).
fn finish(e: &Engine) {
    #[cfg(test)]
    {
        let _ = swap::arm(&e.data);
    }
    #[cfg(not(test))]
    {
        let e2 = e.clone();
        std::thread::spawn(move || {
            // Let the answer reach the window first.
            std::thread::sleep(std::time::Duration::from_millis(300));
            e2.shutdown();
            if let Err(m) = swap::arm(&e2.data) {
                swap::record_failure(&e2.data, &m);
            }
            std::process::exit(0);
        });
    }
}

fn summary(m: &Manifest) -> Value {
    json!({"forge": m.forge, "host": m.host, "createdAt": m.created_at})
}

/// Restores `raw`, safety copy first. Everything that can fail happens before the first live file is touched; what
/// is left runs in the next engine's start and undoes itself if it fails.
pub fn restore(e: &Engine, raw: &str, passphrase: &str, stop: bool) -> Result<Value, (u16, String)> {
    refuse_if_running(e, stop)?;
    let bad = |m: String| (400u16, m);
    let p = unpack(e, raw, passphrase).map_err(bad)?;
    let forget = p.manifest.device != crate::engine::my_id(e);
    check_stage(&p.work.0, forget).map_err(bad)?;
    if stop {
        e.sup.stop_all();
    }
    swap::safety_copy(&e.data).map_err(|m| (500, format!("Couldn't make the safety copy, so nothing was changed: {m}")))?;
    let from = summary(&p.manifest);
    swap::prepare(&e.data, p.work, &p.names, &from, false).map_err(|m| (500, m))?;
    e.store.add_event("forge.restore", None, None, "Restoring from a backup: Forge is restarting");
    finish(e);
    Ok(json!({"ok": true, "from": from, "restarting": true, "pairingsKept": !forget}))
}

/// Back to the newest safety copy. What is here now becomes a safety copy too, so an undo can be undone.
pub fn undo(e: &Engine, stop: bool) -> Result<Value, (u16, String)> {
    refuse_if_running(e, stop)?;
    let (at, dir) = swap::safety_list(&e.data).into_iter().next().ok_or((404u16, "There is no safety copy to go back to.".to_string()))?;
    let work = Scratch::new(&e.data).map_err(|m| (500, m))?;
    let mut names = vec![];
    for n in std::iter::once(swap::DB).chain(swap::KEYS.iter().copied()) {
        if dir.join(n).is_file() {
            std::fs::copy(dir.join(n), work.0.join(n)).map_err(|x| (500, x.to_string()))?;
            names.push(n.to_string());
        }
    }
    check_stage(&work.0, false).map_err(|m| (400, m))?;
    if stop {
        e.sup.stop_all();
    }
    swap::safety_copy(&e.data).map_err(|m| (500, format!("Couldn't make the safety copy, so nothing was changed: {m}")))?;
    let from = json!({"forge": env!("CARGO_PKG_VERSION"), "host": crate::engine::my_name(e), "createdAt": at});
    swap::prepare(&e.data, work, &names, &from, true).map_err(|m| (500, m))?;
    e.store.add_event("forge.restore", None, None, "Going back to the safety copy: Forge is restarting");
    finish(e);
    Ok(json!({"ok": true, "from": from, "restarting": true}))
}

fn status(e: &Engine) -> Value {
    json!({
        "lastBackup": e.store.setting(LAST),
        "running": running_projects(e),
        "safety": swap::safety_list(&e.data).first().map(|x| x.0),
        "lastRestore": swap::last_result(&e.data),
        "minPassphrase": format::MIN_PASSPHRASE,
    })
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, b: &Value) -> Routed {
    use Method::*;
    if !matches!(seg, ["api", "backup", ..]) {
        return None;
    }
    // api.rs already refuses these without the window's key; this also covers anything that reaches `route` directly.
    if !crate::api::is_window_request() {
        return Some(Err((403, "Only the person can do this, from the Forge window.".into())));
    }
    let s = |k: &str| b.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let flag = |k: &str| b.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let bad = |m: String| (400u16, m);
    Some(match (m, seg) {
        (Get, ["api", "backup"]) => Ok(status(e)),
        (Post, ["api", "backup", "save"]) => save(e, s("path"), s("passphrase"), flag("overwrite")).map_err(bad),
        (Post, ["api", "backup", "restore"]) => restore(e, s("path"), s("passphrase"), flag("stopRunning")),
        (Post, ["api", "backup", "undo"]) => undo(e, flag("stopRunning")),
        (Delete, ["api", "backup", "safety"]) => swap::forget_safety(&e.data).map(|_| {
            swap::clear_result(&e.data);
            json!({"ok": true})
        }).map_err(bad),
        _ => Err((404, "not found".into())),
    })
}

#[cfg(test)]
mod tests;
