//! Key sharing between teammates (PLAN-v5 §11 "Keys safe"): each Forge has a static X25519 identity (its secret
//! sealed in the vault's secret settings; ring only has ephemeral agreement keys, hence x25519-dalek). Sharing an
//! environment's values with a teammate encrypts them to the teammate's public key: an ephemeral X25519 key, HKDF-SHA256
//! (ring) and ChaCha20-Poly1305, with the header (project, environment, sender, recipient) bound as associated data.
//! The result is one `forge-keys:` line the person sends however they like; only the recipient's Forge opens it.
//! Values never pass through an agent: these are the person's routes only, never MCP tools.

use crate::engine::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use x25519_dalek::{PublicKey, StaticSecret};

pub const PREFIX: &str = "forge-keys:";
const SETTING: &str = "teamIdentity";
const INFO: &[u8] = b"forge-keys v1";

// base64url (no padding) ------------------------------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub fn b64(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

pub fn unb64(s: &str) -> Option<Vec<u8>> {
    let s = s.trim().trim_end_matches('=');
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32)
    };
    if s.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for c in s.as_bytes().chunks(4) {
        let mut n = 0u32;
        for (i, b) in c.iter().enumerate() {
            n |= val(*b)? << (18 - 6 * i);
        }
        for i in 0..c.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    Some(out)
}

// identity ----------------------------------------------------------------------------------------------------------

fn secret(e: &Engine) -> Result<StaticSecret, String> {
    if let Some(sealed) = e.store.secret_setting(SETTING) {
        let hex = e.vault.sealer().open(&sealed).ok_or("this Forge's team key can't be opened (vault key changed)")?;
        let b = (0..hex.len()).step_by(2).filter_map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok()).collect::<Vec<u8>>();
        let a: [u8; 32] = b.try_into().map_err(|_| "this Forge's team key is damaged".to_string())?;
        return Ok(StaticSecret::from(a));
    }
    let raw = crate::vault::random_bytes::<32>();
    e.store.set_secret_setting(SETTING, Some(&e.vault.sealer().seal(&crate::vault::hex(&raw))))?;
    Ok(StaticSecret::from(raw))
}

/// This Forge's public key (made on first use).
pub fn public(e: &Engine) -> Result<[u8; 32], String> {
    Ok(*PublicKey::from(&secret(e)?).as_bytes())
}

/// A short fingerprint to compare out loud: `ab12-cd34-ef56-7890`.
pub fn fingerprint(public: &[u8]) -> String {
    let h = crate::vault::hex(&crate::hash::sha256(public)[..8]);
    h.as_bytes().chunks(4).map(|c| String::from_utf8_lossy(c).to_string()).collect::<Vec<_>>().join("-")
}

pub fn identity(e: &Engine) -> Value {
    match public(e) {
        Ok(p) => json!({"publicKey": b64(&p), "fingerprint": fingerprint(&p), "name": crate::engine::my_name(e)}),
        Err(x) => json!({"error": x}),
    }
}

/// A teammate's public key as pasted (base64url, 32 bytes).
pub fn parse_public(s: &str) -> Result<[u8; 32], String> {
    let b = unb64(s.trim()).ok_or("that is not a Forge public key")?;
    b.try_into().map_err(|_| "that is not a Forge public key (32 bytes expected)".to_string())
}

// seal / open ---------------------------------------------------------------------------------------------------------

struct Len(usize);
impl ring::hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn derive(shared: &[u8], eph: &[u8; 32], to: &[u8; 32]) -> [u8; 32] {
    let mut salt = Vec::with_capacity(64);
    salt.extend_from_slice(eph);
    salt.extend_from_slice(to);
    let prk = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, &salt).extract(shared);
    let mut k = [0u8; 32];
    prk.expand(&[INFO], Len(32)).and_then(|o| o.fill(&mut k)).expect("hkdf length");
    k
}

fn aad(to: &[u8; 32], header: &[u8]) -> Vec<u8> {
    let mut a = INFO.to_vec();
    a.push(0);
    a.extend_from_slice(to);
    a.extend_from_slice(header);
    a
}

/// Encrypts `values` to `to`. `header` (project, env, from) travels in the clear and is bound as associated data.
pub fn seal_to(to: &[u8; 32], header: &Map<String, Value>, values: &BTreeMap<String, String>) -> Result<String, String> {
    let mut header = header.clone();
    header.insert("v".into(), json!(1));
    header.insert("to".into(), json!(fingerprint(to)));
    let hb = serde_json::to_vec(&Value::Object(header)).map_err(|x| x.to_string())?;
    let eph = StaticSecret::from(crate::vault::random_bytes::<32>());
    let eph_pub = *PublicKey::from(&eph).as_bytes();
    let shared = eph.diffie_hellman(&PublicKey::from(*to));
    if !shared.was_contributory() {
        return Err("that public key can't be used (a low-order point)".into());
    }
    let key = derive(shared.as_bytes(), &eph_pub, to);
    let nonce = crate::vault::random_bytes::<12>();
    let plain = serde_json::to_vec(values).map_err(|x| x.to_string())?;
    let ct = ChaCha20Poly1305::new(Key::from_slice(&key)).encrypt(Nonce::from_slice(&nonce), Payload { msg: &plain, aad: &aad(to, &hb) }).map_err(|_| "encryption failed".to_string())?;
    let mut body = eph_pub.to_vec();
    body.extend_from_slice(&nonce);
    body.extend_from_slice(&ct);
    Ok(format!("{PREFIX}{}.{}", b64(&hb), b64(&body)))
}

/// A share opened: its header and its values.
pub type Opened = (Map<String, Value>, BTreeMap<String, String>);

type Parts = ((Vec<u8>, Map<String, Value>), Vec<u8>);

fn split(blob: &str) -> Result<Parts, String> {
    let rest = blob.trim().strip_prefix(PREFIX).ok_or("that is not a Forge key share (it starts with forge-keys:)")?;
    let (h, b) = rest.split_once('.').ok_or("that key share is cut short")?;
    let hb = unb64(h).ok_or("that key share is damaged")?;
    let header: Map<String, Value> = serde_json::from_slice(&hb).map_err(|_| "that key share is damaged".to_string())?;
    if header.get("v") != Some(&json!(1)) {
        return Err("that key share is from a newer Forge".into());
    }
    let body = unb64(b).ok_or("that key share is damaged")?;
    if body.len() < 32 + 12 + 16 {
        return Err("that key share is cut short".into());
    }
    Ok(((hb, header), body))
}

/// Opens a blob with `me` (this Forge's secret): the header and the values.
pub fn open_with(me: &StaticSecret, blob: &str) -> Result<Opened, String> {
    let ((hb, header), body) = split(blob)?;
    let to = *PublicKey::from(me).as_bytes();
    if header.get("to").and_then(|v| v.as_str()) != Some(fingerprint(&to).as_str()) {
        return Err("this key share was made for another Forge (its key fingerprint is not yours)".into());
    }
    let eph: [u8; 32] = body[..32].try_into().expect("32");
    let shared = me.diffie_hellman(&PublicKey::from(eph));
    if !shared.was_contributory() {
        return Err("that key share is damaged".into());
    }
    let key = derive(shared.as_bytes(), &eph, &to);
    let plain = ChaCha20Poly1305::new(Key::from_slice(&key))
        .decrypt(Nonce::from_slice(&body[32..44]), Payload { msg: &body[44..], aad: &aad(&to, &hb) })
        .map_err(|_| "this key share can't be opened: it was changed, or made for another Forge".to_string())?;
    let values: BTreeMap<String, String> = serde_json::from_slice(&plain).map_err(|_| "that key share is damaged".to_string())?;
    if let Some(bad) = values.keys().find(|k| !crate::vault::valid_name(k)) {
        return Err(format!("that key share holds a bad name: {bad}"));
    }
    Ok((header, values))
}

/// The person's "Share keys": an environment's values of a project, sealed to a teammate's key. Returns the blob
/// and the names in it (never the values).
pub fn share(e: &Engine, project: &str, env: &str, to: &str, names: Option<&[String]>) -> Result<Value, String> {
    let p = e.project(project)?;
    let to = parse_public(to)?;
    if to == public(e)? {
        return Err("that is this Forge's own key: paste your teammate's".into());
    }
    let mut values = e.vault.values(&e.vault_owner(&p.id), env)?;
    if let Some(keep) = names {
        values.retain(|k, _| keep.iter().any(|n| n == k));
    }
    if values.is_empty() {
        return Err(format!("{} has no keys in {env} to share", p.name));
    }
    let mut h = Map::new();
    h.insert("project".into(), json!(p.name));
    h.insert("env".into(), json!(env));
    h.insert("from".into(), json!(crate::engine::my_name(e)));
    h.insert("names".into(), json!(values.keys().collect::<Vec<_>>()));
    h.insert("at".into(), json!(crate::store::now()));
    let blob = seal_to(&to, &h, &values)?;
    e.store.add_event("team.keys-shared", Some(&p.id), Some(&fingerprint(&to)), &format!("{} key(s) of {env} sealed for {}", values.len(), fingerprint(&to)));
    Ok(json!({"blob": blob, "names": values.keys().collect::<Vec<_>>(), "to": fingerprint(&to)}))
}

/// What a blob holds (opened here, names only): to show before importing.
pub fn peek(e: &Engine, blob: &str) -> Result<Value, String> {
    let (h, values) = open_with(&secret(e)?, blob)?;
    let guess = h.get("project").and_then(|v| v.as_str()).and_then(|n| e.store.projects().into_iter().find(|p| p.name == n)).map(|p| p.id);
    Ok(json!({"header": h, "names": values.keys().collect::<Vec<_>>(), "project": guess}))
}

/// The person's import: every value of the blob into `project`'s vault, in `env` (default: the blob's).
pub fn import(e: &Engine, blob: &str, project: &str, env: Option<&str>) -> Result<Value, String> {
    let p = e.project(project)?;
    let (h, values) = open_with(&secret(e)?, blob)?;
    let env = env.filter(|s| !s.is_empty()).or_else(|| h.get("env").and_then(|v| v.as_str())).unwrap_or("dev").to_string();
    let owner = e.vault_owner(&p.id);
    for (k, v) in &values {
        e.vault.set(&owner, &env, k, v)?;
        e.secret_given(&p.id, k);
    }
    let from = h.get("from").and_then(|v| v.as_str()).unwrap_or("a teammate");
    e.store.add_event("team.keys-imported", Some(&p.id), None, &format!("{} key(s) from {from} into {env}", values.len()));
    e.bump();
    Ok(json!({"imported": values.keys().collect::<Vec<_>>(), "env": env, "project": p.id}))
}
