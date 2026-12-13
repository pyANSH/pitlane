//! What a signed Forge release says about itself. Shared by the engine (`update.rs`, verifies) and the build machine's
//! tool (`src/bin/forge-release.rs`, signs), so this file uses nothing from the rest of Forge.
//!
//! `forge-update.json` lists every file of a release with its size and SHA-256. `forge-update.sig` is the hex Ed25519
//! signature over those exact bytes. Only the build machine holds the private key; every build has the public key
//! compiled in, so a computer passing a release along can't change it.

use ring::{digest, signature};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

pub const MANIFEST_NAME: &str = "forge-update.json";
pub const SIG_NAME: &str = "forge-update.sig";
/// No single file of a release is anywhere near this.
const MAX_FILE: u64 = 400 * 1024 * 1024;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub os: String,
    pub arch: String,
    /// `setup` (the Windows installer), `window` (Linux app with its window), `engine` (Linux, engine only), `phone`
    /// (Android), `appimage` (Linux AppImage), `deb` (Debian package), `app` (macOS: the zipped Forge.app), `dmg`.
    /// Forge 3.2.x picks its file by (os, arch, role) and ignores every other entry, so a role a 3.2.x reader already
    /// knows must never be given to a file of another shape.
    pub role: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub v: u32,
    pub version: String,
    pub files: Vec<FileEntry>,
}

/// `3.10.0` as numbers. None: not a dotted version.
pub fn parse_version(v: &str) -> Option<Vec<u64>> {
    let parts: Option<Vec<u64>> = v.split('.').map(|p| if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) { None } else { p.parse().ok() }).collect();
    parts.filter(|p| (1..=4).contains(&p.len()))
}

fn compare(a: &[u64], b: &[u64]) -> Ordering {
    (0..a.len().max(b.len())).map(|i| a.get(i).unwrap_or(&0).cmp(b.get(i).unwrap_or(&0))).find(|o| *o != Ordering::Equal).unwrap_or(Ordering::Equal)
}

/// Is `a` a later version than `b`? False when either isn't a version.
pub fn newer(a: &str, b: &str) -> bool {
    matches!((parse_version(a), parse_version(b)), (Some(a), Some(b)) if compare(&a, &b) == Ordering::Greater)
}

/// A plain file name: nothing that could point outside the release's folder.
pub fn safe_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 128 && !n.starts_with('.') && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

/// What a release file is, by its name: `(os, arch, role)`. These are the names `scripts/assemble-release.sh` writes.
/// The tarballs and the Windows zip are left out on purpose: no updater uses them, and every computer would carry them.
#[cfg_attr(not(test), allow(dead_code))]
pub fn describe(name: &str, version: &str) -> Option<(&'static str, &'static str, &'static str)> {
    const ARCHES: [&str; 2] = ["x86_64", "aarch64"];
    let arch = |a: &str| ARCHES.into_iter().find(|x| *x == a);
    if name == format!("forge-{version}-windows-x86_64-setup.exe") {
        return Some(("windows", "x86_64", "setup"));
    }
    if name == format!("forge-{version}-android.apk") {
        return Some(("android", "any", "phone"));
    }
    if let Some(rest) = name.strip_prefix("forge-linux-") {
        return match rest.strip_suffix("-window") {
            Some(a) => arch(a).map(|a| ("linux", a, "window")),
            None => arch(rest).map(|a| ("linux", a, "engine")),
        };
    }
    if let Some(rest) = name.strip_prefix(&format!("forge-{version}-linux-")) {
        return rest.strip_suffix(".AppImage").and_then(arch).map(|a| ("linux", a, "appimage"));
    }
    if let Some(rest) = name.strip_prefix(&format!("forge_{version}_")) {
        return match rest {
            "amd64.deb" => Some(("linux", "x86_64", "deb")),
            "arm64.deb" => Some(("linux", "aarch64", "deb")),
            _ => None,
        };
    }
    if let Some(rest) = name.strip_prefix(&format!("forge-{version}-macos-")) {
        if let Some(a) = rest.strip_suffix("-app.zip") {
            return arch(a).map(|a| ("macos", a, "app"));
        }
        return rest.strip_suffix(".dmg").and_then(arch).map(|a| ("macos", a, "dmg"));
    }
    None
}

pub fn parse(bytes: &[u8]) -> Result<Manifest, String> {
    let m: Manifest = serde_json::from_slice(bytes).map_err(|x| format!("the release list can't be read ({x})"))?;
    if m.v != 1 || parse_version(&m.version).is_none() || m.files.is_empty() {
        return Err("the release list isn't one this Forge understands".into());
    }
    for (i, f) in m.files.iter().enumerate() {
        let hash_ok = f.sha256.len() == 64 && f.sha256.bytes().all(|b| b.is_ascii_hexdigit());
        if !safe_name(&f.name) || f.name == MANIFEST_NAME || f.name == SIG_NAME || !hash_ok || f.size == 0 || f.size > MAX_FILE || m.files[..i].iter().any(|x| x.name == f.name) {
            return Err(format!("the release list has a bad entry ({})", f.name));
        }
    }
    Ok(m)
}

/// `key` is one 32-byte public key, or several joined (the current key and the next one held in reserve): a signature by
/// any of them is good. Anything that isn't a whole number of keys verifies nothing.
pub fn verify(key: &[u8], manifest: &[u8], sig: &[u8]) -> bool {
    !key.is_empty() && key.len().is_multiple_of(32) && key.chunks(32).any(|k| signature::UnparsedPublicKey::new(&signature::ED25519, k).verify(manifest, sig).is_ok())
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// The hex SHA-256 of what `read` yields.
pub fn sha256_of(mut read: impl std::io::Read) -> std::io::Result<(String, u64)> {
    let mut ctx = digest::Context::new(&digest::SHA256);
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = read.read(&mut buf)?;
        if n == 0 {
            return Ok((hex(ctx.finish().as_ref()), total));
        }
        ctx.update(&buf[..n]);
        total += n as u64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn pair() -> Ed25519KeyPair {
        Ed25519KeyPair::from_pkcs8(Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap().as_ref()).unwrap()
    }

    #[test]
    fn a_release_signed_by_either_compiled_key_verifies_and_by_neither_does_not() {
        let (current, next, stranger) = (pair(), pair(), pair());
        let both: Vec<u8> = [current.public_key().as_ref(), next.public_key().as_ref()].concat();
        let text = b"{\"v\":1}";
        assert!(verify(&both, text, current.sign(text).as_ref()));
        assert!(verify(&both, text, next.sign(text).as_ref()), "the key held in reserve takes over");
        assert!(!verify(&both, text, stranger.sign(text).as_ref()));
        assert!(!verify(current.public_key().as_ref(), text, next.sign(text).as_ref()), "a build with one key trusts one key");
        assert!(!verify(&both, b"{\"v\":2}", current.sign(text).as_ref()), "a changed list fails");
        assert!(!verify(&[], text, current.sign(text).as_ref()));
        assert!(!verify(&both[..40], text, current.sign(text).as_ref()), "a cut key list verifies nothing");
    }
}
