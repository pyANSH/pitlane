//! Paired phones: one-time pairing codes (shown as a QR code in the window), a key per phone (only its SHA-256 is
//! stored), revocation, and the phone's PIN that allowing a `here_only` approval from the phone needs (PBKDF2, five
//! tries then a 15 minute lock).

use crate::engine::Engine;
use crate::packages::team::keys::{b64, unb64};
use ring::{digest, pbkdf2};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::sync::Mutex;

/// How long a pairing code works.
pub const PAIR_TTL_MS: i64 = 10 * 60_000;

pub fn sha256_hex(b: &[u8]) -> String {
    crate::vault::hex(digest::digest(&digest::SHA256, b).as_ref())
}

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    pub last_seen: Option<i64>,
    pub pin: Option<String>,
}

impl Device {
    /// What the window and the phone see (never the key or the PIN hash).
    pub fn view(&self) -> Value {
        json!({
            "id": self.id, "name": self.name, "createdAt": self.created_at, "lastSeen": self.last_seen,
            "unlock": if self.pin.is_some() { "pin" } else { "none" },
        })
    }
}

const COLS: &str = "id, name, created_at, last_seen, pin";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Device> {
    Ok(Device {
        id: r.get(0)?,
        name: r.get(1)?,
        created_at: r.get(2)?,
        last_seen: r.get(3)?,
        pin: r.get(4)?,
    })
}

/// Paired phones that are not revoked.
pub fn list(e: &Engine) -> Vec<Device> {
    e.store
        .with(|c| {
            let mut st = c.prepare(&format!("SELECT {COLS} FROM phone_devices WHERE revoked_at IS NULL ORDER BY created_at"))?;
            st.query_map([], row)?.collect()
        })
        .unwrap_or_default()
}

pub fn get(e: &Engine, id: &str) -> Option<Device> {
    e.store.with(|c| c.query_row(&format!("SELECT {COLS} FROM phone_devices WHERE id=? AND revoked_at IS NULL"), [id], row).optional()).ok().flatten()
}

// pairing -------------------------------------------------------------------------------------------------------------

/// A new one-time pairing code (the window puts it in the QR code's URL fragment, so it is never in a request
/// line). Older unused codes stop working: one code at a time.
pub fn pair_start(e: &Engine) -> Result<(String, i64), String> {
    let token = crate::vault::hex(&crate::vault::random_bytes::<16>());
    let now = crate::store::now();
    e.store.with(|c| {
        c.execute("DELETE FROM phone_pairings WHERE used_at IS NULL", [])?;
        c.execute("INSERT INTO phone_pairings(token_hash, created_at, expires_at) VALUES(?, ?, ?)", params![sha256_hex(token.as_bytes()), now, now + PAIR_TTL_MS])
    })?;
    Ok((token, now + PAIR_TTL_MS))
}

/// The phone turns a pairing code into its own key (once). Returns (device, key).
pub fn pair_finish(e: &Engine, token: &str, name: &str) -> Result<(Device, String), String> {
    let now = crate::store::now();
    let h = sha256_hex(token.trim().as_bytes());
    let ok = e.store.with(|c| c.execute("UPDATE phone_pairings SET used_at=? WHERE token_hash=? AND used_at IS NULL AND expires_at > ?", params![now, h, now]))?;
    if ok != 1 {
        return Err("This pairing code has expired or was used already. Show a new one in Forge (Settings > Phone).".into());
    }
    let key = crate::vault::hex(&crate::vault::random_bytes::<32>());
    let id = format!("ph{}", crate::vault::hex(&crate::vault::random_bytes::<5>()));
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(40).collect();
    let name = if name.is_empty() { "Phone".to_string() } else { name };
    e.store.with(|c| c.execute("INSERT INTO phone_devices(id, name, key_hash, created_at, last_seen) VALUES(?, ?, ?, ?, ?)", params![id, name, sha256_hex(key.as_bytes()), now, now]))?;
    e.store.add_event("phone.paired", None, Some(&format!("phone:{id}")), &format!("Phone \"{name}\" paired"));
    e.bump();
    Ok((get(e, &id).ok_or("pairing failed")?, key))
}

/// The phone a key belongs to (not revoked); notes when it was last seen (at most once a minute).
pub fn auth(e: &Engine, key: &str) -> Option<Device> {
    if key.len() != 64 {
        return None;
    }
    let h = sha256_hex(key.as_bytes());
    let d = e.store.with(|c| c.query_row(&format!("SELECT {COLS} FROM phone_devices WHERE key_hash=? AND revoked_at IS NULL"), [&h], row).optional()).ok().flatten()?;
    let now = crate::store::now();
    if d.last_seen.is_none_or(|t| now - t > 60_000) {
        let _ = e.store.with(|c| c.execute("UPDATE phone_devices SET last_seen=? WHERE id=?", params![now, d.id]));
    }
    Some(d)
}

/// Revokes a phone: its key stops working at once (an open alert stream ends within seconds).
pub fn revoke(e: &Engine, id: &str) -> Result<(), String> {
    let n = e.store.with(|c| c.execute("UPDATE phone_devices SET revoked_at=?, push=NULL WHERE id=? AND revoked_at IS NULL", params![crate::store::now(), id]))?;
    if n == 0 {
        return Err(format!("no paired phone {id}"));
    }
    e.store.add_event("phone.revoked", None, Some(&format!("phone:{id}")), "Phone revoked");
    e.bump();
    Ok(())
}

// PIN -----------------------------------------------------------------------------------------------------------------

const PIN_ROUNDS: u32 = 100_000;

fn pin_hash(salt: &[u8], pin: &str) -> Vec<u8> {
    let mut out = [0u8; 32];
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(PIN_ROUNDS).unwrap(), salt, pin.as_bytes(), &mut out);
    out.to_vec()
}

pub fn valid_pin(pin: &str) -> bool {
    (4..=12).contains(&pin.len()) && pin.chars().all(|c| c.is_ascii_digit())
}

/// Sets the phone's PIN (the first time, or with the old one).
pub fn set_pin(e: &Engine, d: &Device, pin: &str, old: Option<&str>) -> Result<(), String> {
    if !valid_pin(pin) {
        return Err("A PIN is 4 to 12 digits.".into());
    }
    if d.pin.is_some() {
        check_pin(e, d, old.unwrap_or(""))?;
    }
    let salt: [u8; 16] = crate::vault::random_bytes();
    let v = format!("{}:{}", b64(&salt), b64(&pin_hash(&salt, pin)));
    e.store.with(|c| c.execute("UPDATE phone_devices SET pin=? WHERE id=?", params![v, d.id])).map(|_| ())
}

static PIN_FAILS: Mutex<Option<HashMap<String, (u32, i64)>>> = Mutex::new(None);

pub fn check_pin(_e: &Engine, d: &Device, pin: &str) -> Result<(), String> {
    let now = crate::store::now();
    let mut g = PIN_FAILS.lock().unwrap();
    let fails = g.get_or_insert_with(HashMap::new);
    if let Some((n, at)) = fails.get(&d.id)
        && *n >= 5
        && now - at < 15 * 60_000
    {
        return Err("Too many wrong PINs: try again in 15 minutes.".into());
    }
    let Some((salt, want)) = d.pin.as_deref().and_then(|p| p.split_once(':')) else { return Err("This phone has no PIN yet.".into()) };
    let (Some(salt), Some(want)) = (unb64(salt), unb64(want)) else { return Err("This phone's PIN is damaged: set it again.".into()) };
    if pbkdf2::verify(pbkdf2::PBKDF2_HMAC_SHA256, NonZeroU32::new(PIN_ROUNDS).unwrap(), &salt, pin.as_bytes(), &want).is_ok() {
        fails.remove(&d.id);
        return Ok(());
    }
    let e = fails.entry(d.id.clone()).or_insert((0, now));
    *e = (e.0 + 1, now);
    Err("Wrong PIN.".into())
}
