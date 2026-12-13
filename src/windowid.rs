//! The Forge window's identity, and the engine's proof of which engine it is (docs/audit/FIX-PLAN.md 1.3, R8).
//!
//! **The window signs; the engine only verifies.** The window owns an Ed25519 key pair whose private half never
//! enters the engine's data folder (Windows: `%LOCALAPPDATA%\Forge\window-id.bin`, wrapped with DPAPI for the user;
//! elsewhere an owner-only file in the user's config folder, which is no stronger than a key file and the docs say
//! so). The engine keeps only the public half, as the setting `window.pin`. Every request of the window carries
//! `X-Forge-Window: v2.<ms>.<nonce>.<signature>` over a fixed label, the engine's run id, the method, the path with
//! its query, the SHA-256 of the body bytes, the time and the nonce. The engine checks the pin, a 60 second window
//! and that the nonce is new: a captured request can't be replayed, changed, or sent to another engine.
//!
//! **Enrolment** (`POST /api/window/enroll`) sets the pin when there is none and the request proves it holds this
//! run's one-time enrol secret, or when the request is signed by the current pin (rotation). The window makes the
//! secret and hands it to the engine it starts on the engine's stdin (`forge daemon --enrol-stdin`, REVIEW-2 N2): the
//! engine never prints it, so no log, file, port or redirected stdout holds it, and an engine started any other way
//! (`forge mcp`, the CLI, autostart, a person typing `forge daemon`) has none and can't be enrolled with. The enrol
//! body carries an HMAC of the enrol message (run and new key) under the secret, never the secret itself, so a relay
//! that sees the body can't enrol another key with it. A window that finds a running engine with no pin and no secret
//! restarts it (or asks the person when apps run). Each change records an event. `forge window reset` (Take back)
//! clears the pin.
//!
//! What this can't stop (tier 2 in `docs/audit/RANKED.md`): a program of the same user that stops the engine, clears
//! the pin and starts `forge daemon --enrol-stdin` itself holds a secret it chose and enrols its own key. That is made
//! loud, not impossible: the hook refuses `forge window reset` and `forge daemon` to agents (advice), each step
//! records an event, and the real window's next request (its state feed polls all the time) finds "trusts a
//! different window" and shows Take back.
//!
//! **Clocks.** The signed hello answer carries the engine's time; the window signs with that offset (WSL's clock
//! lags the host after sleep), and a 401 that says `clock` makes it say hello again.
//!
//! **The engine proves which engine it is.** Each run has a run id and an Ed25519 key, in memory only. The window
//! learns them over a channel it controls, never from the port: the line `forge daemon` prints on the pipe of the
//! window that started it, or `forge engine-id`, which asks the engine over a local socket (Unix) or named pipe
//! (Windows) in the data folder and checks the other end is the process holding `engine.lock`. Then
//! `POST /api/window/hello` with a nonce: whatever answers must sign it with that key, so a fake server on a port
//! fails. A hello signed by the pinned window also opens a session: both sides' X25519 keys give a shared key, and
//! the window seals its request bodies to it (`open_body`), so a relay in between sees ciphertext only.
//!
//! Since 3.4.1 enforcement is on (`authority::REQUIRE_TOKEN`): the per-run `window.key` of 3.3.x/3.4.0 is neither
//! written nor accepted, and a window whose engine can't prove itself trusts nothing there (no fallback).

use crate::authority::Caller;
use crate::engine::Engine;
use ring::rand::SystemRandom;
use ring::signature::{self, Ed25519KeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tiny_http::Method;

pub const HEADER: &str = crate::api::WINDOW_KEY_HEADER;
/// The setting that holds the pinned window's public key.
pub const PIN_SETTING: &str = "window.pin";
/// How far the window's clock may be from the engine's.
const SKEW_MS: i64 = 60_000;
/// The start of the line `forge daemon` prints on its pipe.
pub const ANNOUNCE: &str = "FORGE-ENGINE ";
/// At most this many open sealing sessions per engine run (only the pinned window opens them).
const SESSIONS: usize = 8;
/// The start of `open_body`'s refusal when a sealed body isn't for this engine run (the window says hello again).
pub const SEALED_ELSEWHERE: &str = "This request was sealed for another Forge engine";
pub const OTHER_WINDOW: &str = "This engine trusts a different window. If you didn't do this, another program took the controls.";

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

// encoding --------------------------------------------------------------------------------------------------------------

/// base64url without padding.
pub fn b64(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut s = String::with_capacity(b.len() * 4 / 3 + 2);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            s.push(A[(n >> (18 - 6 * i)) as usize & 63] as char);
        }
    }
    s
}

/// base64url without padding (as `b64` writes it).
pub fn unb64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

fn sha256(b: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, b);
    let mut o = [0u8; 32];
    o.copy_from_slice(d.as_ref());
    o
}

fn verify_sig(public: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    public.len() == 32 && signature::UnparsedPublicKey::new(&signature::ED25519, public).verify(msg, sig).is_ok()
}

// what is signed ----------------------------------------------------------------------------------------------------------

/// What the window signs for one request.
pub fn request_message(run: &str, method: &str, url: &str, body: &[u8], ts: i64, nonce: &str) -> Vec<u8> {
    format!("forge-window-v2\n{run}\n{method}\n{url}\n{}\n{ts}\n{nonce}", crate::vault::hex(&sha256(body))).into_bytes()
}

/// What the engine signs in its hello answer (`now`: the engine's clock, ms).
fn hello_message(run: &str, nonce: &str, wkx: &str, ekx: &str, sid: &str, pin: &str, now: i64) -> Vec<u8> {
    format!("forge-engine-hello-v2\n{run}\n{nonce}\n{wkx}\n{ekx}\n{sid}\n{pin}\n{now}").into_bytes()
}

/// What the engine signs in its identity channel's answer (REVIEW-2 N4): whether a window is pinned and how much runs,
/// at its time `at` (ms). The window acts on these by itself (an idle engine with no pin is restarted from the window)
/// only when they are signed by the run key that just passed the hello, and fresh.
fn state_message(run: &str, port: u16, pid: u32, pinned: bool, busy: u32, at: i64) -> Vec<u8> {
    format!("forge-engine-state-v1\n{run}\n{port}\n{pid}\n{pinned}\n{busy}\n{at}").into_bytes()
}

/// How old a signed identity-channel answer may be (by the engine's clock, as the hello measured it) for the window
/// to act on it by itself. The WSL path starts `wsl.exe`, which can take a few seconds.
pub const STATE_FRESH_MS: i64 = 20_000;

/// What a window signs to show it holds the key it enrols.
fn enroll_message(run: &str, key: &str) -> Vec<u8> {
    format!("forge-window-enroll-v1\n{run}\n{key}").into_bytes()
}

fn seal_key(shared: &[u8], run: &str, sid: &str, nonce: &str) -> [u8; 32] {
    let mut m = b"forge-seal-v1\n".to_vec();
    m.extend_from_slice(shared);
    m.extend_from_slice(format!("\n{run}\n{sid}\n{nonce}").as_bytes());
    sha256(&m)
}

fn seal_aad(run: &str, sid: &str) -> String {
    format!("forge-seal-v1\n{run}\n{sid}")
}

/// A sealing session between the window and one engine run.
#[derive(Clone)]
pub struct Session {
    pub sid: String,
    key: [u8; 32],
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Session({})", self.sid)
    }
}

/// `body` (JSON bytes) sealed for `run`: `{"sealed": {...}}`, what `open_body` opens.
pub fn seal(s: &Session, run: &str, body: &[u8]) -> Value {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
    let n: [u8; 12] = crate::vault::random_bytes();
    let aad = seal_aad(run, &s.sid);
    let c = ChaCha20Poly1305::new(Key::from_slice(&s.key)).encrypt(Nonce::from_slice(&n), Payload { msg: body, aad: aad.as_bytes() }).unwrap_or_default();
    json!({"sealed": {"v": 1, "s": s.sid, "n": b64(&n), "c": b64(&c)}})
}

fn unseal(key: &[u8; 32], run: &str, sid: &str, sealed: &Value) -> Result<Value, String> {
    use chacha20poly1305::aead::{Aead, KeyInit, Payload};
    use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
    let bad = || format!("{SEALED_ELSEWHERE}, or it was changed on the way.");
    let n = sealed["n"].as_str().and_then(unb64).filter(|n| n.len() == 12).ok_or_else(bad)?;
    let c = sealed["c"].as_str().and_then(unb64).ok_or_else(bad)?;
    let aad = seal_aad(run, sid);
    let plain = ChaCha20Poly1305::new(Key::from_slice(key)).decrypt(Nonce::from_slice(&n), Payload { msg: &c, aad: aad.as_bytes() }).map_err(|_| bad())?;
    if plain.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(&plain).map_err(|x| format!("the body is not valid JSON: {x}"))
}

// the engine's side ----------------------------------------------------------------------------------------------------

/// Who the engine is, for this run: what the window checks the hello against.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineId {
    pub run: String,
    /// The run's Ed25519 public key (base64url).
    pub key: String,
    pub port: u16,
    pub pid: u32,
    /// The local socket's answer only (asked at that moment): a window is pinned. None in the announce line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    /// The local socket's answer only: how many apps and deploys run (a restart would stop them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub busy: Option<u32>,
    /// The local socket's answer only: the engine's time when it answered (ms), signed with `pinned` and `busy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    /// The run key's signature over `pinned`, `busy` and `at` (`state_message`). Engines before 3.6 send none: the
    /// window then can't confirm them and asks the person instead of acting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sig: Option<String>,
}

impl EngineId {
    /// `pinned` and `busy`, when the run key `key` (the one the hello just proved on the port) signed them for this
    /// run, port and pid, at most `STATE_FRESH_MS` from `engine_now` (the engine's clock as the window knows it).
    /// None: not signed (an older engine), signed by another key, or stale: the window can't confirm them.
    pub fn verified_state(&self, key: &str, engine_now: i64) -> Option<(bool, u32)> {
        let (pinned, busy, at) = (self.pinned?, self.busy?, self.at?);
        let sig = unb64(self.sig.as_deref()?)?;
        let public = unb64(key)?;
        if (engine_now - at).abs() > STATE_FRESH_MS || !verify_sig(&public, &state_message(&self.run, self.port, self.pid, pinned, busy, at), &sig) {
            return None;
        }
        Some((pinned, busy))
    }
}

/// What `forge daemon` prints on its spawn pipe: its identity and this run's one-time enrol secret.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announced {
    #[serde(flatten)]
    pub id: EngineId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrol: Option<String>,
}

struct Run {
    id: String,
    pair: Ed25519KeyPair,
    /// Nonces seen in the last two minutes, with their time.
    nonces: Mutex<HashMap<String, i64>>,
    sessions: Mutex<VecDeque<(String, [u8; 32])>>,
    /// The one-time secret a first enrolment needs (the window that started the engine handed it over on stdin); None
    /// when no window did, and once used. Tests' in-process runs have one, as if a window had started them.
    enrol: Mutex<Option<String>>,
}

impl Run {
    fn new() -> Run {
        let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).expect("OS random source");
        Run {
            id: b64(&crate::vault::random_bytes::<12>()),
            pair: Ed25519KeyPair::from_pkcs8(doc.as_ref()).expect("a key ring just made"),
            nonces: Default::default(),
            sessions: Default::default(),
            enrol: Mutex::new(if cfg!(test) { Some(new_enrol_secret()) } else { None }),
        }
    }

    fn public(&self) -> String {
        b64(self.pair.public_key().as_ref())
    }

    /// Records a nonce; false when it was seen already.
    fn fresh_nonce(&self, nonce: &str, now: i64) -> bool {
        let mut g = self.nonces.lock().unwrap();
        if g.len() > 2048 {
            g.retain(|_, t| now - *t < 2 * SKEW_MS + 1000);
        }
        if g.len() > 200_000 || g.contains_key(nonce) {
            return false;
        }
        g.insert(nonce.to_string(), now);
        true
    }

    fn session(&self, sid: &str) -> Option<[u8; 32]> {
        self.sessions.lock().unwrap().iter().find(|(s, _)| crate::vault::same_secret(s, sid)).map(|x| x.1)
    }
}

/// Each engine's run identity, by data folder (tests run several engines in one process).
static RUNS: Mutex<BTreeMap<PathBuf, Arc<Run>>> = Mutex::new(BTreeMap::new());

fn run(e: &Engine) -> Arc<Run> {
    RUNS.lock().unwrap().entry(e.data.clone()).or_insert_with(|| Arc::new(Run::new())).clone()
}

/// This engine's identity on `port`.
pub fn identity(e: &Engine, port: u16) -> EngineId {
    let r = run(e);
    EngineId { run: r.id.clone(), key: r.public(), port, pid: std::process::id(), pinned: None, busy: None, at: None, sig: None }
}

/// What a restart of the engine would stop: running apps and deploys in progress.
fn busy_count(e: &Engine) -> u32 {
    (e.sup.running_count() + crate::ext::deploys::running_count(e)) as u32
}

/// `identity` with `pinned` and `busy` as of now, signed by the run key (`state_message`).
fn signed_state(e: &Engine, port: u16, pinned: bool, busy: u32) -> EngineId {
    let r = run(e);
    let at = now_ms();
    let id = identity(e, port);
    let sig = r.pair.sign(&state_message(&id.run, id.port, id.pid, pinned, busy, at));
    EngineId { pinned: Some(pinned), busy: Some(busy), at: Some(at), sig: Some(b64(sig.as_ref())), ..id }
}

/// Tests: what the identity channel would answer if `pinned` and `busy` were so (signed by the run key).
#[cfg(test)]
pub fn test_signed_state(e: &Engine, port: u16, pinned: bool, busy: u32) -> EngineId {
    signed_state(e, port, pinned, busy)
}

/// What the local socket answers right now: the identity, whether a window is pinned and how many apps run (a window
/// that can't enrol restarts an idle engine by itself, and asks first when apps run).
fn socket_answer(e: &Engine, port: u16) -> EngineId {
    signed_state(e, port, !matches!(pin(e), Pin::None), busy_count(e))
}

/// Tests: the enrol secret of the in-process engine run `run` (what its spawn pipe would have given the window).
#[cfg(test)]
pub fn test_secret_of(run_id: &str) -> Option<String> {
    RUNS.lock().unwrap().values().find(|r| r.id == run_id).and_then(|r| r.enrol.lock().unwrap().clone())
}

/// Tests: the line this engine's spawn pipe carries (identity and enrol secret), as the window that started it reads it.
#[cfg(test)]
pub fn test_announced(e: &Engine, port: u16) -> Announced {
    Announced { id: identity(e, port), enrol: run(e).enrol.lock().unwrap().clone() }
}

/// A new one-time enrol secret (what the window hands the engine it starts).
pub fn new_enrol_secret() -> String {
    b64(&crate::vault::random_bytes::<24>())
}

/// A secret as `new_enrol_secret` makes them (what `forge daemon --enrol-stdin` accepts).
pub fn valid_enrol_secret(s: &str) -> bool {
    s.len() == 32 && unb64(s).is_some_and(|b| b.len() == 24)
}

/// The enrol body's proof that the window holds the secret: HMAC-SHA256 of the enrol message (run, new key) under it.
fn enroll_mac(secret: &str, run: &str, key: &str) -> ring::hmac::Tag {
    ring::hmac::sign(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes()), &enroll_message(run, key))
}

/// At engine start (`forge daemon`): no other process of this user reads the engine's memory, a leftover
/// `window.key` goes, the identity channel opens (and is taken back if another program replaces it). `enrol`: the
/// one-time secret the window that started this engine handed over on stdin (`--enrol-stdin`), if any.
/// Returns the identity line to print on the spawn pipe (never the secret).
pub fn start(e: &Engine, port: u16, enrol: Option<String>) -> String {
    harden();
    let _ = std::fs::remove_file(e.data.join(crate::api::WINDOW_KEY_FILE));
    let e2 = e.clone();
    let answer: Answer = Arc::new(move || serde_json::to_string(&socket_answer(&e2, port)).unwrap_or_default());
    match serve_id(&e.data, answer.clone()) {
        Ok(bound) => guard(e, bound, answer),
        Err(m) => eprintln!("[forge] the engine's identity channel didn't open: {m}"),
    }
    let r = run(e);
    let enrol = enrol.filter(|s| valid_enrol_secret(s));
    if enrol.is_some() && matches!(pin(e), Pin::None) {
        e.store.add_event("window.enrol-open", None, None, "Forge's engine started with no trusted window and a one-time enrolment from the program that started it: the next window to enrol is trusted. If no Forge window was starting, another program may be taking the controls.");
    }
    *r.enrol.lock().unwrap() = enrol;
    announce_line(&Announced { id: identity(e, port), enrol: None })
}

/// Linux: other processes of this user can't attach to the engine or read its memory, its `/proc` files or the pipe
/// its enrol secret comes on. `forge daemon` calls it first thing (`start` again, for tests' engines).
pub fn harden_now() {
    harden();
}

pub fn announce_line(a: &Announced) -> String {
    format!("{ANNOUNCE}{}", serde_json::to_string(a).unwrap_or_default())
}

/// The identity (and enrol secret) in a line `forge daemon` printed (None: not that line).
pub fn parse_announce(line: &str) -> Option<Announced> {
    serde_json::from_str(line.trim().strip_prefix(ANNOUNCE.trim_end())?.trim()).ok()
}

/// What the identity channel answers each caller (computed per connection).
type Answer = Arc<dyn Fn() -> String + Send + Sync>;

/// Unix: every 2 s, the engine checks `engine.lock` and `engine.sock` are still its own. A program of this user that
/// replaces them (to serve its own identity with the real run id, REVIEW-1 M3) is undone and recorded, so the swap is
/// loud: the window's identity check sees the lock holder and the socket disagree, and the event log says so.
#[cfg(unix)]
fn guard(e: &Engine, bound: Bound, answer: Answer) {
    let (e, data) = (e.clone(), e.data.clone());
    std::thread::spawn(move || {
        let mut bound = bound;
        let (mut rebinds, mut said) = (0u32, None::<std::time::Instant>);
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let mut what = vec![];
            if crate::enginelock::reclaim(&data) {
                what.push("engine.lock");
            }
            if !bound.still_ours(&data) && rebinds < 50 {
                rebinds += 1;
                match serve_id(&data, answer.clone()) {
                    Ok(b) => bound = b,
                    Err(m) => eprintln!("[forge] the engine's identity channel didn't open again: {m}"),
                }
                what.push("engine.sock");
            }
            if !what.is_empty() && said.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                said = Some(std::time::Instant::now());
                let m = format!("Another program replaced Forge's {} while the engine ran; Forge took it back. If you didn't do this, a program on this computer tried to pose as Forge's engine.", what.join(" and "));
                eprintln!("[forge] {m}");
                e.store.add_event("engine.tamper", None, None, &m);
            }
        }
    });
}

/// Windows: the named pipe's first instance and the lock file (open without delete sharing) can't be replaced while
/// the engine holds them.
#[cfg(not(unix))]
fn guard(_: &Engine, _: Bound, _: Answer) {}

/// Linux: other processes of this user can't attach to the engine or read its memory (its run keys).
fn harden() {
    #[cfg(target_os = "linux")]
    // SAFETY: plain prctl on this process.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

enum Pin {
    None,
    Key(Vec<u8>),
    /// A pin that doesn't parse: someone wrote it; only `forge window reset` clears it.
    Bad,
}

fn pin(e: &Engine) -> Pin {
    match e.store.setting(PIN_SETTING) {
        None | Some(Value::Null) => Pin::None,
        Some(v) => v["key"].as_str().and_then(unb64).filter(|k| k.len() == 32).map(Pin::Key).unwrap_or(Pin::Bad),
    }
}

fn set_pin(e: &Engine, key: &str, why: &str) -> Result<(), String> {
    e.store.set_setting(PIN_SETTING, &json!({"key": key, "at": now_ms()}))?;
    e.store.add_event("window.pin", None, None, why);
    Ok(())
}

fn mark_present(e: &Engine) {
    let mut g = e.window.lock().unwrap();
    g.seen = Some(std::time::Instant::now());
    g.released = false;
}

/// The window's credential is valid for this request: a v2 signature by the pinned window (once). A plain key counts
/// only in a debug build's scripted run (`FORGE_TEST_WINDOW_KEY`) or a test (`api::test_window_here`).
pub fn verify_request(e: &Engine, p: &crate::api::Parts) -> bool {
    let Some(h) = p.window.map(str::trim).filter(|h| !h.is_empty()) else { return false };
    let Some(rest) = h.strip_prefix("v2.") else {
        return crate::api::window_accept(e, h);
    };
    let ok = verify_v2(e, p.method.as_str(), p.url, p.body, rest, now_ms());
    if ok {
        mark_present(e);
    }
    ok
}

/// Tests: the `X-Forge-Window` header of the window for one request to `e` (a test window key is enrolled first).
#[cfg(test)]
pub fn test_sign(e: &Engine, method: &str, url: &str, body: &[u8]) -> String {
    static KEY: std::sync::OnceLock<WindowKey> = std::sync::OnceLock::new();
    let k = KEY.get_or_init(WindowKey::generate);
    let r = run(e);
    if matches!(pin(e), Pin::None) {
        let _ = set_pin(e, &k.public(), "test window");
    }
    k.header(&r.id, method, url, body)
}

fn verify_v2(e: &Engine, method: &str, url: &str, body: &[u8], rest: &str, now: i64) -> bool {
    let Pin::Key(public) = pin(e) else { return false };
    let mut it = rest.split('.');
    let (Some(ts), Some(nonce), Some(sig), None) = (it.next(), it.next(), it.next(), it.next()) else { return false };
    let Ok(ts) = ts.parse::<i64>() else { return false };
    if (now - ts).abs() > SKEW_MS || !(16..=64).contains(&nonce.len()) || unb64(nonce).is_none() {
        return false;
    }
    let Some(sig) = unb64(sig) else { return false };
    let r = run(e);
    verify_sig(&public, &request_message(&r.id, method, url, body, ts, nonce), &sig) && r.fresh_nonce(nonce, now)
}

/// The body as routes see it: a sealed one (`{"sealed": ...}`) opened with its session, anything else as it came.
pub fn open_body(e: &Engine, b: Value) -> Result<Value, String> {
    let sealed = match &b {
        Value::Object(m) if m.len() == 1 && m.get("sealed").is_some_and(Value::is_object) => &m["sealed"],
        _ => return Ok(b),
    };
    let sid = sealed["s"].as_str().unwrap_or("");
    let r = run(e);
    let key = r.session(sid).ok_or_else(|| format!("{SEALED_ELSEWHERE}, or an earlier run of this one."))?;
    unseal(&key, &r.id, sid, sealed)
}

/// Window routes that answer before the route table: the engine's proof (anyone may ask an engine who it is) and
/// enrolment (it checks the key itself).
pub fn open_route(m: &Method, seg: &[&str]) -> bool {
    matches!((m, seg), (Method::Post, ["api", "window", "hello" | "enroll"]))
}

/// `/api/window/*`. `c`: the caller `api::handle` found; `header`: the window header it came with.
pub fn route(e: &Engine, m: &Method, seg: &[&str], raw: &[u8], c: &Caller, header: Option<&str>) -> (u16, Value) {
    // Signed by the pinned window (not the old key): what hello and rotation need.
    let signed = *c == Caller::Window && header.is_some_and(|h| h.trim().starts_with("v2."));
    let body = || serde_json::from_slice::<Value>(raw).unwrap_or(json!({}));
    match (m, seg) {
        (Method::Post, ["api", "window", "hello"]) => hello(e, &body(), signed),
        (Method::Post, ["api", "window", "enroll"]) => enroll(e, &body(), signed),
        _ if *c != Caller::Window => (403, json!({"error": "Only the Forge window can do this.", "window": true})),
        // The window closes: the next one may take the controls at once.
        (Method::Post, ["api", "window", "release"]) => {
            e.window.lock().unwrap().released = true;
            (200, json!({"ok": true}))
        }
        // The person used the window (at most every 30 s): nothing listens any more, the route stays for older windows.
        (Method::Post, ["api", "window", "input"]) => (200, json!({"ok": true})),
        // The window restarted an engine with no pin that another program had started (REVIEW-2 N4): recorded, and
        // the window's "another program took the controls" notice shows it.
        (Method::Post, ["api", "window", "repaired"]) => {
            e.store.add_event("window.repaired", None, None, "Forge's engine trusted no window and another program had started it: the Forge window restarted it by itself and is trusted again. If you didn't clear the trusted window (`forge window reset`), another program did.");
            e.window.lock().unwrap().taken = Some(now_ms());
            (200, json!({"ok": true}))
        }
        (Method::Get, ["api", "window"]) => {
            let taken = e.window.lock().unwrap().taken.take();
            (200, json!({"ok": true, "taken": taken, "pinned": !matches!(pin(e), Pin::None)}))
        }
        _ => (403, json!({"error": "Only the Forge window can do this.", "window": true})),
    }
}

/// The engine signs the window's nonce with its run key. Signed by the pinned window, it also opens a session.
fn hello(e: &Engine, b: &Value, signed: bool) -> (u16, Value) {
    let nonce = b["nonce"].as_str().unwrap_or("");
    if !(16..=128).contains(&nonce.len()) || unb64(nonce).is_none() {
        return (400, json!({"error": "a hello needs a nonce"}));
    }
    let wkx = b["kx"].as_str().unwrap_or("");
    let r = run(e);
    // No pin: "other" as well (whoever asks learns nothing about whether a first enrolment is open; a window holding
    // this run's enrol secret enrols on any answer that isn't "match").
    let pin = match pin(e) {
        Pin::Key(_) if signed => "match",
        _ => "other",
    };
    let now = now_ms();
    let (mut ekx, mut sid) = (String::new(), String::new());
    if pin == "match"
        && let Some(peer) = unb64(wkx).filter(|k| k.len() == 32)
    {
        use ring::agreement::{EphemeralPrivateKey, UnparsedPublicKey, X25519, agree_ephemeral};
        let rng = SystemRandom::new();
        if let Ok(mine) = EphemeralPrivateKey::generate(&X25519, &rng)
            && let Ok(public) = mine.compute_public_key()
        {
            let s = b64(&crate::vault::random_bytes::<12>());
            if let Ok(key) = agree_ephemeral(mine, &UnparsedPublicKey::new(&X25519, &peer), |shared| seal_key(shared, &r.id, &s, nonce)) {
                let mut g = r.sessions.lock().unwrap();
                g.push_back((s.clone(), key));
                while g.len() > SESSIONS {
                    g.pop_front();
                }
                ekx = b64(public.as_ref());
                sid = s;
            }
        }
    }
    let sig = r.pair.sign(&hello_message(&r.id, nonce, wkx, &ekx, &sid, pin, now));
    (200, json!({"run": r.id, "key": r.public(), "kx": ekx, "sid": sid, "pin": pin, "now": now, "sig": b64(sig.as_ref()), "version": env!("CARGO_PKG_VERSION")}))
}

/// A first enrolment without this run's enrol secret.
pub const NEEDS_SECRET: &str = "Only the Forge window that started this engine can become its trusted window. Open the Forge window: it restarts the engine and enrols.";

/// The request's window signature is out of the time window (the window's clock is off from the engine's): the 401
/// says `clock`, and the window says hello again to learn the engine's time.
pub fn clock_off(header: Option<&str>) -> bool {
    let Some(ts) = header.and_then(|h| h.trim().strip_prefix("v2.")).and_then(|r| r.split('.').next()).and_then(|t| t.parse::<i64>().ok()) else { return false };
    (now_ms() - ts).abs() > SKEW_MS
}

/// Sets the pin: when there is none and the body proves this run's enrol secret (an HMAC under it; only the window
/// that started the engine has it), or signed by the current one (rotation). The body proves the new key is held.
fn enroll(e: &Engine, b: &Value, signed: bool) -> (u16, Value) {
    let key = b["key"].as_str().unwrap_or("");
    let Some(public) = unb64(key).filter(|k| k.len() == 32) else { return (400, json!({"error": "an enrolment needs the window's public key"})) };
    let r = run(e);
    if !b["proof"].as_str().and_then(unb64).is_some_and(|s| verify_sig(&public, &enroll_message(&r.id, key), &s)) {
        return (400, json!({"error": "the enrolment's proof doesn't match its key"}));
    }
    let set = match pin(e) {
        Pin::Key(k) if k == public => return (200, json!({"ok": true, "pinned": true})),
        Pin::None => {
            let mac = b["mac"].as_str().and_then(unb64).unwrap_or_default();
            // Held while the pin is written: one secret, one enrolment.
            let mut g = r.enrol.lock().unwrap();
            let proven = g.as_deref().is_some_and(|s| ring::hmac::verify(&ring::hmac::Key::new(ring::hmac::HMAC_SHA256, s.as_bytes()), &enroll_message(&r.id, key), &mac).is_ok());
            if mac.is_empty() || !proven {
                return (403, json!({"error": NEEDS_SECRET, "code": "needs-secret", "window": true}));
            }
            let set = set_pin(e, key, "A Forge window was trusted: the program that started the engine with a one-time enrolment (normally the Forge window, after a first start or a reset).");
            if set.is_ok() {
                *g = None;
            }
            set
        }
        _ if signed => set_pin(e, key, "The Forge window changed its key (signed by the old one)."),
        _ => return (403, json!({"error": OTHER_WINDOW, "code": "other-window", "window": true})),
    };
    match set {
        Ok(()) => {
            mark_present(e);
            (200, json!({"ok": true, "pinned": true}))
        }
        Err(m) => (500, json!({"error": m})),
    }
}

/// `forge window reset`: forgets the pinned window, so the next window to start is trusted. Refuses while an engine
/// runs unless `stop` (the window's Take back): then the engine is stopped first.
pub fn reset(data: &Path, stop: bool) -> Result<bool, String> {
    if crate::enginelock::engine_up(data) {
        if !stop {
            return Err("Forge's engine is running. Stop it first (`forge shutdown`), or use Take back in the Forge window.".into());
        }
        crate::enginelock::stop(data, Duration::from_secs(20))?;
    }
    let store = crate::store::Store::open(&data.join("forge.db"))?;
    let had = store.setting(PIN_SETTING).is_some();
    store.delete_setting(PIN_SETTING)?;
    if had {
        store.add_event("window.pin", None, None, "The trusted Forge window was cleared (`forge window reset`, or Take back in the window): the next window to start the engine is trusted. If you didn't do this, another program tried to take the controls.");
    }
    Ok(had)
}

// the identity channel: a local socket (Unix) or named pipe (Windows) in the data folder ------------------------------

/// `<data>/engine.sock`. A Unix socket's path must fit in `sun_path` (108 bytes on Linux, 104 on macOS): a deep data
/// folder (a long home, `FORGE_HOME`, `XDG_DATA_HOME`) gets a short one in this user's own runtime folder instead,
/// named after the data folder, so the engine can still bind it and a window opened later can still check it.
#[cfg(unix)]
fn socket_path(data: &Path) -> PathBuf {
    let p = data.join("engine.sock");
    if p.as_os_str().len() <= SOCKET_PATH_MAX {
        return p;
    }
    short_socket_dir().map(|d| d.join(short_socket_name(data))).unwrap_or(p)
}

#[cfg(unix)]
const SOCKET_PATH_MAX: usize = 100;

/// `engine-<16 hex of the data folder's SHA-256>.sock`.
#[cfg(unix)]
fn short_socket_name(data: &Path) -> String {
    let h = crate::hash::sha256(data.as_os_str().as_encoded_bytes());
    format!("engine-{}.sock", h[..8].iter().map(|b| format!("{b:02x}")).collect::<String>())
}

/// `$XDG_RUNTIME_DIR/forge` or `/tmp/forge-<uid>`: made 0700 and only used when it is a real folder of this user that
/// nobody else can write (never a link), so another user can't plant or replace the socket.
#[cfg(unix)]
fn short_socket_dir() -> Option<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    // SAFETY: geteuid has no failure mode.
    let me = unsafe { libc::geteuid() };
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_absolute() && d.is_dir());
    let dir = match base {
        Some(b) => b.join("forge"),
        None => PathBuf::from(format!("/tmp/forge-{me}")),
    };
    let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
    let m = std::fs::symlink_metadata(&dir).ok()?;
    let ok = m.is_dir() && m.uid() == me && m.mode() & 0o077 == 0;
    (ok && dir.join("x").as_os_str().len() + 30 <= SOCKET_PATH_MAX).then_some(dir)
}

/// The pid and uid at the other end of a Unix socket.
#[cfg(unix)]
fn peer(fd: std::os::fd::RawFd) -> Option<(u32, Option<u32>)> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut c = libc::ucred { pid: 0, uid: 0, gid: 0 };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: getsockopt fills `c` up to `len`.
        let r = unsafe { libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, &mut c as *mut _ as *mut libc::c_void, &mut len) };
        (r == 0).then_some((c.uid, Some(c.pid as u32)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let (mut uid, mut gid) = (0, 0);
        // SAFETY: getpeereid fills both.
        if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
            return None;
        }
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let pid = {
            let mut pid: libc::pid_t = 0;
            let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
            // SAFETY: getsockopt fills `pid` up to `len`.
            let r = unsafe { libc::getsockopt(fd, libc::SOL_LOCAL, libc::LOCAL_PEERPID, &mut pid as *mut _ as *mut libc::c_void, &mut len) };
            (r == 0).then_some(pid as u32)
        };
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let pid = None;
        Some((uid, pid))
    }
}

/// The socket the engine bound: its inode, to tell when another program replaced the file.
#[cfg(unix)]
struct Bound(u64, u64);

#[cfg(unix)]
impl Bound {
    fn still_ours(&self, data: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(socket_path(data)).is_ok_and(|m| (m.dev(), m.ino()) == (self.0, self.1))
    }
}

#[cfg(not(unix))]
struct Bound;

#[cfg(unix)]
fn serve_id(data: &Path, answer: Answer) -> Result<Bound, String> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let path = socket_path(data);
    let _ = std::fs::remove_file(&path);
    let l = std::os::unix::net::UnixListener::bind(&path).map_err(|x| format!("{}: {x}", path.display()))?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    let m = std::fs::symlink_metadata(&path).map_err(|x| format!("{}: {x}", path.display()))?;
    // SAFETY: geteuid has no failure mode.
    let me = unsafe { libc::geteuid() };
    std::thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            if peer(s.as_raw_fd()).is_some_and(|(uid, _)| uid == me) {
                let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
                let _ = s.write_all(format!("{}\n", answer()).as_bytes());
            }
        }
    });
    Ok(Bound(m.dev(), m.ino()))
}

/// Asks the engine of `data` who it is, over its local socket, and checks the answer comes from the process that
/// holds `engine.lock` and runs as this user: `forge engine-id`, and the window when the engine runs on this OS.
#[cfg(unix)]
pub fn engine_id(data: &Path) -> Result<EngineId, String> {
    use std::io::Read;
    use std::os::fd::AsRawFd;
    // A link in place of the socket or the lock points somewhere else: not this data folder's engine.
    for p in [socket_path(data), data.join("engine.lock")] {
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("{} is a link, not Forge's own file", p.display()));
        }
    }
    let s = std::os::unix::net::UnixStream::connect(socket_path(data)).map_err(|x| format!("Forge's engine doesn't answer on its local socket ({x})"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    // SAFETY: geteuid has no failure mode.
    let me = unsafe { libc::geteuid() };
    let (uid, pid) = peer(s.as_raw_fd()).ok_or("can't tell who answers on Forge's local socket")?;
    if uid != me {
        return Err("another user's program answers on Forge's local socket".into());
    }
    let holder = crate::enginelock::holder(data).ok_or("no engine holds this data folder's lock")?;
    if pid.is_some_and(|p| p != holder) {
        return Err(format!("the program on Forge's local socket (pid {}) is not the engine that holds the lock (pid {holder})", pid.unwrap_or(0)));
    }
    let mut text = String::new();
    s.take(4096).read_to_string(&mut text).map_err(|x| x.to_string())?;
    let id: EngineId = serde_json::from_str(text.trim()).map_err(|_| "the engine's identity didn't parse".to_string())?;
    if id.pid != holder {
        return Err(format!("the engine's identity names pid {}, the lock pid {holder}", id.pid));
    }
    Ok(id)
}

#[cfg(windows)]
fn pipe_name(data: &Path) -> String {
    let h = sha256(data.to_string_lossy().to_lowercase().as_bytes());
    format!(r"\\.\pipe\forge-engine-{}", crate::vault::hex(&h[..8]))
}

#[cfg(windows)]
fn serve_id(data: &Path, answer: Answer) -> Result<Bound, String> {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, GetLastError, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_OUTBOUND};
    use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, DisconnectNamedPipe, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT};
    // These two take an OVERLAPPED (the windows-sys `Win32_System_IO` feature, not enabled): declared here, used
    // without one.
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ConnectNamedPipe(pipe: windows_sys::Win32::Foundation::HANDLE, overlapped: *mut std::ffi::c_void) -> i32;
        fn WriteFile(file: windows_sys::Win32::Foundation::HANDLE, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut std::ffi::c_void) -> i32;
    }
    let name: Vec<u16> = pipe_name(data).encode_utf16().chain([0]).collect();
    let create = move |first: bool| -> Option<usize> {
        let flags = PIPE_ACCESS_OUTBOUND | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        // SAFETY: a NUL-terminated name, no security attributes (the default: this user and the system).
        let h = unsafe { CreateNamedPipeW(name.as_ptr(), flags, PIPE_TYPE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES, 4096, 4096, 0, std::ptr::null()) };
        (h != INVALID_HANDLE_VALUE && !h.is_null()).then_some(h as usize)
    };
    // The first instance: another program holding the name already is refused here (the window's check would fail).
    let mut next = create(true).ok_or("the engine's named pipe is taken")?;
    std::thread::spawn(move || {
        loop {
            let h = next as windows_sys::Win32::Foundation::HANDLE;
            // SAFETY: a pipe handle this thread owns.
            let ok = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED };
            let Some(n) = create(false) else { return };
            next = n;
            let line = format!("{}\n", answer());
            let h = h as usize;
            std::thread::spawn(move || {
                let h = h as windows_sys::Win32::Foundation::HANDLE;
                // SAFETY: the connected instance, written, flushed, disconnected and closed by this thread only.
                unsafe {
                    if ok {
                        let mut n = 0u32;
                        WriteFile(h, line.as_ptr(), line.len() as u32, &mut n, std::ptr::null_mut());
                        FlushFileBuffers(h);
                    }
                    DisconnectNamedPipe(h);
                    CloseHandle(h);
                }
            });
        }
    });
    Ok(Bound)
}

#[cfg(windows)]
pub fn engine_id(data: &Path) -> Result<EngineId, String> {
    use std::io::Read;
    use std::os::windows::io::AsRawHandle;
    let f = std::fs::OpenOptions::new().read(true).open(pipe_name(data)).map_err(|x| format!("Forge's engine doesn't answer on its named pipe ({x})"))?;
    let mut pid = 0u32;
    // SAFETY: a pipe handle we hold open.
    if unsafe { windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId(f.as_raw_handle() as _, &mut pid) } == 0 {
        return Err("can't tell who answers on Forge's named pipe".into());
    }
    let holder = crate::enginelock::holder(data).ok_or("no engine holds this data folder's lock")?;
    if pid != holder {
        return Err(format!("the program on Forge's named pipe (pid {pid}) is not the engine that holds the lock (pid {holder})"));
    }
    let mut text = String::new();
    f.take(4096).read_to_string(&mut text).map_err(|x| x.to_string())?;
    let id: EngineId = serde_json::from_str(text.trim()).map_err(|_| "the engine's identity didn't parse".to_string())?;
    if id.pid != holder {
        return Err(format!("the engine's identity names pid {}, the lock pid {holder}", id.pid));
    }
    Ok(id)
}

// the window's side ------------------------------------------------------------------------------------------------------

#[cfg(any(feature = "ui", test))]
static WINDOW_PROCESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// This process is the Forge window (`forge` with no arguments, `forge ui`). Only it loads the window's key: every
/// other verb stays an agent.
#[cfg(feature = "ui")]
pub fn mark_window_process() {
    WINDOW_PROCESS.store(true, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(any(feature = "ui", test))]
pub fn is_window_process() -> bool {
    WINDOW_PROCESS.load(std::sync::atomic::Ordering::SeqCst) || cfg!(test)
}

/// What the window keeps: its key and where it expects the engine (Windows: the WSL distro and engine path).
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Blob {
    #[serde(default)]
    v: u8,
    /// PKCS#8 of the window's Ed25519 key (base64url).
    #[serde(default)]
    key: String,
    /// Where the engine runs, as the window last agreed to (None: on this computer).
    #[serde(default)]
    wsl: Option<crate::runtime::WslTarget>,
    /// `wsl` holds an answer (absent: never pinned yet).
    #[serde(default)]
    wsl_pinned: bool,
}

/// The window's key.
pub struct WindowKey {
    pair: Ed25519KeyPair,
}

impl WindowKey {
    /// Tests: a key of its own (the window's comes from `window_key`).
    #[cfg(test)]
    pub fn generate() -> WindowKey {
        WindowKey { pair: Ed25519KeyPair::from_pkcs8(&WindowKey::pkcs8()).expect("a key ring just made") }
    }

    #[cfg(any(feature = "ui", test))]
    fn pkcs8() -> Vec<u8> {
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).expect("OS random source").as_ref().to_vec()
    }

    pub fn public(&self) -> String {
        b64(self.pair.public_key().as_ref())
    }

    /// The `X-Forge-Window` header for one request to engine run `run` (the window signs with `header_offset`).
    #[cfg(test)]
    pub fn header(&self, run: &str, method: &str, url: &str, body: &[u8]) -> String {
        self.header_at(run, method, url, body, now_ms())
    }

    /// The same, signed on the engine's clock: `offset` is how far it is ahead of this one (from its hello).
    pub fn header_offset(&self, run: &str, method: &str, url: &str, body: &[u8], offset: i64) -> String {
        self.header_at(run, method, url, body, now_ms() + offset)
    }

    fn header_at(&self, run: &str, method: &str, url: &str, body: &[u8], ts: i64) -> String {
        let nonce = b64(&crate::vault::random_bytes::<16>());
        let sig = self.pair.sign(&request_message(run, method, url, body, ts, &nonce));
        format!("v2.{ts}.{nonce}.{}", b64(sig.as_ref()))
    }

    /// `POST /api/window/enroll`'s body for engine run `run`; `secret`: the run's enrol secret from its spawn pipe (a
    /// first enrolment needs it; a rotation is signed by the old key instead).
    /// The enrol body: the key, its proof, and with the run's enrol secret an HMAC under it (the secret itself never
    /// goes on the wire).
    pub fn enroll_body(&self, run: &str, secret: Option<&str>) -> Value {
        let key = self.public();
        let proof = self.pair.sign(&enroll_message(run, &key));
        let mut b = json!({"key": key, "proof": b64(proof.as_ref())});
        if let Some(s) = secret {
            b["mac"] = json!(b64(enroll_mac(s, run, &key).as_ref()));
        }
        b
    }
}

/// A hello on its way: the nonce and the window's half of the session.
pub struct HelloAsk {
    nonce: String,
    kx: String,
    mine: ring::agreement::EphemeralPrivateKey,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinState {
    /// This window is the pinned one.
    Match,
    /// No window is pinned yet (only engines before the enrol secret said so).
    None,
    /// Another key is pinned, or none (this engine doesn't say which to an unsigned hello).
    Other,
}

/// A checked hello answer.
#[derive(Debug)]
pub struct Hello {
    pub pin: PinState,
    pub session: Option<Session>,
    /// How far the engine's clock is ahead of this one (ms), from its signed time.
    pub offset: i64,
}

impl HelloAsk {
    pub fn new() -> HelloAsk {
        use ring::agreement::{EphemeralPrivateKey, X25519};
        let mine = EphemeralPrivateKey::generate(&X25519, &SystemRandom::new()).expect("OS random source");
        let kx = b64(mine.compute_public_key().expect("x25519 public key").as_ref());
        HelloAsk { nonce: b64(&crate::vault::random_bytes::<24>()), kx, mine }
    }

    pub fn body(&self) -> Value {
        json!({"nonce": self.nonce, "kx": self.kx})
    }

    /// Checks the answer is signed by `id`'s run key for this nonce: the pin state, the session when one opened, and
    /// the engine's clock against this one. Err: whatever answered is not that engine.
    pub fn check(self, id: &EngineId, a: &Value) -> Result<Hello, String> {
        self.check_sent(id, a, now_ms())
    }

    /// `check`, with `sent`: this computer's time when the hello left (for the clock offset).
    pub fn check_sent(self, id: &EngineId, a: &Value, sent: i64) -> Result<Hello, String> {
        let s = |k: &str| a[k].as_str().unwrap_or("").to_string();
        let (run, ekx, sid, pin) = (s("run"), s("kx"), s("sid"), s("pin"));
        if run != id.run {
            return Err("it is another engine run".into());
        }
        let now = a["now"].as_i64().ok_or("no engine time")?;
        let public = unb64(&id.key).ok_or("the engine's key doesn't parse")?;
        let sig = unb64(&s("sig")).ok_or("no signature")?;
        if !verify_sig(&public, &hello_message(&run, &self.nonce, &self.kx, &ekx, &sid, &pin, now), &sig) {
            return Err("its answer isn't signed by the engine's key".into());
        }
        // The engine read its clock between sending and now: the middle of the two is the best guess.
        let here = (sent + now_ms()) / 2;
        let state = match pin.as_str() {
            "match" => PinState::Match,
            "none" => PinState::None,
            _ => PinState::Other,
        };
        let session = match (state, unb64(&ekx).filter(|k| k.len() == 32)) {
            (PinState::Match, Some(peer)) => {
                use ring::agreement::{UnparsedPublicKey, X25519, agree_ephemeral};
                agree_ephemeral(self.mine, &UnparsedPublicKey::new(&X25519, &peer), |shared| seal_key(shared, &run, &sid, &self.nonce)).ok().map(|key| Session { sid, key })
            }
            _ => None,
        };
        Ok(Hello { pin: state, session, offset: now - here })
    }

    /// Tests: the identity a hello answer claims (only tests trust it; the window gets it from a channel it controls).
    #[cfg(test)]
    pub fn claimed(a: &Value, port: u16) -> Option<EngineId> {
        Some(EngineId { run: a["run"].as_str()?.into(), key: a["key"].as_str()?.into(), port, pid: 0, pinned: None, busy: None, at: None, sig: None })
    }
}

impl Default for HelloAsk {
    fn default() -> Self {
        Self::new()
    }
}

/// Where the window keeps its key: never in the engine's data folder.
fn blob_path() -> Option<PathBuf> {
    // A Windows test build run with its own FORGE_HOME keeps its key and place record there, never next to the
    // installed window's (`%LOCALAPPDATA%\Forge`): a test window started from WSL must not read or change those.
    if cfg!(windows) && cfg!(debug_assertions) && let Some(h) = std::env::var_os("FORGE_HOME").filter(|h| !h.is_empty()) {
        return Some(PathBuf::from(h).join("window").join("window-id.bin"));
    }
    if cfg!(windows) {
        Some(dirs::data_local_dir()?.join("Forge").join("window-id.bin"))
    } else {
        Some(dirs::config_dir()?.join("forge-window").join("window-id.json"))
    }
}

/// Where the window keeps the engine place it agreed to, apart from its key: a new key never resets it (REVIEW-1 M4).
fn place_path() -> Option<PathBuf> {
    Some(blob_path()?.with_file_name(if cfg!(windows) { "window-place.bin" } else { "window-place.json" }))
}

/// One of the window's files, as read: absent, read, or present and not readable (changed by another program, or
/// another user's). Absent and unreadable are not the same: only absent starts over by itself.
#[derive(Clone, Debug, PartialEq)]
pub enum Stored<T> {
    Missing,
    Read(T),
    Unreadable(String),
}

/// The window's place record.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Place {
    #[serde(default)]
    v: u8,
    #[serde(default)]
    wsl: Option<crate::runtime::WslTarget>,
}

fn decode<T: serde::de::DeserializeOwned>(raw: std::io::Result<Vec<u8>>, open: impl Fn(&[u8]) -> Option<Vec<u8>>) -> Stored<T> {
    match raw {
        Err(x) if x.kind() == std::io::ErrorKind::NotFound => Stored::Missing,
        Err(x) => Stored::Unreadable(x.to_string()),
        Ok(b) => match open(&b) {
            None => Stored::Unreadable("it can't be opened by this user".into()),
            Some(plain) => serde_json::from_slice(&plain).map(Stored::Read).unwrap_or_else(|_| Stored::Unreadable("its contents don't parse".into())),
        },
    }
}

/// The two files as this process last read or wrote them (tests: never the real files; `test_files` sets them).
static BLOB: Mutex<Option<Stored<Blob>>> = Mutex::new(None);
static PLACE: Mutex<Option<Stored<Place>>> = Mutex::new(None);

fn read_stored<T: serde::de::DeserializeOwned + Clone>(cache: &Mutex<Option<Stored<T>>>, path: Option<PathBuf>) -> Stored<T> {
    if let Some(b) = cache.lock().unwrap().clone() {
        return b;
    }
    if cfg!(test) {
        return Stored::Missing;
    }
    let Some(path) = path else { return Stored::Missing };
    let got = decode(std::fs::read(path), unwrap_blob);
    // An unreadable file is read again next time (the person's Try again).
    if !matches!(got, Stored::Unreadable(_)) {
        *cache.lock().unwrap() = Some(got.clone());
    }
    if matches!(got, Stored::Read(_)) {
        seen::mark();
    }
    got
}

fn write_stored<T: Serialize + Clone>(cache: &Mutex<Option<Stored<T>>>, path: Option<PathBuf>, v: &T) -> Result<(), String> {
    *cache.lock().unwrap() = Some(Stored::Read(v.clone()));
    if cfg!(test) {
        return Ok(());
    }
    let path = path.ok_or("no folder for the window's files")?;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|x| x.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
        }
    }
    let raw = wrap_blob(&serde_json::to_vec(v).unwrap_or_default())?;
    crate::api::write_owner_only(&path, &raw).map_err(|x| format!("could not write {}: {x}", path.display()))?;
    seen::mark();
    Ok(())
}

/// "A Forge window of this user has had its files here before" (REVIEW-1 M4): a value under `HKCU\Software\Forge`,
/// outside the folder a WSL program reaches by plain file access. Deleting the key blob and the place record then
/// reads as "can't confirm where" (the window asks), not as a first start that takes `client.json`'s word. Windows
/// windows only; elsewhere where the engine runs is not a choice the window pins.
mod seen {
    #[cfg(test)]
    pub static TEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    #[cfg(windows)]
    const KEY: &str = r"HKCU\Software\Forge";
    #[cfg(windows)]
    const VALUE: &str = "WindowSeen";

    /// Whether the marker is set (read once per process).
    #[cfg(test)]
    pub fn before() -> bool {
        TEST.load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(all(not(test), windows))]
    pub fn before() -> bool {
        static ONCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ONCE.get_or_init(|| {
            let mut c = std::process::Command::new("reg");
            c.args(["query", KEY, "/v", VALUE]);
            crate::supervisor::run_capture(&mut c, std::time::Duration::from_secs(5)).is_ok_and(|(code, _)| code == 0)
        })
    }

    #[cfg(all(not(test), not(windows)))]
    pub fn before() -> bool {
        false
    }

    /// Sets the marker (once per process; Windows windows only).
    #[cfg(test)]
    pub fn mark() {
        TEST.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(all(not(test), windows))]
    pub fn mark() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            if !crate::windowid::is_window_process() {
                return;
            }
            let mut c = std::process::Command::new("reg");
            c.args(["add", KEY, "/v", VALUE, "/t", "REG_DWORD", "/d", "1", "/f"]);
            let _ = crate::supervisor::run_capture(&mut c, std::time::Duration::from_secs(10));
        });
    }

    #[cfg(all(not(test), not(windows)))]
    pub fn mark() {}
}

fn read_blob() -> Stored<Blob> {
    read_stored(&BLOB, blob_path())
}

/// The start of `window_key`'s error when its file is there but can't be read: the window stops and asks.
#[cfg(any(feature = "ui", test))]
pub const KEY_UNREADABLE: &str = "This window's key file is there but can't be read";

/// The window's key, made on first use (no file). A file that is there but can't be read is not replaced: the
/// window asks the person (`new_window_key`).
#[cfg(any(feature = "ui", test))]
pub fn window_key() -> Result<WindowKey, String> {
    let stored = read_blob();
    if let Some(k) = key_in(&stored)? {
        return Ok(k);
    }
    let mut b = match stored {
        Stored::Read(b) => b,
        _ => Blob::default(),
    };
    // First use: the place this window agreed to (an older blob kept it inside) moves to its own record first.
    if matches!(read_stored(&PLACE, place_path()), Stored::Missing) && b.wsl_pinned {
        write_stored(&PLACE, place_path(), &Place { v: 1, wsl: b.wsl.clone() })?;
    }
    let doc = WindowKey::pkcs8();
    b.v = 1;
    b.key = b64(&doc);
    write_stored(&BLOB, blob_path(), &b)?;
    Ed25519KeyPair::from_pkcs8(&doc).map(|pair| WindowKey { pair }).map_err(|_| "can't read the window's key".into())
}

/// The key the blob holds: Ok(None) when there is none yet (no file, or a file with no key: make one), Err when the
/// file is there and can't be read or its key doesn't parse (the window asks; nothing is replaced).
#[cfg(any(feature = "ui", test))]
fn key_in(b: &Stored<Blob>) -> Result<Option<WindowKey>, String> {
    match b {
        Stored::Missing => Ok(None),
        Stored::Unreadable(why) => Err(format!("{KEY_UNREADABLE} ({why}).")),
        Stored::Read(b) if b.key.is_empty() => Ok(None),
        Stored::Read(b) => unb64(&b.key).and_then(|d| Ed25519KeyPair::from_pkcs8(&d).ok()).map(|pair| Some(WindowKey { pair })).ok_or_else(|| format!("{KEY_UNREADABLE} (the key in it doesn't parse).")),
    }
}

/// The person's choice when the key file can't be read: it is kept beside (`.unreadable`), and a new key is made.
/// The engine then trusts a different window, and Take back makes it trust this one.
#[cfg(feature = "ui")]
pub fn new_window_key() -> Result<WindowKey, String> {
    if !cfg!(test)
        && let Some(p) = blob_path().filter(|p| p.exists())
    {
        std::fs::rename(&p, p.with_extension("unreadable")).map_err(|x| format!("could not move {} aside: {x}", p.display()))?;
    }
    *BLOB.lock().unwrap() = Some(Stored::Missing);
    window_key()
}

/// Where the window agreed the engine runs (`runtime::pick`): read from its own record (an older window kept it in
/// the key's blob). Never pinned when neither file exists and no window of this user had them before (a first
/// start); not known when the record can't be read, is absent while the key is there (someone removed it), or both
/// are gone after a window had them (`seen`, REVIEW-2 M4).
pub fn pinned_wsl() -> crate::runtime::Pinned {
    let (place, blob) = (read_stored(&PLACE, place_path()), read_blob());
    place_of(place, &blob, seen::before)
}

/// `seen_before` is asked only when neither file holds a key or a place (it may run `reg.exe`).
fn place_of(place: Stored<Place>, blob: &Stored<Blob>, seen_before: impl Fn() -> bool) -> crate::runtime::Pinned {
    use crate::runtime::Pinned;
    let first = || if seen_before() { Pinned::Unknown } else { Pinned::No };
    match (place, blob) {
        (Stored::Read(p), _) => Pinned::Yes(p.wsl),
        (Stored::Unreadable(_), _) => Pinned::Unknown,
        (Stored::Missing, Stored::Read(b)) if b.wsl_pinned => Pinned::Yes(b.wsl.clone()),
        (Stored::Missing, Stored::Missing) => first(),
        (Stored::Missing, Stored::Read(b)) if b.key.is_empty() => first(),
        (Stored::Missing, _) => Pinned::Unknown,
    }
}

/// The window's first start found an engine that already trusts a window (REVIEW-2 M4): the files were deleted, not
/// never made. From now on the place reads as "can't confirm" (the window asks) and the engine's other pin shows Take
/// back.
#[cfg(feature = "ui")]
pub fn not_a_first_start() {
    seen::mark();
}

/// The window agrees the engine runs at `t` (None: on this computer). Its own record: the key is not touched.
pub fn pin_wsl(t: Option<crate::runtime::WslTarget>) -> Result<(), String> {
    write_stored(&PLACE, place_path(), &Place { v: 1, wsl: t })
}

#[cfg(not(windows))]
fn wrap_blob(b: &[u8]) -> Result<Vec<u8>, String> {
    Ok(b.to_vec())
}

#[cfg(not(windows))]
fn unwrap_blob(b: &[u8]) -> Option<Vec<u8>> {
    Some(b.to_vec())
}

#[cfg(windows)]
fn wrap_blob(b: &[u8]) -> Result<Vec<u8>, String> {
    dpapi::protect(b)
}

#[cfg(windows)]
fn unwrap_blob(b: &[u8]) -> Option<Vec<u8>> {
    dpapi::unprotect(b).ok()
}

/// DPAPI for the current user: what another user, or a copy of the file on another computer, can't open.
#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    #[repr(C)]
    struct DataBlob {
        cb: u32,
        pb: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(input: *const DataBlob, descr: *const u16, entropy: *const DataBlob, reserved: *const c_void, prompt: *const c_void, flags: u32, out: *mut DataBlob) -> i32;
        fn CryptUnprotectData(input: *const DataBlob, descr: *mut *mut u16, entropy: *const DataBlob, reserved: *const c_void, prompt: *const c_void, flags: u32, out: *mut DataBlob) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(h: *mut c_void) -> *mut c_void;
    }

    const UI_FORBIDDEN: u32 = 0x1;
    const ENTROPY: &[u8] = b"forge-window-id-v1";

    fn run(input: &[u8], protect: bool) -> Result<Vec<u8>, String> {
        let inp = DataBlob { cb: input.len() as u32, pb: input.as_ptr() as *mut u8 };
        let ent = DataBlob { cb: ENTROPY.len() as u32, pb: ENTROPY.as_ptr() as *mut u8 };
        let mut out = DataBlob { cb: 0, pb: std::ptr::null_mut() };
        // SAFETY: the input blobs outlive the call; DPAPI allocates `out` with LocalAlloc, freed below.
        let ok = unsafe {
            if protect {
                CryptProtectData(&inp, std::ptr::null(), &ent, std::ptr::null(), std::ptr::null(), UI_FORBIDDEN, &mut out)
            } else {
                CryptUnprotectData(&inp, std::ptr::null_mut(), &ent, std::ptr::null(), std::ptr::null(), UI_FORBIDDEN, &mut out)
            }
        };
        if ok == 0 || out.pb.is_null() {
            return Err(format!("DPAPI refused ({})", std::io::Error::last_os_error()));
        }
        // SAFETY: `out` is cb bytes DPAPI allocated.
        let v = unsafe { std::slice::from_raw_parts(out.pb, out.cb as usize).to_vec() };
        unsafe {
            LocalFree(out.pb as *mut c_void);
        }
        Ok(v)
    }

    pub fn protect(b: &[u8]) -> Result<Vec<u8>, String> {
        run(b, true)
    }

    pub fn unprotect(b: &[u8]) -> Result<Vec<u8>, String> {
        run(b, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::Parts;

    fn engine(tag: &str) -> (Engine, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-wid-{tag}-{}", crate::vault::random_hex(4)));
        (Engine::open(tmp.join("d")).unwrap(), tmp)
    }

    fn check(e: &Engine, m: &str, url: &str, body: &[u8], h: &str) -> bool {
        let method: Method = m.parse().unwrap();
        verify_request(e, &Parts { method: &method, url, window: Some(h), body })
    }

    /// The run's enrol secret, as the spawn pipe gives it.
    fn secret(e: &Engine) -> Option<String> {
        run(e).enrol.lock().unwrap().clone()
    }

    fn enrol(e: &Engine, k: &WindowKey) {
        let r = run(e);
        let (st, v) = route(e, &Method::Post, &["api", "window", "enroll"], k.enroll_body(&r.id, secret(e).as_deref()).to_string().as_bytes(), &Caller::agent(), None);
        assert_eq!(st, 200, "{v}");
    }

    #[test]
    fn a_signed_request_passes_once_and_only_as_signed() {
        let (e, tmp) = engine("sign");
        let k = WindowKey::generate();
        let run_id = run(&e).id.clone();
        let h = k.header(&run_id, "POST", "/api/settings", b"{\"a\":1}");
        assert!(!check(&e, "POST", "/api/settings", b"{\"a\":1}", &h), "nothing pinned yet");
        enrol(&e, &k);
        let h = k.header(&run_id, "POST", "/api/settings", b"{\"a\":1}");
        assert!(check(&e, "POST", "/api/settings", b"{\"a\":1}", &h));
        assert!(crate::api::window_present(&e));
        assert!(!check(&e, "POST", "/api/settings", b"{\"a\":1}", &h), "the same bytes twice");
        let h = k.header(&run_id, "POST", "/api/settings", b"{\"a\":1}");
        assert!(!check(&e, "POST", "/api/settings", b"{\"a\":2}", &h), "a changed body");
        let h = k.header(&run_id, "POST", "/api/settings", b"{}");
        assert!(!check(&e, "POST", "/api/shutdown", b"{}", &h), "a changed path");
        let h = k.header(&run_id, "POST", "/api/settings", b"{}");
        assert!(!check(&e, "PATCH", "/api/settings", b"{}", &h), "a changed method");
        let h = k.header("another-run", "POST", "/api/settings", b"{}");
        assert!(!check(&e, "POST", "/api/settings", b"{}", &h), "another engine run");
        for off in [-120_000, 120_000] {
            let h = k.header_at(&run_id, "GET", "/api/state", b"", now_ms() + off);
            assert!(!check(&e, "GET", "/api/state", b"", &h), "two minutes off ({off})");
        }
        let other = WindowKey::generate();
        let h = other.header(&run_id, "GET", "/api/state", b"");
        assert!(!check(&e, "GET", "/api/state", b"", &h), "another key");
        assert!(!check(&e, "GET", "/api/state", b"", "v2.1.2.3"), "garbage");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn enrolment_first_then_only_rotation_signed_by_the_pin() {
        let (e, tmp) = engine("enrol");
        let run_id = run(&e).id.clone();
        let (a, b) = (WindowKey::generate(), WindowKey::generate());
        let at = |k: &WindowKey, sec: Option<&str>, c: &Caller, h: Option<&str>| route(&e, &Method::Post, &["api", "window", "enroll"], k.enroll_body(&run_id, sec).to_string().as_bytes(), c, h);
        // H3: no pin is not an open door. Without this run's enrol secret (only the spawn pipe has it), nobody enrols:
        // not a caller with no credential, not an agent.
        let real = secret(&e).unwrap();
        for (sec, c) in [(None, Caller::Nobody), (None, Caller::agent()), (Some("wrong-secret-0123456789"), Caller::agent()), (Some(""), Caller::Nobody)] {
            let (st, v) = at(&b, sec, &c, None);
            assert_eq!((st, v["code"].as_str()), (403, Some("needs-secret")), "{sec:?} {v}");
        }
        // N2: a body seen on the way (A's HMAC) enrols no other key, and the plain secret is not accepted.
        let post = |v: &Value| route(&e, &Method::Post, &["api", "window", "enroll"], v.to_string().as_bytes(), &Caller::agent(), None).0;
        let mut stolen = b.enroll_body(&run_id, None);
        stolen["mac"] = a.enroll_body(&run_id, Some(&real))["mac"].clone();
        assert_eq!(post(&stolen), 403);
        let mut plain = b.enroll_body(&run_id, None);
        plain["secret"] = json!(real);
        assert_eq!(post(&plain), 403);
        assert!(matches!(pin(&e), Pin::None));
        assert_eq!(at(&a, Some(&real), &Caller::Nobody, None).0, 200, "the window that started the engine is trusted");
        assert_eq!(secret(&e), None, "the secret is used up");
        let (st, v) = at(&b, Some(&real), &Caller::agent(), None);
        assert_eq!((st, v["code"].as_str()), (403, Some("other-window")), "{v}");
        assert_eq!(at(&a, None, &Caller::agent(), None).0, 200, "the pinned key again: nothing changes");
        // A proof that doesn't match its key.
        let mut forged = b.enroll_body(&run_id, None);
        forged["proof"] = a.enroll_body(&run_id, None)["proof"].clone();
        // N2: the body never carries the secret itself.
        assert!(!a.enroll_body(&run_id, Some(&real)).to_string().contains(&real));
        assert_eq!(route(&e, &Method::Post, &["api", "window", "enroll"], forged.to_string().as_bytes(), &Caller::agent(), None).0, 400);
        // Rotation: B's enrolment signed by A (the pin).
        let body = b.enroll_body(&run_id, None).to_string();
        let h = a.header(&run_id, "POST", "/api/window/enroll", body.as_bytes());
        assert!(check(&e, "POST", "/api/window/enroll", body.as_bytes(), &h));
        assert_eq!(route(&e, &Method::Post, &["api", "window", "enroll"], body.as_bytes(), &Caller::Window, Some(&h)).0, 200);
        let h = b.header(&run_id, "GET", "/api/state", b"");
        assert!(check(&e, "GET", "/api/state", b"", &h), "B is the window now");
        let h = a.header(&run_id, "GET", "/api/state", b"");
        assert!(!check(&e, "GET", "/api/state", b"", &h), "A is not");
        let events = e.store.with(|c| c.query_row("SELECT count(*) FROM events WHERE kind='window.pin'", [], |r| r.get::<_, i64>(0))).unwrap();
        assert_eq!(events, 2);
        // Reset (no engine runs on this data folder) forgets the pin.
        assert!(reset(&e.data, false).unwrap());
        assert!(matches!(pin(&e), Pin::None));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn hello_proves_the_engine_and_opens_a_session_for_the_pinned_window() {
        let (e, tmp) = engine("hello");
        let (e2, tmp2) = engine("hello2");
        let k = WindowKey::generate();
        let id = identity(&e, 1);
        let hello = |eng: &Engine, ask: &HelloAsk, signed: Option<&WindowKey>| {
            let body = ask.body().to_string();
            let r = run(eng);
            let h = signed.map(|k| k.header(&r.id, "POST", "/api/window/hello", body.as_bytes()));
            let c = if h.as_deref().is_some_and(|h| check(eng, "POST", "/api/window/hello", body.as_bytes(), h)) { Caller::Window } else { Caller::agent() };
            route(eng, &Method::Post, &["api", "window", "hello"], body.as_bytes(), &c, h.as_deref()).1
        };
        // Nothing pinned: proven, no session, and the answer doesn't say a first enrolment is open (H3).
        let ask = HelloAsk::new();
        let a = hello(&e, &ask, Some(&k));
        assert_eq!(a["pin"], "other", "{a}");
        let h = ask.check(&id, &a).unwrap();
        assert!(h.pin == PinState::Other && h.session.is_none());
        assert!(h.offset.abs() < 5_000, "same clock: {}", h.offset);
        // The engine's time is signed: a relay can't shift the window's clock.
        let ask = HelloAsk::new();
        let mut shifted = hello(&e, &ask, None);
        shifted["now"] = json!(shifted["now"].as_i64().unwrap() + 120_000);
        assert!(ask.check(&id, &shifted).is_err());
        enrol(&e, &k);
        let ask = HelloAsk::new();
        let a = hello(&e, &ask, Some(&k));
        let h = ask.check(&id, &a).unwrap();
        assert_eq!(h.pin, PinState::Match);
        let s = h.session.unwrap();
        // Another engine (another key) answering fails the check, whatever it says.
        let ask = HelloAsk::new();
        let a2 = hello(&e2, &ask, None);
        assert!(ask.check(&id, &a2).is_err());
        let mut fake = a2.clone();
        fake["run"] = json!(id.run);
        let ask = HelloAsk::new();
        assert!(ask.check(&id, &fake).is_err());
        // Another window: "other", no session.
        let ask = HelloAsk::new();
        let a = hello(&e, &ask, Some(&WindowKey::generate()));
        let h = ask.check(&id, &a).unwrap();
        assert!(h.pin == PinState::Other && h.session.is_none());
        // A sealed body opens on its engine only, unchanged only.
        let canary = json!({"value": "CanarySealed42"});
        let sealed = seal(&s, &id.run, canary.to_string().as_bytes());
        assert!(!sealed.to_string().contains("CanarySealed42"));
        assert_eq!(open_body(&e, sealed.clone()).unwrap(), canary);
        assert!(open_body(&e2, sealed.clone()).unwrap_err().starts_with(SEALED_ELSEWHERE));
        let mut changed = sealed.clone();
        let c = changed["sealed"]["c"].as_str().unwrap().to_string();
        changed["sealed"]["c"] = json!(format!("{}A", &c[..c.len() - 1]));
        assert!(open_body(&e, changed).is_err());
        assert_eq!(open_body(&e, json!({"plain": 1})).unwrap(), json!({"plain": 1}));
        e.shutdown();
        e2.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
        let _ = std::fs::remove_dir_all(tmp2);
    }

    #[test]
    fn only_signatures_count_never_a_plain_key() {
        let (e, tmp) = engine("tsign");
        assert!(!check(&e, "GET", "/api/state", b"", "0123456789abcdef0123456789abcdef0123456789abcdef"), "a 3.4.0 window.key");
        let h = test_sign(&e, "GET", "/api/state", b"");
        assert!(check(&e, "GET", "/api/state", b"", &h));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_clock_apart_is_told_and_signing_on_the_engines_clock_passes() {
        let (e, tmp) = engine("clock");
        let k = WindowKey::generate();
        enrol(&e, &k);
        let run_id = run(&e).id.clone();
        // The window's clock two minutes behind the engine's (WSL after sleep is the other way round; same thing).
        let behind = k.header_at(&run_id, "GET", "/api/state", b"", now_ms() - 120_000);
        assert!(!check(&e, "GET", "/api/state", b"", &behind));
        assert!(clock_off(Some(&behind)), "the 401 says clock");
        // With the offset its hello gave, the same window signs on the engine's clock.
        let fixed = k.header_offset(&run_id, "GET", "/api/state", b"", 0);
        assert!(!clock_off(Some(&fixed)) && check(&e, "GET", "/api/state", b"", &fixed));
        assert!(!clock_off(None) && !clock_off(Some("v2.x.y.z")) && !clock_off(Some("legacy-key")));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_window_files_tell_absent_from_unreadable() {
        use crate::runtime::{Pinned, WslTarget};
        // Absent: a first start. Present and unreadable (another program wrote it, another user's DPAPI): asked.
        let gone: Stored<Blob> = decode(Err(std::io::Error::from(std::io::ErrorKind::NotFound)), |b| Some(b.to_vec()));
        assert!(matches!(gone, Stored::Missing));
        let denied: Stored<Blob> = decode(Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)), |b| Some(b.to_vec()));
        assert!(matches!(denied, Stored::Unreadable(_)));
        let sealed_elsewhere: Stored<Blob> = decode(Ok(b"garbage".to_vec()), |_| None);
        assert!(matches!(sealed_elsewhere, Stored::Unreadable(_)));
        let junk: Stored<Blob> = decode(Ok(b"{not json".to_vec()), |b| Some(b.to_vec()));
        assert!(matches!(junk, Stored::Unreadable(_)));
        // The key: none yet makes one; unreadable or a broken key is never replaced by itself.
        assert!(matches!(key_in(&gone), Ok(None)));
        assert!(key_in(&denied).err().unwrap().starts_with(KEY_UNREADABLE));
        assert!(key_in(&Stored::Read(Blob { key: "AAAA".into(), ..Default::default() })).err().unwrap().starts_with(KEY_UNREADABLE));
        let good = Stored::Read(Blob { v: 1, key: b64(&WindowKey::pkcs8()), ..Default::default() });
        assert!(matches!(key_in(&good), Ok(Some(_))));
        // The place: its own record; a new key doesn't reset it; unknown when it can't be read or is gone beside a key.
        let ubuntu = Some(WslTarget { distro: "Ubuntu".into(), forge: "/home/a/.local/share/forge/bin/forge".into() });
        let rec = |w: Option<WslTarget>| Stored::Read(Place { v: 1, wsl: w });
        assert_eq!(place_of(rec(ubuntu.clone()), &Stored::Missing, || true), Pinned::Yes(ubuntu.clone()), "a new key keeps the place");
        assert_eq!(place_of(Stored::Unreadable("x".into()), &good, || false), Pinned::Unknown);
        assert_eq!(place_of(Stored::Missing, &good, || false), Pinned::Unknown, "the record removed while the key stays");
        assert_eq!(place_of(Stored::Missing, &denied, || false), Pinned::Unknown);
        assert_eq!(place_of(Stored::Missing, &Stored::Missing, || false), Pinned::No, "a first start");
        // M4: both files deleted after a window had them is not a first start: the window asks where.
        assert_eq!(place_of(Stored::Missing, &Stored::Missing, || true), Pinned::Unknown, "both files deleted");
        let keyless = Stored::Read(Blob::default());
        assert_eq!(place_of(Stored::Missing, &keyless, || true), Pinned::Unknown);
        assert_eq!(place_of(Stored::Missing, &keyless, || false), Pinned::No);
        // An older window kept the place inside the key's blob.
        let old = Stored::Read(Blob { v: 1, key: b64(&WindowKey::pkcs8()), wsl: ubuntu.clone(), wsl_pinned: true });
        assert_eq!(place_of(Stored::Missing, &old, || true), Pinned::Yes(ubuntu));
    }

    #[test]
    fn announce_and_base64_round_trip() {
        let id = EngineId { run: "r1".into(), key: "k".into(), port: 7420, pid: 9, pinned: None, busy: None, at: None, sig: None };
        let a = Announced { id: id.clone(), enrol: Some("s3cret-for-the-spawner".into()) };
        let line = announce_line(&a);
        assert_eq!(parse_announce(&line), Some(a));
        // The identity part reads as before (what `forge engine-id` and the watcher parse).
        assert_eq!(serde_json::from_str::<EngineId>(line.strip_prefix(ANNOUNCE).unwrap()).unwrap(), id);
        assert_eq!(parse_announce("hello from .profile"), None);
        for n in 0..40usize {
            let b: Vec<u8> = (0..n as u8).map(|x| x.wrapping_mul(37)).collect();
            assert_eq!(unb64(&b64(&b)).unwrap(), b);
        }
        assert!(unb64("a.b").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_deep_data_folder_gets_a_short_socket() {
        let short = Path::new("/home/u/.local/share/forge");
        assert_eq!(socket_path(short), short.join("engine.sock"));
        let deep = PathBuf::from(format!("/tmp/{}/data", "d".repeat(120)));
        let p = socket_path(&deep);
        assert!(p.as_os_str().len() <= SOCKET_PATH_MAX, "{}", p.display());
        assert_eq!(p, socket_path(&deep), "the same folder always names the same socket");
        assert_ne!(p, socket_path(&deep.join("other")), "another data folder gets another socket");
        // It binds, and a client finds it (Phase 4: a sandbox under a long scratch path couldn't be checked).
        let _ = std::fs::remove_file(&p);
        let l = std::os::unix::net::UnixListener::bind(&p).unwrap();
        assert!(std::os::unix::net::UnixStream::connect(socket_path(&deep)).is_ok());
        drop(l);
        let _ = std::fs::remove_file(&p);
    }

    #[cfg(unix)]
    #[test]
    fn engine_id_answers_only_for_the_lock_holder() {
        let (e, tmp) = engine("sock");
        assert!(engine_id(&e.data).is_err(), "nothing listens yet");
        let lock = crate::enginelock::claim_for_test(&e.data, 7999);
        let id = identity(&e, 7999);
        let e2 = e.clone();
        let bound = serve_id(&e.data, Arc::new(move || serde_json::to_string(&socket_answer(&e2, 7999)).unwrap_or_default())).unwrap();
        let got = engine_id(&e.data).unwrap();
        assert_eq!((got.run.as_str(), got.key.as_str(), got.pid), (id.run.as_str(), id.key.as_str(), id.pid));
        // Asked now: no window pinned yet, nothing running, signed by the run key (N4). Never the enrol secret.
        assert_eq!((got.pinned, got.busy), (Some(false), Some(0)));
        assert_eq!(got.verified_state(&id.key, now_ms()), Some((false, 0)));
        assert!(!serde_json::to_string(&got).unwrap().contains(&secret(&e).unwrap()));
        enrol(&e, &WindowKey::generate());
        assert_eq!(engine_id(&e.data).unwrap().pinned, Some(true));
        // M3: another program replaces the socket with its own: the engine notices.
        assert!(bound.still_ours(&e.data));
        std::fs::remove_file(socket_path(&e.data)).unwrap();
        let _theirs = std::os::unix::net::UnixListener::bind(socket_path(&e.data)).unwrap();
        assert!(!bound.still_ours(&e.data));
        // A link in place of the socket is refused outright.
        std::fs::remove_file(socket_path(&e.data)).unwrap();
        std::os::unix::fs::symlink("/tmp/elsewhere.sock", socket_path(&e.data)).unwrap();
        assert!(engine_id(&e.data).unwrap_err().contains("is a link"));
        std::fs::remove_file(socket_path(&e.data)).unwrap();
        serve_id(&e.data, Arc::new(move || serde_json::to_string(&id).unwrap_or_default())).unwrap();
        // The lock names another pid: whatever answers on the socket isn't the engine.
        drop(lock);
        std::fs::write(e.data.join("engine.lock"), "1 7999 0\n").unwrap();
        assert!(engine_id(&e.data).is_err());
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
