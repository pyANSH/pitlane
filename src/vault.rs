//! Env values: Forge's own vault, the only place they are kept. Values sealed with ChaCha20-Poly1305 in Forge's
//! SQLite file, key in `<data>/secret.key` (0600).
//!
//! Agents (MCP) only ever get names and lengths; values leave this module only to start a process.

use crate::store::Store;
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS random source");
    b
}

#[cfg(test)]
pub fn random_hex(n: usize) -> String {
    let b: [u8; 32] = random_bytes();
    hex(&b[..n.min(32)])
}

/// URL-safe password (letters and digits only, so it never needs escaping in a connection string).
pub fn password(len: usize) -> String {
    const A: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let b: [u8; 64] = random_bytes();
    b[..len.min(64)].iter().map(|x| A[*x as usize % A.len()] as char).collect()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Compares two secrets in time that doesn't depend on where they differ.
pub fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

#[derive(Clone)]
pub struct Sealer {
    cipher: Arc<ChaCha20Poly1305>,
    /// HMAC key for env file fingerprints, derived from secret.key (a plain hash of a small file could be guessed).
    fp_key: Arc<[u8; 32]>,
}

impl Sealer {
    /// Loads `<dir>/secret.key`, creating it (owner-only) on first run (a folder with no sealed values).
    #[cfg(test)]
    pub fn load(dir: &Path) -> Result<Self, String> {
        Self::load_with(dir, false)
    }

    /// `load`, told whether the store already holds sealed values (a vault row, a sealed setting, an env file
    /// version, a paired computer's secret). R17: a key is made only when the file is missing and nothing is sealed;
    /// with sealed values and no key the engine stops and says what to do, instead of starting under a new key that
    /// nothing can be opened with. Any other read error stops it too, and a key file others can read is closed to them.
    pub fn load_with(dir: &Path, sealed_rows: bool) -> Result<Self, String> {
        let path = dir.join("secret.key");
        let key: Vec<u8> = match std::fs::read(&path) {
            Ok(k) if k.len() == 32 => {
                tighten_key_file(&path);
                k
            }
            Ok(_) => return Err(format!("{} is not a 32-byte key. Restore secret.key from a backup.", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if sealed_rows {
                    return Err(format!(
                        "{} is missing, but Forge already holds sealed values (env values, settings or paired computers) that only it can open. Restore secret.key from a backup into {}; Forge made no new key.",
                        path.display(),
                        dir.display()
                    ));
                }
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                let k: [u8; 32] = random_bytes();
                write_private(&path, &k)?;
                restrict_to_user(&path);
                k.to_vec()
            }
            Err(e) => return Err(format!("{} can't be read ({e}). Fix its permissions or restore it from a backup; Forge made no new key.", path.display())),
        };
        use crate::hash::{Sha256, hmac};
        let fp: [u8; 32] = hmac::<Sha256>(&key, b"forge env file fingerprint").try_into().map_err(|_| "fingerprint key")?;
        Ok(Sealer { cipher: Arc::new(ChaCha20Poly1305::new(Key::from_slice(&key))), fp_key: Arc::new(fp) })
    }

    pub fn seal(&self, plain: &str) -> String {
        self.seal_bytes(plain.as_bytes(), b"")
    }

    pub fn open(&self, sealed: &str) -> Option<String> {
        String::from_utf8(self.open_bytes(sealed, b"")?).ok()
    }

    /// Exact bytes in, `v1:<nonce>:<ciphertext>` out. `aad` binds the blob to where it belongs (an env file's project
    /// and path): opened with another `aad`, it fails. An empty `aad` is what `seal` uses.
    pub fn seal_bytes(&self, plain: &[u8], aad: &[u8]) -> String {
        use chacha20poly1305::aead::Payload;
        let n: [u8; 12] = random_bytes();
        let ct = self.cipher.encrypt(Nonce::from_slice(&n), Payload { msg: plain, aad }).expect("seal");
        format!("v1:{}:{}", hex(&n), hex(&ct))
    }

    pub fn open_bytes(&self, sealed: &str, aad: &[u8]) -> Option<Vec<u8>> {
        use chacha20poly1305::aead::Payload;
        let mut it = sealed.splitn(3, ':');
        if it.next()? != "v1" {
            return None;
        }
        let n = unhex(it.next()?)?;
        let ct = unhex(it.next()?)?;
        if n.len() != 12 {
            return None;
        }
        self.cipher.decrypt(Nonce::from_slice(&n), Payload { msg: &ct, aad }).ok()
    }

    /// "Is this the same file?" without opening anything: a keyed hash (HMAC-SHA256, first 16 bytes, hex).
    pub fn fingerprint(&self, bytes: &[u8]) -> String {
        use crate::hash::{Sha256, hmac};
        hex(&hmac::<Sha256>(&self.fp_key[..], bytes)[..16])
    }
}

/// The `icacls` arguments that leave a file to one Windows user: no inherited rights, full control for `user` (pure).
#[cfg(any(windows, test))]
pub fn icacls_args(path: &Path, user: &str) -> Vec<String> {
    vec![path.to_string_lossy().into_owned(), "/inheritance:r".into(), "/grant:r".into(), format!("{user}:F")]
}

/// Windows: after the key file is created, cut it down to the current user (the profile ACL it inherits can let
/// administrators and backup tools in). Quiet, 10 s at most; a failure is logged and never stops anything: the
/// key's format, place and reading are unchanged. Other systems: nothing (0600 already).
fn restrict_to_user(path: &Path) {
    #[cfg(windows)]
    {
        let Some(user) = std::env::var("USERNAME").ok().filter(|u| !u.trim().is_empty()) else {
            eprintln!("[forge] could not restrict secret.key: no USERNAME");
            return;
        };
        let mut c = std::process::Command::new("icacls");
        c.args(icacls_args(path, &user));
        match crate::supervisor::run_capture(&mut c, std::time::Duration::from_secs(10)) {
            Ok((0, _)) => {}
            Ok((code, out)) => eprintln!("[forge] could not restrict secret.key (icacls {code}): {}", out.trim().lines().last().unwrap_or("")),
            Err(e) => eprintln!("[forge] could not restrict secret.key: {e}"),
        }
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// A key file others can read is closed to them (Unix: 0600). Quiet: a failure changes nothing about the key.
pub fn tighten_key_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(m) = std::fs::metadata(path)
            && m.permissions().mode() & 0o077 != 0
        {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Owner-only file: a new temp file in the same folder (`create_new`, 0600 on Unix, the user only on Windows), then
/// a rename over `path`. A file that was there before keeps no say in the result: its mode, owner and links are not
/// used (a pre-made 0666 file or a hard link is replaced, not written into), and nobody sees a half-written file.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let tmp = dir.join(format!(".{name}.{}.tmp", hex(&random_bytes::<6>())));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let r = (|| -> Result<(), String> {
        let mut f = opts.open(&tmp).map_err(|e| e.to_string())?;
        #[cfg(windows)]
        restrict_to_user(&tmp);
        f.write_all(bytes).map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
        drop(f);
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct NameInfo {
    pub name: String,
    pub length: usize,
}

#[derive(Clone)]
pub struct Vault {
    store: Store,
    sealer: Sealer,
}

/// Where a project's values live: `owner` is `project:<id>` or `group:<id>`, `env` like `dev`/`staging`/`prod`.
impl Vault {
    pub fn new(store: Store, sealer: Sealer) -> Self {
        Vault { store, sealer }
    }

    pub fn sealer(&self) -> &Sealer {
        &self.sealer
    }

    pub fn names(&self, owner: &str, env: &str) -> Result<Vec<NameInfo>, String> {
        Ok(self
            .store
            .vault_names(owner, env)
            .into_iter()
            .map(|(name, s)| NameInfo { length: self.sealer.open(&s).map(|v| v.chars().count()).unwrap_or(0), name })
            .collect())
    }

    /// Values for a process environment. Not exposed over MCP.
    pub fn values(&self, owner: &str, env: &str) -> Result<BTreeMap<String, String>, String> {
        Ok(self
            .store
            .vault_names(owner, env)
            .into_iter()
            .filter_map(|(n, s)| self.sealer.open(&s).map(|v| (n, v)))
            .collect())
    }

    pub fn set(&self, owner: &str, env: &str, name: &str, value: &str) -> Result<(), String> {
        if !valid_name(name) {
            return Err(format!("`{name}` is not a valid env var name"));
        }
        self.store.vault_put(owner, env, name, Some(&self.sealer.seal(value)))
    }

    pub fn remove(&self, owner: &str, env: &str, name: &str) -> Result<(), String> {
        self.store.vault_put(owner, env, name, None)
    }

    pub fn envs(&self, owner: &str) -> Vec<String> {
        let mut e = self.store.vault_envs(owner);
        // Environments created on the Env history tab (envplus), even before they hold a value.
        if let Some(pid) = owner.strip_prefix("project:") {
            let added: Vec<String> = self
                .store
                .with(|c| {
                    let mut st = c.prepare("SELECT slug FROM env_environments WHERE project_id=?")?;
                    st.query_map([pid], |r| r.get(0))?.collect()
                })
                .unwrap_or_default();
            for a in added {
                if !e.contains(&a) {
                    e.push(a);
                }
            }
        }
        for d in ["dev", "staging", "prod"] {
            if !e.iter().any(|x| x == d) {
                e.push(d.into());
            }
        }
        e
    }
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 128
        && n.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Parse `.env` text (KEY=value, `export`, quotes, comments). Used by import and paste.
pub fn parse_dotenv(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let l = l.strip_prefix("export ").unwrap_or(l);
        let Some((k, v)) = l.split_once('=') else { continue };
        let k = k.trim();
        if !valid_name(k) {
            continue;
        }
        let v = v.trim();
        let v = if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2) || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2) {
            let inner = &v[1..v.len() - 1];
            if v.starts_with('"') { inner.replace("\\n", "\n").replace("\\\"", "\"") } else { inner.to_string() }
        } else {
            v.split(" #").next().unwrap_or("").trim().to_string()
        };
        out.push((k.to_string(), v));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icacls_leaves_the_key_to_one_user() {
        assert_eq!(icacls_args(Path::new("C:\\d\\secret.key"), "me"), ["C:\\d\\secret.key", "/inheritance:r", "/grant:r", "me:F"]);
    }

    #[test]
    fn seal_roundtrip_and_local_backend() {
        let dir = std::env::temp_dir().join(format!("forge-vault-{}", random_hex(4)));
        let s = Sealer::load(&dir).unwrap();
        let sealed = s.seal("hunter2");
        assert!(!sealed.contains("hunter2"));
        assert_eq!(s.open(&sealed).as_deref(), Some("hunter2"));
        assert_eq!(Sealer::load(&dir).unwrap().open(&sealed).as_deref(), Some("hunter2"), "key persists");
        let v = Vault::new(Store::memory(), s.clone());
        v.set("project:x", "dev", "DATABASE_URL", "postgres://a").unwrap();
        assert_eq!(v.names("project:x", "dev").unwrap(), vec![NameInfo { name: "DATABASE_URL".into(), length: 12 }]);
        assert!(v.set("project:x", "dev", "1BAD", "x").is_err());
        // Bytes with a binding: exact out, refused under another binding, fingerprints keyed and stable.
        let raw = b"\xef\xbb\xbfA=1\r\n# c\r\nB=\xff".to_vec();
        let b = s.seal_bytes(&raw, b"forge-envfile\0p\0.env");
        assert_eq!(s.open_bytes(&b, b"forge-envfile\0p\0.env"), Some(raw.clone()));
        assert_eq!(s.open_bytes(&b, b"forge-envfile\0p\0api/.env"), None, "another path");
        assert_eq!(s.open_bytes(&b, b""), None);
        assert_eq!(s.fingerprint(&raw), Sealer::load(&dir).unwrap().fingerprint(&raw));
        assert_eq!(s.fingerprint(&raw).len(), 32);
        assert_ne!(s.fingerprint(&raw), s.fingerprint(b"A=1"));
        let other = Sealer::load(&dir.join("other")).unwrap();
        assert_ne!(s.fingerprint(&raw), other.fingerprint(&raw), "keyed");
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn dotenv() {
        let p = parse_dotenv("# c\nexport A=1\nB=\"x y\"\nC='z' \nD=v # note\n bad-key=1");
        assert_eq!(p, vec![("A".into(), "1".into()), ("B".into(), "x y".into()), ("C".into(), "z".into()), ("D".into(), "v".into())]);
    }
}
