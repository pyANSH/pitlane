//! Encrypted vault backup (core, PLAN-v5 §0.1 and §11 "Encrypted vault backup to a file"): every value of Forge's
//! own sealed vault in one file locked with a passphrase, to keep somewhere safe or to carry the keys to another
//! computer. Unlike the full backup (`ext::backup`, the whole database), it holds the vault only, and it is read
//! into an existing Forge: values land on the projects with the same id, else the same folder, else the same name.
//!
//!   file   "FORGEVLT" | version u8 | iterations u32 | salt 16 | nonce 12 | ChaCha20-Poly1305(JSON), the header as AAD
//!   key    PBKDF2-HMAC-SHA256(passphrase, salt, iterations)
//!
//!   POST /api/vault/backup  {path, passphrase, overwrite?}   the person at this window only (PersonHere)
//!   POST /api/vault/restore {path, passphrase, overwrite?}   values already set are kept unless overwrite
//!   forge vault backup <file> [--force] | restore <file> [--overwrite]   passphrase typed at a terminal, never an argument
//!
//! No MCP tool: a backup holds every value.

use crate::engine::Engine;
use crate::store::Store;
use crate::vault::{Sealer, Vault};
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use tiny_http::Method;

const MAGIC: &[u8; 8] = b"FORGEVLT";
const VERSION: u8 = 1;
const ITERATIONS: u32 = 600_000;
const HEADER_LEN: usize = 8 + 1 + 4 + 16 + 12;
pub const MIN_PASSPHRASE: usize = 12;

pub const WRONG: &str = "That passphrase doesn't open this vault backup, or the file has been changed.";
pub const NOT_ONE: &str = "That file isn't a Forge vault backup.";

fn derive(pass: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut k = [0u8; 32];
    let n = NonZeroU32::new(iterations.max(1)).unwrap_or(NonZeroU32::MIN);
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, n, salt, pass.as_bytes(), &mut k);
    k
}

/// Seals `plain` with the passphrase: the whole file's bytes.
pub fn seal(plain: &[u8], pass: &str) -> Result<Vec<u8>, String> {
    seal_with(plain, pass, ITERATIONS)
}

fn seal_with(plain: &[u8], pass: &str, iterations: u32) -> Result<Vec<u8>, String> {
    let salt: [u8; 16] = crate::vault::random_bytes();
    let nonce: [u8; 12] = crate::vault::random_bytes();
    let mut out = Vec::with_capacity(HEADER_LEN + plain.len() + 16);
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.extend_from_slice(&iterations.to_be_bytes());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&nonce);
    let key = derive(pass, &salt, iterations);
    let c = ChaCha20Poly1305::new(Key::from_slice(&key));
    let sealed = c.encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad: &out[..HEADER_LEN] }).map_err(|_| "could not seal".to_string())?;
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Opens a file's bytes with the passphrase.
pub fn open(bytes: &[u8], pass: &str) -> Result<Vec<u8>, String> {
    if bytes.len() < HEADER_LEN + 16 || &bytes[..8] != MAGIC {
        return Err(NOT_ONE.into());
    }
    if bytes[8] != VERSION {
        return Err("This vault backup was made by a newer Forge. Update Forge here, then try again.".into());
    }
    let iterations = u32::from_be_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]);
    // A changed header must neither weaken the check nor keep Forge busy for minutes.
    if !(100_000..=20_000_000).contains(&iterations) {
        return Err(WRONG.into());
    }
    let salt = &bytes[13..29];
    let nonce = &bytes[29..41];
    let key = derive(pass, salt, iterations);
    let c = ChaCha20Poly1305::new(Key::from_slice(&key));
    c.decrypt(Nonce::from_slice(nonce), Payload { msg: &bytes[HEADER_LEN..], aad: &bytes[..HEADER_LEN] }).map_err(|_| WRONG.to_string())
}

fn check_passphrase(p: &str) -> Result<(), String> {
    if p.chars().count() < MIN_PASSPHRASE {
        return Err(format!("Use a passphrase of at least {MIN_PASSPHRASE} characters."));
    }
    Ok(())
}

/// The path the person typed (`~/x` works), absolute.
fn resolve(raw: &str) -> Result<PathBuf, String> {
    let t = raw.trim().trim_matches('"');
    if t.is_empty() {
        return Err("Say where the file is.".into());
    }
    let p = crate::platform::native_path(t);
    if !p.is_absolute() {
        return Err("Type the file's full path, for example ~/forge-vault.forgevault".into());
    }
    Ok(p)
}

/// Who a vault owner is, so another Forge can find it: `{kind, name, path}`.
fn owner_info(store: &Store, owner: &str) -> Value {
    if let Some(id) = owner.strip_prefix("project:")
        && let Some(p) = store.project(id)
    {
        return json!({"kind": "project", "name": p.name, "path": p.path});
    }
    if let Some(id) = owner.strip_prefix("group:")
        && let Some(g) = store.groups().into_iter().find(|g| g.id == id)
    {
        return json!({"kind": "group", "name": g.name});
    }
    json!({"kind": "other"})
}

/// Every value of the local vault, opened, as the backup's JSON (in memory only, then sealed).
fn collect(store: &Store, sealer: &Sealer) -> Result<(Value, usize), String> {
    let rows: Vec<(String, String, String, String)> = store
        .with(|c| {
            let mut st = c.prepare("SELECT owner, env, name, sealed FROM vault ORDER BY owner, env, name")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect()
        })
        .map_err(|x| x.to_string())?;
    let mut owners = BTreeMap::new();
    let mut entries = vec![];
    for (owner, env, name, sealed) in rows {
        let Some(value) = sealer.open(&sealed) else { continue };
        owners.entry(owner.clone()).or_insert_with(|| owner_info(store, &owner));
        entries.push(json!({"owner": owner, "env": env, "name": name, "value": value}));
    }
    let n = entries.len();
    Ok((json!({"forge": env!("CARGO_PKG_VERSION"), "createdAt": crate::store::now(), "owners": owners, "entries": entries}), n))
}

/// Writes the vault, sealed with `pass`, to `path` (a new file readable by this user only). Returns how many values.
pub fn export_to(store: &Store, sealer: &Sealer, data: &Path, raw_path: &str, pass: &str, overwrite: bool) -> Result<Value, String> {
    check_passphrase(pass)?;
    let p = resolve(raw_path)?;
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
    let (doc, n) = collect(store, sealer)?;
    let bytes = seal(&serde_json::to_vec(&doc).map_err(|x| x.to_string())?, pass)?;
    let tmp = p.with_extension(format!("tmp-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
    crate::vault::write_private(&tmp, &bytes)?;
    std::fs::rename(&tmp, &p).map_err(|x| {
        let _ = std::fs::remove_file(&tmp);
        format!("Can't write there: {x}")
    })?;
    Ok(json!({"path": p.to_string_lossy(), "values": n}))
}

/// Where a backed-up owner's values go here: the same id, else the project in the same folder, else the only
/// project (or group) with the same name. None: nowhere (skipped).
fn map_owner(store: &Store, owner: &str, info: &Value) -> Option<String> {
    if let Some(id) = owner.strip_prefix("project:") {
        if store.project(id).is_some() {
            return Some(owner.to_string());
        }
        let projects = store.projects();
        if let Some(path) = info["path"].as_str()
            && let Some(p) = projects.iter().find(|p| p.path == path)
        {
            return Some(format!("project:{}", p.id));
        }
        let name = info["name"].as_str()?;
        let same: Vec<_> = projects.iter().filter(|p| p.name == name).collect();
        return (same.len() == 1).then(|| format!("project:{}", same[0].id));
    }
    if let Some(id) = owner.strip_prefix("group:") {
        let groups = store.groups();
        if groups.iter().any(|g| g.id == id) {
            return Some(owner.to_string());
        }
        let name = info["name"].as_str()?;
        let same: Vec<_> = groups.iter().filter(|g| g.name == name).collect();
        return (same.len() == 1).then(|| format!("group:{}", same[0].id));
    }
    // Forge's own owners (`forge`, `shared:...`) are the same everywhere.
    Some(owner.to_string())
}

/// Reads a vault backup into this Forge's vault. Values already set are kept unless `overwrite`. Answers counts and
/// the owners it found no place for (names only).
pub fn import_from(store: &Store, vault: &Vault, raw_path: &str, pass: &str, overwrite: bool) -> Result<Value, String> {
    let p = resolve(raw_path)?;
    let bytes = std::fs::read(&p).map_err(|x| format!("Can't read {}: {x}", p.display()))?;
    let plain = open(&bytes, pass)?;
    let doc: Value = serde_json::from_slice(&plain).map_err(|_| NOT_ONE.to_string())?;
    let owners = doc["owners"].as_object().cloned().unwrap_or_default();
    let (mut imported, mut kept) = (0usize, 0usize);
    let mut skipped: Vec<String> = vec![];
    let mut place: BTreeMap<String, Option<String>> = BTreeMap::new();
    for x in doc["entries"].as_array().into_iter().flatten() {
        let (Some(owner), Some(env), Some(name), Some(value)) = (x["owner"].as_str(), x["env"].as_str(), x["name"].as_str(), x["value"].as_str()) else { continue };
        let to = place.entry(owner.to_string()).or_insert_with(|| map_owner(store, owner, owners.get(owner).unwrap_or(&Value::Null))).clone();
        let Some(to) = to else {
            let who = owners.get(owner).and_then(|i| i["name"].as_str()).unwrap_or(owner).to_string();
            if !skipped.contains(&who) {
                skipped.push(who);
            }
            continue;
        };
        if !overwrite && store.vault_names(&to, env).iter().any(|(n, _)| n == name) {
            kept += 1;
            continue;
        }
        vault.set(&to, env, name, value)?;
        imported += 1;
    }
    Ok(json!({"imported": imported, "kept": kept, "skipped": skipped}))
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], b: &Value) -> crate::ext::Routed {
    let s = |k: &str| b.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let overwrite = b.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false);
    // Checked again here: only the person at this computer's window (`authority::route_class` says PersonHere).
    if matches!(seg, ["api", "vault", "backup" | "restore"]) && !crate::authority::is_person_here() {
        return Some(Err((403, "Only the person at this computer's Forge window backs up or restores the vault.".into())));
    }
    Some(match (m, seg) {
        (Method::Post, ["api", "vault", "backup"]) => {
            let r = export_to(&e.store, e.vault.sealer(), &e.data, s("path"), s("passphrase"), overwrite).map_err(|x| (400, x));
            if let Ok(v) = &r {
                e.store.add_event("vault.backup", None, None, &format!("Vault backed up ({} values) to {}", v["values"], v["path"].as_str().unwrap_or("")));
            }
            r
        }
        (Method::Post, ["api", "vault", "restore"]) => {
            let r = import_from(&e.store, &e.vault, s("path"), s("passphrase"), overwrite).map_err(|x| (400, x));
            if let Ok(v) = &r {
                e.store.add_event("vault.restore", None, None, &format!("Vault backup read: {} values in, {} kept", v["imported"], v["kept"]));
                e.bump();
            }
            r
        }
        _ => return None,
    })
}

// CLI -------------------------------------------------------------------------------------------------------------------

/// Reads a line from the terminal without showing it. None when there is no terminal (an agent's shell).
fn read_hidden(prompt: &str) -> Option<String> {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return None;
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    #[cfg(unix)]
    let restore = {
        // SAFETY: tcgetattr/tcsetattr on our own stdin with a zeroed struct they fill in.
        unsafe {
            let mut old: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut old) == 0 {
                let mut quiet = old;
                quiet.c_lflag &= !libc::ECHO;
                libc::tcsetattr(0, libc::TCSANOW, &quiet);
                Some(old)
            } else {
                None
            }
        }
    };
    #[cfg(windows)]
    let restore = {
        use windows_sys::Win32::System::Console::{ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode};
        // SAFETY: console mode of our own stdin handle.
        unsafe {
            let h = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode = 0u32;
            if GetConsoleMode(h, &mut mode) != 0 {
                SetConsoleMode(h, mode & !ENABLE_ECHO_INPUT);
                Some(mode)
            } else {
                None
            }
        }
    };
    let mut line = String::new();
    let r = std::io::stdin().lock().read_line(&mut line);
    #[cfg(unix)]
    if let Some(old) = restore {
        // SAFETY: as above, back to how it was.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &old);
        }
    }
    #[cfg(windows)]
    if let Some(mode) = restore {
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, SetConsoleMode};
        // SAFETY: as above, back to how it was.
        unsafe {
            SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), mode);
        }
    }
    eprintln!();
    r.ok()?;
    Some(line.trim_end_matches(['\r', '\n']).to_string())
}

/// `forge vault backup <file> [--force]` and `forge vault restore <file> [--overwrite]`: on this computer's data
/// folder directly, the passphrase typed at the terminal (never an argument, so it is in no shell history and no
/// agent can pass one).
pub fn cli(rest: &[&str]) -> i32 {
    let flag = |f: &str| rest.contains(&f);
    let file = rest.iter().skip(1).find(|x| !x.starts_with("--")).copied();
    let (verb, Some(file)) = (rest.first().copied().unwrap_or(""), file) else {
        eprintln!("usage: forge vault backup <file> [--force] | forge vault restore <file> [--overwrite]");
        return 2;
    };
    let abs = std::path::Path::new(file);
    let abs = if abs.is_absolute() || file.starts_with("~/") { file.to_string() } else { std::env::current_dir().map(|d| d.join(file).to_string_lossy().into_owned()).unwrap_or(file.to_string()) };
    let data = crate::platform::data_dir();
    let open_store = || -> Result<(Store, Sealer), String> {
        let store = Store::open(&data.join("forge.db"))?;
        let sealer = Sealer::load_with(&data, store.has_sealed_rows())?;
        Ok((store, sealer))
    };
    let r = match verb {
        "backup" => {
            let Some(p1) = read_hidden("Passphrase for the backup (at least 12 characters): ") else {
                eprintln!("forge: type the passphrase at a terminal (it is never an argument)");
                return 1;
            };
            let Some(p2) = read_hidden("Again: ") else { return 1 };
            if p1 != p2 {
                eprintln!("forge: the two passphrases differ");
                return 1;
            }
            open_store().and_then(|(st, se)| export_to(&st, &se, &data, &abs, &p1, flag("--force"))).map(|v| format!("{} values written to {} (keep the passphrase: without it the file can't be opened)", v["values"], v["path"].as_str().unwrap_or("")))
        }
        "restore" => {
            let Some(p) = read_hidden("Passphrase of the backup: ") else {
                eprintln!("forge: type the passphrase at a terminal (it is never an argument)");
                return 1;
            };
            open_store().and_then(|(st, se)| {
                let v = Vault::new(st.clone(), se);
                import_from(&st, &v, &abs, &p, flag("--overwrite"))
            })
            .map(|v| {
                let skipped: Vec<&str> = v["skipped"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
                format!(
                    "{} values read in, {} already set and kept{}{}",
                    v["imported"],
                    v["kept"],
                    if v["kept"].as_u64().unwrap_or(0) > 0 { " (--overwrite replaces them)" } else { "" },
                    if skipped.is_empty() { String::new() } else { format!("; no project here for: {}", skipped.join(", ")) }
                )
            })
        }
        _ => {
            eprintln!("usage: forge vault backup <file> [--force] | forge vault restore <file> [--overwrite]");
            return 2;
        }
    };
    match r {
        Ok(m) => {
            println!("{m}");
            0
        }
        Err(m) => {
            eprintln!("forge: {m}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(tag: &str) -> (Engine, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-vb-{tag}-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        std::fs::create_dir_all(tmp.join("app")).unwrap();
        std::fs::create_dir_all(tmp.join("out")).unwrap();
        (Engine::open(tmp.join("d")).unwrap(), tmp)
    }

    #[test]
    fn seal_and_open() {
        let b = seal_with(b"hello", "a long passphrase", 100_000).unwrap();
        assert_eq!(open(&b, "a long passphrase").unwrap(), b"hello");
        assert_eq!(open(&b, "another passphrase").unwrap_err(), WRONG);
        let mut changed = b.clone();
        let last = changed.len() - 1;
        changed[last] ^= 1;
        assert_eq!(open(&changed, "a long passphrase").unwrap_err(), WRONG);
        let mut header = b.clone();
        header[20] ^= 1;
        assert_eq!(open(&header, "a long passphrase").unwrap_err(), WRONG, "the header is sealed with it");
        assert_eq!(open(b"not a vault", "x").unwrap_err(), NOT_ONE);
    }

    #[test]
    fn a_backup_carries_values_to_another_forge_by_folder() {
        let (a, tmp) = engine("a");
        let pa = a.add_project(&tmp.join("app").to_string_lossy()).unwrap();
        a.vault.set(&format!("project:{}", pa.id), "dev", "API_KEY", "value-one-123456").unwrap();
        a.vault.set(&format!("project:{}", pa.id), "prod", "API_KEY", "value-two-654321").unwrap();
        let file = tmp.join("out").join("vault.forgevault");
        let f = file.to_string_lossy().into_owned();
        assert!(export_to(&a.store, a.vault.sealer(), &a.data, &f, "short", false).unwrap_err().contains("at least 12"));
        assert!(export_to(&a.store, a.vault.sealer(), &a.data, &a.data.join("x").to_string_lossy(), "a long passphrase", false).unwrap_err().contains("outside"));
        let v = export_to(&a.store, a.vault.sealer(), &a.data, &f, "a long passphrase", false).unwrap();
        assert_eq!(v["values"], 2);
        let raw = std::fs::read(&file).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("value-one"), "sealed");
        assert!(export_to(&a.store, a.vault.sealer(), &a.data, &f, "a long passphrase", false).unwrap_err().contains("already exists"));

        // Another Forge: the same folder is another project id.
        let b = Engine::open(tmp.join("d2")).unwrap();
        let pb = b.add_project(&tmp.join("app").to_string_lossy()).unwrap();
        b.store.with(|c| c.execute("UPDATE projects SET id='other-id' WHERE id=?", [&pb.id])).unwrap();
        b.vault.set("project:other-id", "dev", "API_KEY", "already-here-000").unwrap();
        assert_eq!(import_from(&b.store, &b.vault, &f, "wrong passphrase!", false).unwrap_err(), WRONG);
        let r = import_from(&b.store, &b.vault, &f, "a long passphrase", false).unwrap();
        assert_eq!((r["imported"].as_u64(), r["kept"].as_u64()), (Some(1), Some(1)), "{r}");
        assert_eq!(b.vault.values("project:other-id", "dev").unwrap()["API_KEY"], "already-here-000");
        assert_eq!(b.vault.values("project:other-id", "prod").unwrap()["API_KEY"], "value-two-654321");
        let r = import_from(&b.store, &b.vault, &f, "a long passphrase", true).unwrap();
        assert_eq!(r["imported"], 2);
        assert_eq!(b.vault.values("project:other-id", "dev").unwrap()["API_KEY"], "value-one-123456");
        assert!(!r.to_string().contains("value-"), "answers carry no values");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn only_the_person_here_reaches_the_routes() {
        let (e, tmp) = engine("route");
        let r = route(&e, &Method::Post, &["api", "vault", "backup"], &json!({"path": "/tmp/x", "passphrase": "a long passphrase"})).unwrap();
        assert_eq!(r.unwrap_err().0, 403);
        let _ = std::fs::remove_dir_all(tmp);
    }
}
