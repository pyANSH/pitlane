//! Signs Forge releases on the build machine. Not shipped.
//!
//!   forge-release pubkey                    print the public key (creates an encrypted signing key the first time)
//!   forge-release manifest <dist> <version> write <dist>/forge-update.json and .sig over the release files present
//!   forge-release encrypt-key               one time: turn the plain key file into a passphrase-encrypted one
//!   forge-release next-key                  make the key held in reserve (encrypted) and print its public half
//!   forge-release accept-next               at a terminal: sign keys/update-next.pub with the current key (its .sig)
//!   forge-release check-keys <public hex>   the checks below, for scripts/package.sh before the long builds
//!
//! The private key lives in `~/.config/forge/update-ed25519.key` (or FORGE_UPDATE_KEY_FILE), mode 600, encrypted with a
//! passphrase (scrypt, N = 2^17, r = 8, p = 1, then ChaCha20-Poly1305; files made before with PBKDF2 still open, and
//! `encrypt-key` moves them to scrypt). The passphrase and the plain key are wiped from memory after use. The
//! passphrase is typed at a terminal with echo off: never an argument, never an environment variable, never a pipe.
//! The key is never printed. A plain
//! (unencrypted) key file from before still works, with a warning, until `encrypt-key` converts it (the owner decides
//! later whether to require a passphrase). Whatever the key file holds, `manifest` signs only when its public half is the
//! one committed in `keys/update-current.pub`.
//!
//! The committed keys change only by rotation (REVIEW-2 H6), never by a commit alone: `keys/update-current.pub` must be
//! a key the earlier release on this machine trusts (its current or its next key, found in that build's bytes: the
//! installed `forge`, or FORGE_PREVIOUS_RELEASE), and `keys/update-next.pub` counts only with
//! `keys/update-next.pub.sig`, its signature by the current key, which `accept-next` makes after the owner typed yes
//! and the key's passphrase at a terminal.
//! Lose the key and computers running this release can't take the next one on their own, unless a build already
//! carries the next public key (docs/RELEASE-KEY.md).

#[allow(dead_code)]
#[path = "../update/manifest.rs"]
mod manifest;

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use manifest::{FileEntry, Manifest};
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::path::{Path, PathBuf};

/// The first encrypted format: PBKDF2-HMAC-SHA256. Still opened (keys made before scrypt); never written any more.
const ENC_PREFIX: &str = "forge-key-v1";
/// The current format (REVIEW-1 L14): scrypt, then ChaCha20-Poly1305.
const ENC_PREFIX_V2: &str = "forge-key-v2";
/// An encrypted v1 file asking for fewer rounds than this is refused (outside tests): someone weakened it.
const MIN_ROUNDS: u32 = 100_000;
const MIN_PASSPHRASE: usize = 12;

/// How the key file's passphrase becomes its encryption key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kdf {
    /// `forge-key-v1`: PBKDF2-HMAC-SHA256 with this many rounds (read only).
    Pbkdf2 { rounds: u32 },
    /// `forge-key-v2`: scrypt with N = 2^log_n, r, p.
    Scrypt { log_n: u8, r: u32, p: u32 },
}

/// What new key files use: 128 MiB and about a second on the build machine (a release build), per guess.
const KDF: Kdf = Kdf::Scrypt { log_n: 17, r: 8, p: 1 };

impl Kdf {
    /// The authenticated header: format and parameters.
    fn header(&self) -> String {
        match *self {
            Kdf::Pbkdf2 { rounds } => format!("{ENC_PREFIX}:{rounds}"),
            Kdf::Scrypt { log_n, r, p } => format!("{ENC_PREFIX_V2}:scrypt:{log_n}:{r}:{p}"),
        }
    }

    /// Parameters a file may ask for: not weaker than the defaults outside tests, and not so large that opening the
    /// file is a way to exhaust the machine.
    fn sane(&self) -> bool {
        match *self {
            Kdf::Pbkdf2 { rounds } => (rounds >= MIN_ROUNDS || cfg!(test)) && rounds <= 100_000_000,
            Kdf::Scrypt { log_n, r, p } => (log_n >= 15 || (cfg!(test) && log_n >= 1)) && log_n <= 22 && (1..=32).contains(&r) && (1..=16).contains(&p) && (128u64 * r as u64) << log_n <= 1 << 31,
        }
    }

    fn derive(&self, pass: &str, salt: &[u8]) -> Secret {
        let mut k = Secret(vec![0u8; 32]);
        match *self {
            Kdf::Pbkdf2 { rounds } => ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, std::num::NonZeroU32::new(rounds.max(1)).unwrap(), salt, pass.as_bytes(), &mut k.0),
            Kdf::Scrypt { log_n, r, p } => scrypt(pass.as_bytes(), salt, log_n, r as usize, p as usize, &mut k.0),
        }
        k
    }
}

fn key_path() -> PathBuf {
    if let Some(p) = std::env::var_os("FORGE_UPDATE_KEY_FILE") {
        return PathBuf::from(p);
    }
    config_dir().join("update-ed25519.key")
}

fn config_dir() -> PathBuf {
    dirs::home_dir().expect("no home folder").join(".config/forge")
}

/// The key held in reserve: the one an update signed with can replace a leaked current key. Named so the hook's
/// `*-ed25519.key` rule covers it too.
fn next_key_path() -> PathBuf {
    key_path().with_file_name("update-next-ed25519.key")
}

// secrets in memory ------------------------------------------------------------------------------------------------------

/// Overwrites `b` in a way the compiler keeps (L14: the passphrase, the derived key and the plain key don't stay in
/// freed memory).
fn wipe(b: &mut [u8]) {
    for x in b.iter_mut() {
        // SAFETY: a valid, aligned, exclusive pointer into `b`.
        unsafe { std::ptr::write_volatile(x, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Bytes wiped when dropped.
struct Secret(Vec<u8>);

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

/// A passphrase, wiped when dropped.
struct Pass(String);

impl Drop for Pass {
    fn drop(&mut self) {
        // SAFETY: zero bytes are valid UTF-8, and the string isn't read after.
        wipe(unsafe { self.0.as_bytes_mut() });
    }
}

impl std::ops::Deref for Pass {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Pass {
    fn from(s: &str) -> Pass {
        Pass(s.to_string())
    }
}

// scrypt (RFC 7914), on ring's PBKDF2 ----------------------------------------------------------------------------------

fn salsa20_8(b: &mut [u32; 16]) {
    let mut x = *b;
    for _ in 0..4 {
        let mut qr = |a: usize, b2: usize, c: usize, d: usize| {
            x[b2] ^= x[a].wrapping_add(x[d]).rotate_left(7);
            x[c] ^= x[b2].wrapping_add(x[a]).rotate_left(9);
            x[d] ^= x[c].wrapping_add(x[b2]).rotate_left(13);
            x[a] ^= x[d].wrapping_add(x[c]).rotate_left(18);
        };
        qr(0, 4, 8, 12);
        qr(5, 9, 13, 1);
        qr(10, 14, 2, 6);
        qr(15, 3, 7, 11);
        qr(0, 1, 2, 3);
        qr(5, 6, 7, 4);
        qr(10, 11, 8, 9);
        qr(15, 12, 13, 14);
    }
    for (o, v) in b.iter_mut().zip(x) {
        *o = o.wrapping_add(v);
    }
}

/// BlockMix over `b` (2r blocks of 16 words) into `y`.
fn block_mix(b: &[u32], y: &mut [u32], r: usize) {
    let mut x = [0u32; 16];
    x.copy_from_slice(&b[(2 * r - 1) * 16..2 * r * 16]);
    for i in 0..2 * r {
        for (k, v) in x.iter_mut().enumerate() {
            *v ^= b[i * 16 + k];
        }
        salsa20_8(&mut x);
        // Even blocks to the first half, odd ones to the second.
        let at = (i / 2 + (i % 2) * r) * 16;
        y[at..at + 16].copy_from_slice(&x);
    }
}

fn ro_mix(block: &mut [u8], log_n: u8, r: usize) {
    let words = 32 * r;
    let n = 1usize << log_n;
    let mut x: Vec<u32> = block.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
    let mut v = vec![0u32; words * n];
    let mut y = vec![0u32; words];
    for i in 0..n {
        v[i * words..(i + 1) * words].copy_from_slice(&x);
        block_mix(&x, &mut y, r);
        std::mem::swap(&mut x, &mut y);
    }
    for _ in 0..n {
        let j = (x[(2 * r - 1) * 16] as usize) & (n - 1);
        for (a, b) in x.iter_mut().zip(&v[j * words..(j + 1) * words]) {
            *a ^= *b;
        }
        block_mix(&x, &mut y, r);
        std::mem::swap(&mut x, &mut y);
    }
    for (c, w) in block.as_chunks_mut::<4>().0.iter_mut().zip(&x) {
        c.copy_from_slice(&w.to_le_bytes());
    }
    wipe(bytemuck_u32(&mut v));
    wipe(bytemuck_u32(&mut x));
    wipe(bytemuck_u32(&mut y));
}

/// The words as bytes, for wiping.
fn bytemuck_u32(v: &mut [u32]) -> &mut [u8] {
    // SAFETY: u32 has no padding and u8 has alignment 1; the length covers exactly the same memory.
    unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), std::mem::size_of_val(v)) }
}

fn scrypt(pass: &[u8], salt: &[u8], log_n: u8, r: usize, p: usize, out: &mut [u8]) {
    let one = std::num::NonZeroU32::new(1).unwrap();
    let mut b = Secret(vec![0u8; 128 * r * p]);
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, one, salt, pass, &mut b.0);
    for chunk in b.0.chunks_exact_mut(128 * r) {
        ro_mix(chunk, log_n, r);
    }
    ring::pbkdf2::derive(ring::pbkdf2::PBKDF2_HMAC_SHA256, one, &b.0, pass, out);
}

// the encrypted file --------------------------------------------------------------------------------------------------

/// `forge-key-v2:scrypt:<log_n>:<r>:<p>:<salt>:<nonce>:<ciphertext>` (v1: `forge-key-v1:<rounds>:...`), all hex.
/// The header is authenticated too.
fn seal(pkcs8: &[u8], pass: &str, kdf: Kdf) -> Result<String, String> {
    let rng = SystemRandom::new();
    let (mut salt, mut nonce) = ([0u8; 16], [0u8; 12]);
    rng.fill(&mut salt).map_err(|_| "no randomness")?;
    rng.fill(&mut nonce).map_err(|_| "no randomness")?;
    let key = kdf.derive(pass, &salt);
    let aad = kdf.header();
    let ct = ChaCha20Poly1305::new(Key::from_slice(&key.0)).encrypt(Nonce::from_slice(&nonce), Payload { msg: pkcs8, aad: aad.as_bytes() }).map_err(|_| "can't encrypt the key")?;
    Ok(format!("{aad}:{}:{}:{}\n", manifest::hex(&salt), manifest::hex(&nonce), manifest::hex(&ct)))
}

fn is_encrypted(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with(&format!("{ENC_PREFIX}:")) || t.starts_with(&format!("{ENC_PREFIX_V2}:"))
}

/// The file's format and parameters, and the salt, nonce and ciphertext (hex).
fn parse_header(text: &str) -> Option<(Kdf, [&str; 3])> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    let kdf = match parts.as_slice() {
        [p, rounds, _, _, _] if *p == ENC_PREFIX => Kdf::Pbkdf2 { rounds: rounds.parse().ok()? },
        [p, "scrypt", log_n, r, pp, _, _, _] if *p == ENC_PREFIX_V2 => Kdf::Scrypt { log_n: log_n.parse().ok()?, r: r.parse().ok()?, p: pp.parse().ok()? },
        _ => return None,
    };
    let n = parts.len();
    Some((kdf, [parts[n - 3], parts[n - 2], parts[n - 1]]))
}

fn open(text: &str, pass: &str) -> Result<Vec<u8>, String> {
    let bad = || "the signing key file isn't valid".to_string();
    let (kdf, [salt, nonce, ct]) = parse_header(text).ok_or_else(bad)?;
    if !kdf.sane() {
        return Err(bad());
    }
    let (salt, nonce, ct) = (manifest::unhex(salt).ok_or_else(bad)?, manifest::unhex(nonce).ok_or_else(bad)?, manifest::unhex(ct).ok_or_else(bad)?);
    if nonce.len() != 12 {
        return Err(bad());
    }
    let key = kdf.derive(pass, &salt);
    let aad = kdf.header();
    ChaCha20Poly1305::new(Key::from_slice(&key.0)).decrypt(Nonce::from_slice(&nonce), Payload { msg: &ct, aad: aad.as_bytes() }).map_err(|_| "wrong passphrase".to_string())
}

/// The key pair in a key file's text. `ask` is only called for an encrypted file.
fn parse_key(text: &str, path: &Path, ask: &mut dyn FnMut() -> Result<Pass, String>) -> Result<Ed25519KeyPair, String> {
    let raw = Secret(if is_encrypted(text) {
        let pass = ask()?;
        let raw = open(text, &pass)?;
        if matches!(parse_header(text), Some((Kdf::Pbkdf2 { .. }, _))) {
            eprintln!("forge-release: the signing key at {} uses the older PBKDF2 encryption. `forge-release encrypt-key` moves it to scrypt (same key, same passphrase).", path.display());
        }
        raw
    } else {
        eprintln!("forge-release: WARNING: the signing key at {} is NOT encrypted. Anyone who can read that file can sign releases. Run `forge-release encrypt-key` now.", path.display());
        manifest::unhex(text.trim()).ok_or("the signing key file isn't valid")?
    });
    Ed25519KeyPair::from_pkcs8(&raw.0).map_err(|_| "the signing key file isn't valid".to_string())
}

fn write_new(path: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(mode);
    }
    #[cfg(not(unix))]
    let _ = mode;
    o.open(path).and_then(|mut f| f.write_all(bytes)).map_err(|x| format!("{}: {x}", path.display()))
}

fn make_encrypted(path: &Path, pass: &str, kdf: Kdf) -> Result<Ed25519KeyPair, String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|x| x.to_string())?;
    }
    let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).map_err(|_| "can't make a key")?;
    write_new(path, seal(doc.as_ref(), pass, kdf)?.as_bytes(), 0o600)?;
    Ed25519KeyPair::from_pkcs8(doc.as_ref()).map_err(|_| "can't make a key".to_string())
}

fn ask_new_passphrase() -> Result<Pass, String> {
    let a = prompt_secret(&format!("New passphrase for the signing key (at least {MIN_PASSPHRASE} characters): "))?;
    if a.chars().count() < MIN_PASSPHRASE {
        return Err(format!("the passphrase needs at least {MIN_PASSPHRASE} characters"));
    }
    if *prompt_secret("Again: ")? != *a {
        return Err("the two passphrases differ".into());
    }
    Ok(a)
}

/// The signing key. Made the first time (encrypted). Never replaced: a new key would cut off every computer already out
/// there unless a build carried the next public key.
fn load_or_create(path: &Path) -> Result<Ed25519KeyPair, String> {
    if !path.exists() {
        let key = make_encrypted(path, &ask_new_passphrase()?, KDF)?;
        eprintln!("forge-release: created the encrypted signing key at {}. Back it up somewhere safe, and remember the passphrase.", path.display());
        return Ok(key);
    }
    let text = std::fs::read_to_string(path).map_err(|x| format!("{}: {x}", path.display()))?;
    parse_key(&text, path, &mut || prompt_secret("Signing key passphrase: "))
}

/// Overwrites a file's bytes in place (zeros, synced) before it is replaced (L14: the plain key doesn't stay in the
/// blocks the old file leaves behind). Best effort: a copy-on-write or journaling file system may keep old blocks.
fn scrub(path: &Path) {
    use std::io::Write;
    let Ok(len) = std::fs::metadata(path).map(|m| m.len()) else { return };
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(path) {
        let _ = f.write_all(&vec![0u8; len as usize]);
        let _ = f.sync_all();
    }
}

/// `encrypt-key`: a plain key file (or a v1 one, opened with `old`) becomes a v2 encrypted one, checked by reading it
/// back, then replaces the old file with one rename; the plain file's bytes are overwritten first. The key stays the
/// same, so every installed Forge keeps trusting it.
fn encrypt_key(path: &Path, pass: &str, kdf: Kdf, old: Option<&str>) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|x| format!("{}: {x}", path.display()))?;
    let plain_file = !is_encrypted(&text);
    let raw = Secret(match parse_header(&text) {
        Some((Kdf::Pbkdf2 { .. }, _)) => open(&text, old.ok_or("that key file is encrypted with the older format: give its passphrase")?)?,
        Some(_) => return Err("that key file is already encrypted".into()),
        None if plain_file => manifest::unhex(text.trim()).ok_or("the signing key file isn't valid")?,
        None => return Err("the signing key file isn't valid".into()),
    });
    let mut text = text;
    // SAFETY: zero bytes are valid UTF-8, and `text` isn't read after.
    wipe(unsafe { text.as_bytes_mut() });
    let plain = Ed25519KeyPair::from_pkcs8(&raw.0).map_err(|_| "the signing key file isn't valid")?;
    let sealed = seal(&raw.0, pass, kdf)?;
    let tmp = path.with_extension("key.encrypting");
    let _ = std::fs::remove_file(&tmp);
    write_new(&tmp, sealed.as_bytes(), 0o600)?;
    let check = std::fs::read_to_string(&tmp).map_err(|x| x.to_string()).and_then(|t| open(&t, pass)).and_then(|r| Ed25519KeyPair::from_pkcs8(&Secret(r).0).map_err(|_| "unreadable".to_string()));
    match check {
        Ok(k) if k.public_key().as_ref() == plain.public_key().as_ref() => {}
        _ => {
            let _ = std::fs::remove_file(&tmp);
            return Err("the encrypted copy didn't read back to the same key; the old file is untouched".into());
        }
    }
    if plain_file {
        scrub(path);
    }
    std::fs::rename(&tmp, path).map_err(|x| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {x}", path.display())
    })
}

fn run_encrypt_key() -> Result<(), String> {
    let path = key_path();
    let text = std::fs::read_to_string(&path).map_err(|x| format!("{}: {x}", path.display()))?;
    match parse_header(&text) {
        Some((Kdf::Pbkdf2 { .. }, _)) => {
            eprintln!("forge-release: this moves the key at {} from PBKDF2 to scrypt (the same key and passphrase, so no computer needs anything).", path.display());
            let pass = prompt_secret("Signing key passphrase: ")?;
            encrypt_key(&path, &pass, KDF, Some(&*pass))?;
            eprintln!("forge-release: done. The key file uses scrypt now.");
            return Ok(());
        }
        Some(_) => return Err("that key file is already encrypted".into()),
        None => {}
    }
    eprintln!("forge-release: this replaces the plain key at {} with an encrypted one (the same key, so no computer needs anything).", path.display());
    let pass = ask_new_passphrase()?;
    encrypt_key(&path, &pass, KDF, None)?;
    eprintln!("forge-release: done. The key file is encrypted now, and the plain file's bytes were overwritten before it was replaced. Delete any other copy of the plain key (backups, other folders): this tool can't reach those.");
    Ok(())
}

/// `next-key`: the key held in reserve, encrypted like the main one. Its public half goes into builds as
/// FORGE_UPDATE_KEY_NEXT (scripts/package.sh reads the `.pub` file written beside it).
fn run_next_key() -> Result<(), String> {
    let path = next_key_path();
    if path.exists() {
        return Err(format!("{} exists already. Delete it yourself if you really want a different next key (every build already out carries the old public half).", path.display()));
    }
    let key = make_encrypted(&path, &ask_new_passphrase()?, KDF)?;
    let public = manifest::hex(key.public_key().as_ref());
    write_new(&path.with_extension("pub"), format!("{public}\n").as_bytes(), 0o644)?;
    eprintln!("forge-release: made the next key at {} (public half written beside it as .pub). Commit it as keys/update-next.pub (scripts/package.sh refuses to build until it matches).", path.display());
    println!("{public}");
    Ok(())
}

// the terminal ----------------------------------------------------------------------------------------------------------

/// A line typed at the terminal with echo off. Reads `/dev/tty` itself, so nothing piped in (and no argument or
/// environment variable) can supply it; the prompt goes to the terminal too, so `$(forge-release pubkey)` still asks.
#[cfg(unix)]
fn prompt_secret(label: &str) -> Result<Pass, String> {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    let mut tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").map_err(|_| "this needs a terminal to type the passphrase into")?;
    let fd = tty.as_raw_fd();
    let mut old: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut old) } != 0 {
        return Err("this needs a terminal to type the passphrase into".into());
    }
    let mut quiet = old;
    quiet.c_lflag &= !libc::ECHO;
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &quiet) };
    let _ = tty.write_all(label.as_bytes());
    let _ = tty.flush();
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while matches!(tty.read(&mut b), Ok(1)) && b[0] != b'\n' {
        line.push(b[0]);
    }
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old) };
    let _ = tty.write_all(b"\n");
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    match String::from_utf8(line) {
        Ok(s) => Ok(Pass(s)),
        Err(x) => {
            wipe(&mut x.into_bytes());
            Err("the passphrase isn't text".to_string())
        }
    }
}

/// A line typed at the terminal (echo on), from `/dev/tty` itself: nothing piped in can answer it.
#[cfg(unix)]
fn prompt_line(label: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    let mut tty = std::fs::OpenOptions::new().read(true).write(true).open("/dev/tty").map_err(|_| "this needs you at a terminal")?;
    let _ = tty.write_all(label.as_bytes());
    let _ = tty.flush();
    let mut line = Vec::new();
    let mut b = [0u8; 1];
    while matches!(tty.read(&mut b), Ok(1)) && b[0] != b'\n' {
        line.push(b[0]);
    }
    Ok(String::from_utf8_lossy(&line).trim_end_matches('\r').to_string())
}

#[cfg(not(unix))]
fn prompt_line(_: &str) -> Result<String, String> {
    Err("releases are signed on the Linux build machine".into())
}

#[cfg(not(unix))]
fn prompt_secret(_: &str) -> Result<Pass, String> {
    Err("releases are signed on the Linux build machine (this needs a terminal with echo off)".into())
}

// the release ------------------------------------------------------------------------------------------------------------

/// The files a release can hold, by what the name says: `(os, arch, role)`. One list, shared with the engine
/// (`update_manifest::describe`), so what is signed is what the updater looks for.
fn described(name: &str, version: &str) -> Option<(&'static str, &'static str, &'static str)> {
    manifest::describe(name, version)
}

/// What git says about the tree the release was built from: `(commit, clean, the commit's time in seconds)`.
fn git_state() -> Result<(String, bool, i64), String> {
    let run = |args: &[&str]| -> Result<String, String> {
        let o = std::process::Command::new("git").args(args).output().map_err(|x| format!("can't run git ({x})"))?;
        if !o.status.success() {
            return Err(format!("git {} failed: this has to run inside the Forge repository", args.join(" ")));
        }
        Ok(String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let at = run(&["log", "-1", "--format=%ct"])?.trim().parse().map_err(|_| "can't read the commit's time".to_string())?;
    Ok((run(&["rev-parse", "HEAD"])?.trim().to_string(), run(&["status", "--porcelain"])?.trim().is_empty(), at))
}

/// A release file was built after the commit it names (L14): one older than the commit was built from an earlier tree
/// (a dirty one, or another commit) and is refused, not signed as this commit's.
fn built_after(path: &Path, commit_secs: i64) -> Result<(), String> {
    let m = std::fs::metadata(path).and_then(|m| m.modified()).map_err(|x| format!("{}: {x}", path.display()))?;
    let secs = m.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    if secs < commit_secs {
        return Err(format!("{} is older than the commit it would be signed as: it was built from an earlier tree. Build the release again from this commit (scripts/package.sh). Nothing is signed.", path.display()));
    }
    Ok(())
}

fn write_manifest(dist: &Path, version: &str) -> Result<(), String> {
    if manifest::parse_version(version).is_none() {
        return Err(format!("`{version}` isn't a version"));
    }
    let (commit, clean, commit_secs) = git_state()?;
    if !clean {
        return Err("the working tree has uncommitted changes. A signed release must come from a commit: commit (or stash) first.".into());
    }
    let key = load_or_create(&key_path())?;
    check_keys(&manifest::hex(key.public_key().as_ref()), Path::new("."), &previous_builds())?;
    let mut files = vec![];
    let mut names: Vec<String> = std::fs::read_dir(dist).map_err(|x| x.to_string())?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    for name in names {
        let Some((os, arch, role)) = described(&name, version) else {
            if !matches!(name.as_str(), manifest::MANIFEST_NAME | manifest::SIG_NAME | "SHA256SUMS") {
                eprintln!("forge-release: not in the release list (no updater uses it): {name}");
            }
            continue;
        };
        built_after(&dist.join(&name), commit_secs)?;
        let f = std::fs::File::open(dist.join(&name)).map_err(|x| x.to_string())?;
        let (sha256, size) = manifest::sha256_of(f).map_err(|x| x.to_string())?;
        files.push(FileEntry { name, os: os.into(), arch: arch.into(), role: role.into(), size, sha256 });
    }
    if files.is_empty() {
        return Err(format!("no release files in {}", dist.display()));
    }
    for (os, arch, role, who) in [
        ("windows", "x86_64", "setup", "Windows computers"),
        ("linux", "x86_64", "window", "Linux computers"),
        ("linux", "x86_64", "appimage", "Linux AppImage installs"),
        ("macos", "aarch64", "app", "Macs with Apple silicon"),
        ("macos", "x86_64", "app", "Intel Macs"),
    ] {
        if !files.iter().any(|f| f.os == os && f.arch == arch && f.role == role) {
            eprintln!("forge-release: warning: no {os} {arch} {role} file in this release, {who} won't update from it");
        }
    }
    let bytes = release_bytes(version, files, &commit)?;
    let sig = key.sign(&bytes);
    if !manifest::verify(key.public_key().as_ref(), &bytes, sig.as_ref()) {
        return Err("the signature doesn't verify".into());
    }
    std::fs::write(dist.join(manifest::MANIFEST_NAME), &bytes).map_err(|x| x.to_string())?;
    std::fs::write(dist.join(manifest::SIG_NAME), manifest::hex(sig.as_ref())).map_err(|x| x.to_string())?;
    Ok(())
}

/// The public keys committed in the repository (`keys/update-current.pub`, optionally `keys/update-next.pub`). A build
/// trusts these and nothing a program can write into the config folder.
fn committed_keys(root: &Path) -> Result<(String, Option<String>), String> {
    let read = |name: &str| -> Result<Option<String>, String> {
        let p = root.join("keys").join(name);
        match std::fs::read_to_string(&p) {
            Ok(t) => {
                let t = t.trim().to_string();
                if t.len() == 64 && manifest::unhex(&t).is_some() { Ok(Some(t)) } else { Err(format!("{} isn't a 64-digit public key", p.display())) }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", p.display())),
        }
    };
    Ok((read("update-current.pub")?.ok_or("keys/update-current.pub is missing: commit the current public key there first (docs/RELEASE-KEY.md)")?, read("update-next.pub")?))
}

/// The signing key's public half must be the committed one: a swapped key file fails here, not after the build.
fn check_committed(public: &str, root: &Path) -> Result<(), String> {
    let (current, _) = committed_keys(root)?;
    if public != current {
        return Err("the signing key's public half is not the one committed in keys/update-current.pub. Someone replaced the key file, or the key was rotated without committing the new public key. Nothing is signed.".into());
    }
    Ok(())
}

/// What the current key signs to accept a next key (`keys/update-next.pub.sig`).
fn next_message(next: &str) -> Vec<u8> {
    format!("forge-update-next-key-v1\n{next}").into_bytes()
}

/// Builds of an earlier release on this machine: FORGE_PREVIOUS_RELEASE, the installed `forge` (`~/.local/bin`, the
/// WSL sidecar's folder) and `forge` on PATH. Their compiled keys are what a new release's keys are checked against.
fn previous_builds() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::env::var_os("FORGE_PREVIOUS_RELEASE").map(PathBuf::from).into_iter().collect();
    if let Some(h) = dirs::home_dir() {
        v.push(h.join(".local/bin/forge"));
        v.push(h.join(".local/share/forge/bin/forge"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        v.extend(std::env::split_paths(&path).map(|d| d.join("forge")));
    }
    v.into_iter().filter(|p| p.is_file()).collect()
}

fn holds(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Before a release is built or signed (REVIEW-2 H6): the signing key is the committed current key; that key is one
/// the earlier release on this machine trusts (so a commit alone can't swap it: rotation makes the last release's next
/// key the current one); a committed next key carries the current key's signature (`accept-next`, at a terminal).
fn check_keys(public: &str, root: &Path, previous: &[PathBuf]) -> Result<(), String> {
    check_committed(public, root)?;
    let (current, next) = committed_keys(root)?;
    if previous.is_empty() {
        return Err("no earlier Forge release on this machine to check keys/update-current.pub against: install the last release (or set FORGE_PREVIOUS_RELEASE to its forge binary). Nothing is built or signed.".into());
    }
    if !previous.iter().any(|p| std::fs::read(p).is_ok_and(|b| holds(&b, current.as_bytes()))) {
        let list = previous.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        return Err(format!("keys/update-current.pub is not a key the earlier release on this machine trusts ({list}). A release key changes only by rotation: the last release's next key becomes the current one (docs/RELEASE-KEY.md). Nothing is built or signed."));
    }
    if let Some(next) = next {
        let sig_path = root.join("keys").join("update-next.pub.sig");
        let sig = std::fs::read_to_string(&sig_path).ok().and_then(|t| manifest::unhex(t.trim())).ok_or("keys/update-next.pub has no valid keys/update-next.pub.sig: the owner accepts a next key with `forge-release accept-next` at a terminal. Nothing is built or signed.")?;
        let current_raw = manifest::unhex(&current).ok_or("keys/update-current.pub isn't a key")?;
        if !manifest::verify(&current_raw, &next_message(&next), &sig) {
            return Err("keys/update-next.pub.sig is not the current key's signature of keys/update-next.pub: a next key counts only after `forge-release accept-next`. Nothing is built or signed.".into());
        }
    }
    Ok(())
}

/// `accept-next`: the owner, at a terminal, makes keys/update-next.pub a trusted next key (its signature by the current
/// key, which needs the key's passphrase).
fn run_accept_next() -> Result<(), String> {
    let root = Path::new(".");
    let (current, next) = committed_keys(root)?;
    let next = next.ok_or("keys/update-next.pub is missing: copy the public half `forge-release next-key` printed there first")?;
    if next == current {
        return Err("keys/update-next.pub is the current key".into());
    }
    let answer = prompt_line(&format!("Every Forge build from now on will trust releases signed by {next}. Is that the next key you made with `forge-release next-key`? Type yes: "))?;
    if answer.trim() != "yes" {
        return Err("not accepted".into());
    }
    let path = key_path();
    if !path.exists() {
        return Err(format!("{} is missing", path.display()));
    }
    let text = std::fs::read_to_string(&path).map_err(|x| format!("{}: {x}", path.display()))?;
    let key = parse_key(&text, &path, &mut || prompt_secret("Signing key passphrase: "))?;
    check_committed(&manifest::hex(key.public_key().as_ref()), root)?;
    let sig = key.sign(&next_message(&next));
    std::fs::write(root.join("keys").join("update-next.pub.sig"), format!("{}\n", manifest::hex(sig.as_ref()))).map_err(|x| x.to_string())?;
    eprintln!("forge-release: wrote keys/update-next.pub.sig. Commit it together with keys/update-next.pub.");
    Ok(())
}

/// The signed list. `commit` is an extra field: readers ignore what they don't know (`manifest::parse` is plain serde),
/// and it says which commit this release was built from.
fn release_bytes(version: &str, files: Vec<FileEntry>, commit: &str) -> Result<Vec<u8>, String> {
    let mut v = serde_json::to_value(Manifest { v: 1, version: version.into(), files }).map_err(|x| x.to_string())?;
    v["commit"] = commit.into();
    let bytes = serde_json::to_vec_pretty(&v).map_err(|x| x.to_string())?;
    manifest::parse(&bytes)?;
    Ok(bytes)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let r = match a.as_slice() {
        ["pubkey"] => load_or_create(&key_path()).map(|k| println!("{}", manifest::hex(k.public_key().as_ref()))),
        ["manifest", dist, version] => write_manifest(Path::new(dist), version),
        ["encrypt-key"] => run_encrypt_key(),
        ["next-key"] => run_next_key(),
        ["accept-next"] => run_accept_next(),
        ["check-keys", public] => check_keys(public, Path::new("."), &previous_builds()),
        _ => Err("usage: forge-release pubkey | manifest <dist> <version> | encrypt-key | next-key | accept-next | check-keys <public hex>".to_string()),
    };
    if let Err(m) = r {
        eprintln!("forge-release: {m}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-release-test-{}-{}", std::process::id(), manifest::hex(&{
            let mut b = [0u8; 4];
            SystemRandom::new().fill(&mut b).unwrap();
            b
        })));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn pkcs8() -> Vec<u8> {
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap().as_ref().to_vec()
    }

    /// Small scrypt parameters for tests (the real ones take a second and 128 MiB).
    const T: Kdf = Kdf::Scrypt { log_n: 4, r: 1, p: 1 };
    const V1: Kdf = Kdf::Pbkdf2 { rounds: 1000 };

    /// L14: scrypt as RFC 7914 defines it (its test vectors).
    #[test]
    fn scrypt_matches_the_rfc_vectors() {
        let mut out = [0u8; 64];
        scrypt(b"", b"", 4, 1, 1, &mut out);
        assert_eq!(manifest::hex(&out), "77d6576238657b203b19ca42c18a0497f16b4844e3074ae8dfdffa3fede21442fcd0069ded0948f8326a753a0fc81f17e8d3e0fb2e0d3628cf35e20c38d18906");
        scrypt(b"password", b"NaCl", 10, 8, 16, &mut out);
        assert_eq!(manifest::hex(&out), "fdbabe1c9d3472007856e7190d01e9fe7c6ad7cbc8237830e77376634b3731622eaf30d92e22a3886ff109279d9830dac727afb94a83ee6d8360cbdfa2cc0640");
    }

    /// L14: new files are v2 (scrypt); a v1 (PBKDF2) file still opens; `encrypt-key` moves a v1 file to v2 with the same
    /// key; parameters a file asks for are bounded.
    #[test]
    fn older_pbkdf2_files_still_open_and_move_to_scrypt() {
        let d = temp();
        let raw = pkcs8();
        let public = Ed25519KeyPair::from_pkcs8(&raw).unwrap().public_key().as_ref().to_vec();
        let v1 = seal(&raw, "a long enough phrase", V1).unwrap();
        assert!(v1.starts_with("forge-key-v1:1000:") && is_encrypted(&v1));
        assert_eq!(open(&v1, "a long enough phrase").unwrap(), raw);
        let v2 = seal(&raw, "a long enough phrase", T).unwrap();
        assert!(v2.starts_with("forge-key-v2:scrypt:4:1:1:") && is_encrypted(&v2));
        assert!(KDF.sane() && matches!(KDF, Kdf::Scrypt { .. }), "new files use scrypt");
        let path = d.join("update-ed25519.key");
        std::fs::write(&path, &v1).unwrap();
        assert!(encrypt_key(&path, "a long enough phrase", T, None).unwrap_err().contains("older format"));
        assert!(encrypt_key(&path, "a long enough phrase", T, Some("wrong passphrase!")).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), v1, "untouched after a failure");
        encrypt_key(&path, "a long enough phrase", T, Some("a long enough phrase")).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("forge-key-v2:scrypt:"));
        let k = parse_key(&text, &path, &mut || Ok("a long enough phrase".into())).unwrap();
        assert_eq!(k.public_key().as_ref(), public.as_slice());
        assert!(encrypt_key(&path, "a long enough phrase", T, None).unwrap_err().contains("already encrypted"));
        // Parameters out of bounds (a file asking for 2^40 memory, or none) are refused before any work.
        for bad in ["forge-key-v2:scrypt:40:8:1:", "forge-key-v2:scrypt:4:0:1:", "forge-key-v2:scrypt:4:1:99:"] {
            assert!(open(&v2.replacen("forge-key-v2:scrypt:4:1:1:", bad, 1), "a long enough phrase").is_err(), "{bad}");
        }
        let mut b = vec![7u8; 9];
        wipe(&mut b);
        assert_eq!(b, vec![0u8; 9]);
        let _ = std::fs::remove_dir_all(d);
    }

    /// L14: a release file older than the commit it would be signed as is refused.
    #[test]
    fn a_release_file_built_before_the_commit_is_refused() {
        let d = temp();
        let f = d.join("forge-linux-x86_64");
        std::fs::write(&f, b"x").unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64;
        built_after(&f, now - 60).unwrap();
        assert!(built_after(&f, now + 3600).unwrap_err().contains("older than the commit"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn an_encrypted_key_round_trips_with_the_right_passphrase_and_fails_with_a_wrong_one() {
        let raw = pkcs8();
        let sealed = seal(&raw, "correct horse battery", T).unwrap();
        assert!(is_encrypted(&sealed) && !sealed.contains(&manifest::hex(&raw)));
        assert_eq!(open(&sealed, "correct horse battery").unwrap(), raw);
        assert_eq!(open(&sealed, "correct horse batterY").unwrap_err(), "wrong passphrase");
        // A changed header (other parameters) or ciphertext is caught, not silently accepted.
        assert!(open(&sealed.replacen(":scrypt:4:1:1:", ":scrypt:5:1:1:", 1), "correct horse battery").is_err());
        let mut cut = sealed.trim().to_string();
        cut.truncate(cut.len() - 4);
        assert!(open(&cut, "correct horse battery").is_err());
        assert!(open("not a key", "x").is_err());
        // Two seals of the same key differ (fresh salt and nonce).
        assert_ne!(seal(&raw, "correct horse battery", T).unwrap(), sealed);
    }

    #[test]
    fn a_plain_key_file_still_loads_with_a_warning_and_an_encrypted_one_asks_for_its_passphrase() {
        let d = temp();
        let raw = pkcs8();
        let public = Ed25519KeyPair::from_pkcs8(&raw).unwrap().public_key().as_ref().to_vec();
        let plain = format!("{}\n", manifest::hex(&raw));
        let mut asked = 0;
        let k = parse_key(&plain, &d.join("k"), &mut || {
            asked += 1;
            Ok("unused".into())
        })
        .unwrap();
        assert_eq!((asked, k.public_key().as_ref()), (0, public.as_slice()), "a plain key needs no passphrase");
        let sealed = seal(&raw, "a long enough phrase", T).unwrap();
        let k = parse_key(&sealed, &d.join("k"), &mut || Ok("a long enough phrase".into())).unwrap();
        assert_eq!(k.public_key().as_ref(), public.as_slice());
        assert!(parse_key(&sealed, &d.join("k"), &mut || Ok("another passphrase".into())).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn encrypt_key_converts_in_place_keeps_the_same_key_and_refuses_twice() {
        let d = temp();
        let path = d.join("update-ed25519.key");
        let raw = pkcs8();
        let public = Ed25519KeyPair::from_pkcs8(&raw).unwrap().public_key().as_ref().to_vec();
        std::fs::write(&path, manifest::hex(&raw)).unwrap();
        encrypt_key(&path, "a long enough phrase", T, None).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(is_encrypted(&text) && !text.contains(&manifest::hex(&raw)), "the plain key is gone from the file");
        assert!(!path.with_extension("key.encrypting").exists());
        let k = parse_key(&text, &path, &mut || Ok("a long enough phrase".into())).unwrap();
        assert_eq!(k.public_key().as_ref(), public.as_slice(), "the same key, so installed Forges keep trusting it");
        assert!(encrypt_key(&path, "a long enough phrase", T, None).unwrap_err().contains("already encrypted"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_new_key_is_made_encrypted_and_never_over_an_existing_file() {
        let d = temp();
        let path = d.join("sub/update-ed25519.key");
        let k = make_encrypted(&path, "a long enough phrase", T).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(is_encrypted(&text));
        let again = parse_key(&text, &path, &mut || Ok("a long enough phrase".into())).unwrap();
        assert_eq!(again.public_key().as_ref(), k.public_key().as_ref());
        assert!(make_encrypted(&path, "a long enough phrase", T).is_err(), "create_new refuses an existing file");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_signed_list_names_its_commit_and_old_readers_still_parse_it() {
        let f = FileEntry { name: "forge-linux-x86_64".into(), os: "linux".into(), arch: "x86_64".into(), role: "engine".into(), size: 3, sha256: "a".repeat(64) };
        let bytes = release_bytes("3.4.0", vec![f], "abc123").unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["commit"], "abc123");
        assert_eq!(manifest::parse(&bytes).unwrap().version, "3.4.0");
    }

    #[test]
    fn a_swapped_signing_key_fails_the_committed_key_check() {
        let d = temp();
        std::fs::create_dir_all(d.join("keys")).unwrap();
        let mine = Ed25519KeyPair::from_pkcs8(&pkcs8()).unwrap();
        let other = Ed25519KeyPair::from_pkcs8(&pkcs8()).unwrap();
        let (mine, other) = (manifest::hex(mine.public_key().as_ref()), manifest::hex(other.public_key().as_ref()));
        assert!(check_committed(&mine, &d).unwrap_err().contains("update-current.pub is missing"));
        std::fs::write(d.join("keys/update-current.pub"), format!("{mine}\n")).unwrap();
        check_committed(&mine, &d).unwrap();
        assert!(check_committed(&other, &d).unwrap_err().contains("not the one committed"));
        std::fs::write(d.join("keys/update-next.pub"), format!("{other}\n")).unwrap();
        assert_eq!(committed_keys(&d).unwrap(), (mine.clone(), Some(other)));
        std::fs::write(d.join("keys/update-current.pub"), "zz").unwrap();
        assert!(check_committed(&mine, &d).is_err());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_committed_keys_change_only_by_rotation() {
        let d = temp();
        std::fs::create_dir_all(d.join("keys")).unwrap();
        let cur = Ed25519KeyPair::from_pkcs8(&pkcs8()).unwrap();
        let next = Ed25519KeyPair::from_pkcs8(&pkcs8()).unwrap();
        let agent = Ed25519KeyPair::from_pkcs8(&pkcs8()).unwrap();
        let hx = |k: &Ed25519KeyPair| manifest::hex(k.public_key().as_ref());
        std::fs::write(d.join("keys/update-current.pub"), format!("{}\n", hx(&cur))).unwrap();
        // The earlier release's build: its compiled key sits in its bytes as hex.
        let prev = d.join("forge-prev");
        std::fs::write(&prev, format!("\x7fELF...{}...", hx(&cur))).unwrap();
        check_keys(&hx(&cur), &d, std::slice::from_ref(&prev)).unwrap();
        assert!(check_keys(&hx(&cur), &d, &[]).unwrap_err().contains("no earlier Forge release"));
        // A commit that swaps the current key (and a key file to match) is not a rotation.
        std::fs::write(d.join("keys/update-current.pub"), format!("{}\n", hx(&agent))).unwrap();
        assert!(check_keys(&hx(&agent), &d, std::slice::from_ref(&prev)).unwrap_err().contains("not a key the earlier release"));
        std::fs::write(d.join("keys/update-current.pub"), format!("{}\n", hx(&cur))).unwrap();
        // A committed next key without the current key's signature doesn't count; a signature of another key neither.
        std::fs::write(d.join("keys/update-next.pub"), format!("{}\n", hx(&agent))).unwrap();
        assert!(check_keys(&hx(&cur), &d, std::slice::from_ref(&prev)).unwrap_err().contains("update-next.pub.sig"));
        std::fs::write(d.join("keys/update-next.pub.sig"), manifest::hex(agent.sign(&next_message(&hx(&agent))).as_ref())).unwrap();
        assert!(check_keys(&hx(&cur), &d, std::slice::from_ref(&prev)).unwrap_err().contains("not the current key's signature"));
        std::fs::write(d.join("keys/update-next.pub"), format!("{}\n", hx(&next))).unwrap();
        std::fs::write(d.join("keys/update-next.pub.sig"), manifest::hex(cur.sign(&next_message(&hx(&next))).as_ref())).unwrap();
        check_keys(&hx(&cur), &d, std::slice::from_ref(&prev)).unwrap();
        // Rotation: the next key becomes current once a release that trusts it is the earlier one.
        let prev2 = d.join("forge-prev2");
        std::fs::write(&prev2, format!("{}{}", hx(&cur), hx(&next))).unwrap();
        std::fs::write(d.join("keys/update-current.pub"), format!("{}\n", hx(&next))).unwrap();
        std::fs::remove_file(d.join("keys/update-next.pub")).unwrap();
        check_keys(&hx(&next), &d, &[prev2]).unwrap();
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_release_signed_by_the_encrypted_key_verifies_against_its_public_half() {
        let raw = pkcs8();
        let key = Ed25519KeyPair::from_pkcs8(&raw).unwrap();
        let text = b"{\"v\":1}";
        assert!(manifest::verify(key.public_key().as_ref(), text, key.sign(text).as_ref()));
    }
}
