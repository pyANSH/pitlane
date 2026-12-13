//! The phone's own listener: a small HTTP server bound to this computer's home-network (LAN) or Tailscale address
//! only (never 0.0.0.0, never the engine's local API port), running only while the package is installed. It answers
//! the Forge Android app (`mobile/android`, package `dev.forge.phone`) and nothing else. Every API call but pairing
//! needs the phone's key (`Authorization: Bearer`, or the cookie `forge_phone` the pairing answer sets); changes also
//! need the header `X-Forge-Phone: 1`.
//!
//!   POST /api/pair {token, name}                 a pairing code from the window's QR -> this phone's key (cookie)
//!   GET  /api/me                                 the phone (name, whether it has a PIN), the alert settings
//!   GET  /api/health                             every project's dot (problems first), open alerts, approvals
//!   GET  /api/stream                             Server-Sent Events: `health` on every change (keep-alive 15 s)
//!   GET  /api/approvals                          what agents wait on the person for (the window's approval cards)
//!   POST /api/approvals/:id {allow, digest, pin?} Allow / Deny one, as the window's click; a `here_only` one's
//!                                                Allow also needs this phone's PIN
//!   POST /api/pin {pin, old?}                    the phone's PIN (for `here_only` approvals)
//!   POST /api/forget                             unpair this phone
//!   GET  /forge.apk                              the Android app itself (public), when Forge has it beside its binary
//!                                                ([`apk_file`])

use super::{Settings, data, devices};
use crate::authority::{Caller, with_caller};
use crate::engine::Engine;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const COOKIE: &str = "forge_phone";
const MAX_STREAMS: usize = 8;
static STREAMS: AtomicUsize = AtomicUsize::new(0);
/// Open alert streams: (engine data dir, phone id), one entry per stream.
static WATCHING: Mutex<Vec<(PathBuf, String)>> = Mutex::new(vec![]);

/// The paired phones whose app holds the alert stream open right now (ids, each once).
pub fn watching(e: &Engine) -> Vec<String> {
    let mut v: Vec<String> = WATCHING.lock().unwrap().iter().filter(|(d, _)| d == &e.data).map(|(_, id)| id.clone()).collect();
    v.sort();
    v.dedup();
    v
}

/// The Android app's file name for this version (the release asset's name).
pub fn apk_name() -> String {
    format!("forge-{}-android.apk", env!("CARGO_PKG_VERSION"))
}

/// The Android app Forge can hand out at `/forge.apk`: `forge-<version>-android.apk` (or `forge.apk`) beside the
/// binary, or in a `dist/` folder up to two levels above it (a source build: `target/release/forge`).
pub fn apk_file() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let names = [apk_name(), "forge.apk".to_string()];
    for dir in exe.ancestors().skip(1).take(3) {
        for d in [dir.to_path_buf(), dir.join("dist")] {
            for n in &names {
                let p = d.join(n);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

// addresses -----------------------------------------------------------------------------------------------------------

/// This computer's address on the home network: the source address of the default route (no packet is sent).
pub fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    let ip = s.local_addr().ok()?.ip();
    lan_ok(ip).then_some(ip)
}

/// A private IPv4 address of a home or office network (not loopback, not Tailscale's 100.64/10, not public).
pub fn lan_ok(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() && !v.is_loopback(),
        IpAddr::V6(_) => false,
    }
}

/// This computer's Tailscale IPv4 address (100.64.0.0/10).
pub fn tailscale_ip() -> Option<IpAddr> {
    let st = crate::ext::network::tailscale::status().ok()?;
    st.me?.ips.iter().filter_map(|s| s.parse::<IpAddr>().ok()).find(|ip| matches!(ip, IpAddr::V4(v) if v.octets()[0] == 100 && (64..128).contains(&v.octets()[1])))
}

/// Where the listener should be, or why it is not.
pub fn wanted(s: &Settings) -> Result<SocketAddr, String> {
    let ip = match s.network.as_str() {
        "off" => return Err("The phone listener is off (network: off).".into()),
        "tailscale" => tailscale_ip().ok_or("Tailscale is not running on this computer, or it has no address yet.")?,
        _ => lan_ip().ok_or(if crate::platform::in_wsl() {
            "Forge runs in WSL, which has no address on your home network: use network: tailscale."
        } else {
            "This computer has no address on a home network."
        })?,
    };
    Ok(SocketAddr::new(ip, s.port))
}

// the listener ----------------------------------------------------------------------------------------------------------

struct Listening {
    data: std::path::PathBuf,
    addr: SocketAddr,
    server: Arc<tiny_http::Server>,
    stop: Arc<AtomicBool>,
}

static LISTENERS: Mutex<Vec<Listening>> = Mutex::new(vec![]);
static PROBLEM: Mutex<Vec<(std::path::PathBuf, String)>> = Mutex::new(vec![]);

/// The listener of this engine: its address, or why there is none.
pub fn status(e: &Engine) -> Result<SocketAddr, String> {
    if let Some(l) = LISTENERS.lock().unwrap().iter().find(|l| l.data == e.data) {
        return Ok(l.addr);
    }
    Err(PROBLEM.lock().unwrap().iter().find(|(d, _)| d == &e.data).map(|(_, p)| p.clone()).unwrap_or_else(|| "The phone listener is not running (it starts with the engine).".into()))
}

fn set_problem(e: &Engine, p: Option<String>) {
    let mut g = PROBLEM.lock().unwrap();
    g.retain(|(d, _)| d != &e.data);
    if let Some(p) = p {
        g.push((e.data.clone(), p));
    }
}

pub fn stop(e: &Engine) {
    let l = {
        let mut g = LISTENERS.lock().unwrap();
        g.iter().position(|l| l.data == e.data).map(|i| g.remove(i))
    };
    if let Some(l) = l {
        l.stop.store(true, Ordering::SeqCst);
        l.server.unblock();
    }
}

/// Starts, moves or stops the listener to match the settings (the background job, every few seconds).
pub fn reconcile(e: &Engine, s: Option<&Settings>) {
    let want = match s {
        Some(s) => wanted(s),
        None => Err("The phone package is not installed.".into()),
    };
    let have = LISTENERS.lock().unwrap().iter().find(|l| l.data == e.data).map(|l| l.addr);
    match (want, have) {
        (Ok(a), Some(h)) if a == h => {}
        (Ok(a), _) => {
            stop(e);
            match tiny_http::Server::http(a) {
                Ok(server) => {
                    let server = Arc::new(server);
                    let stop = Arc::new(AtomicBool::new(false));
                    let (e2, stop2, srv) = (e.clone(), stop.clone(), server.clone());
                    std::thread::Builder::new().name("phone-listener".into()).spawn(move || serve(e2, srv, stop2)).ok();
                    LISTENERS.lock().unwrap().push(Listening { data: e.data.clone(), addr: a, server, stop });
                    set_problem(e, None);
                }
                Err(x) => set_problem(e, Some(format!("Could not listen on {a}: {x}"))),
            }
        }
        (Err(x), _) => {
            stop(e);
            set_problem(e, Some(x));
        }
    }
}

fn serve(e: Engine, server: Arc<tiny_http::Server>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::SeqCst) {
        let rq = match server.recv_timeout(Duration::from_secs(1)) {
            Ok(Some(rq)) => rq,
            Ok(None) => continue,
            Err(_) => break,
        };
        let e = e.clone();
        let stop = stop.clone();
        std::thread::spawn(move || one(&e, rq, &stop));
    }
}

fn header(rq: &tiny_http::Request, name: &str) -> Option<String> {
    rq.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str().to_string())
}

/// The phone's key from its cookie or bearer header.
pub fn key_of(cookie: Option<&str>, bearer: Option<&str>) -> Option<String> {
    if let Some(b) = bearer.and_then(|b| b.strip_prefix("Bearer ")) {
        return Some(b.trim().to_string());
    }
    cookie?.split(';').filter_map(|c| c.trim().split_once('=')).find(|(k, _)| *k == COOKIE).map(|(_, v)| v.trim().to_string())
}

fn one(e: &Engine, mut rq: tiny_http::Request, stop: &AtomicBool) {
    let url = rq.url().to_string();
    let path = url.split_once('?').map(|(p, _)| p).unwrap_or(&url);
    // Behind `tailscale serve` (HTTPS with the machine's name): the cookie gets `Secure`.
    let https = header(&rq, "X-Forwarded-Proto").is_some_and(|p| p.eq_ignore_ascii_case("https"));
    if rq.method().as_str() == "GET" && path == "/forge.apk" {
        let res = match apk_file().and_then(|p| std::fs::File::open(p).ok()) {
            Some(f) => {
                let name = apk_name();
                let _ = rq.respond(
                    tiny_http::Response::from_file(f)
                        .with_header(h("Content-Type", "application/vnd.android.package-archive"))
                        .with_header(h("Content-Disposition", &format!("attachment; filename=\"{name}\"")))
                        .with_header(h("Cache-Control", "no-store")),
                );
                return;
            }
            None => json_response(404, &json!({"error": format!("Forge has no copy of the Android app here: get {} from Forge's release page.", apk_name())}), None),
        };
        let _ = rq.respond(res);
        return;
    }
    let key = key_of(header(&rq, "Cookie").as_deref(), header(&rq, "Authorization").as_deref());
    let method = rq.method().as_str().to_string();
    let mut raw = vec![];
    let _ = rq.as_reader().take(1 << 20).read_to_end(&mut raw);
    let body: Value = if raw.is_empty() { Value::Null } else { serde_json::from_slice(&raw).unwrap_or(Value::Null) };
    let req = Req { method: &method, path, key, https, marked: header(&rq, "X-Forge-Phone").as_deref() == Some("1"), body };
    if method == "GET" && path == "/api/stream" {
        let Some(d) = req.key.as_deref().and_then(|k| devices::auth(e, k)) else {
            let _ = rq.respond(json_response(401, &json!({"error": "This phone is not paired (or was revoked)."}), None));
            return;
        };
        return stream(e, rq, &d, stop);
    }
    let r = handle(e, &req);
    let Reply::Json(code, v, cookie) = r;
    let _ = rq.respond(json_response(code, &v, cookie));
}

fn h(k: &str, v: &str) -> tiny_http::Header {
    tiny_http::Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("header")
}

fn json_response(code: u16, v: &Value, cookie: Option<String>) -> tiny_http::Response<std::io::Cursor<Vec<u8>>> {
    let mut r = tiny_http::Response::from_data(v.to_string().into_bytes()).with_status_code(code).with_header(h("Content-Type", "application/json")).with_header(h("Cache-Control", "no-store"));
    if let Some(c) = cookie {
        r.add_header(h("Set-Cookie", &c));
    }
    r
}

// requests --------------------------------------------------------------------------------------------------------------

pub struct Req<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub key: Option<String>,
    /// Reached over HTTPS (`tailscale serve` in front): the key cookie gets `Secure`.
    pub https: bool,
    /// The `X-Forge-Phone: 1` header.
    pub marked: bool,
    pub body: Value,
}

#[derive(Debug)]
pub enum Reply {
    /// Status, body, a Set-Cookie value.
    Json(u16, Value, Option<String>),
}

fn err(code: u16, m: impl Into<String>) -> Reply {
    Reply::Json(code, json!({"error": m.into()}), None)
}

fn ok(v: Value) -> Reply {
    Reply::Json(200, v, None)
}

static PAIR_TRIES: Mutex<Vec<Instant>> = Mutex::new(vec![]);

/// One request of the phone (everything but the stream). Pure over the engine: the tests call it directly.
pub fn handle(e: &Engine, r: &Req) -> Reply {
    if !r.path.starts_with("/api/") {
        return err(404, "not found");
    }
    if r.method != "GET" && !r.marked {
        return err(403, "missing X-Forge-Phone header");
    }
    if (r.method, r.path) == ("POST", "/api/pair") {
        {
            let mut g = PAIR_TRIES.lock().unwrap();
            g.retain(|t| t.elapsed() < Duration::from_secs(60));
            if g.len() >= 10 {
                return err(429, "Too many pairing tries: wait a minute.");
            }
            g.push(Instant::now());
        }
        let token = r.body["token"].as_str().unwrap_or("");
        return match devices::pair_finish(e, token, r.body["name"].as_str().unwrap_or("Phone")) {
            Ok((d, key)) => Reply::Json(200, json!({"device": d.view()}), Some(format!("{COOKIE}={key}; Path=/; Max-Age=31536000; HttpOnly; SameSite=Strict{}", if r.https { "; Secure" } else { "" }))),
            Err(x) => err(403, x),
        };
    }
    let Some(d) = r.key.as_deref().and_then(|k| devices::auth(e, k)) else {
        return err(401, "This phone is not paired (or was revoked). Pair it again from Forge: Settings > Phone.");
    };
    let s = super::settings(e);
    let seg: Vec<&str> = r.path.trim_start_matches('/').split('/').collect();
    match (r.method, seg.as_slice()) {
        ("GET", ["api", "me"]) => ok(json!({"device": d.view(), "alerts": s.alerts, "version": env!("CARGO_PKG_VERSION")})),
        ("GET", ["api", "health"]) => ok(data::health(e)),
        ("POST", ["api", "pin"]) => devices::set_pin(e, &d, r.body["pin"].as_str().unwrap_or(""), r.body["old"].as_str()).map(|_| ok(json!({"pin": true}))).unwrap_or_else(|x| err(400, x)),
        ("GET", ["api", "approvals"]) => ok(json!({"approvals": crate::approvals::list(e)})),
        ("POST", ["api", "approvals", id]) => answer(e, &d, id, &r.body),
        ("POST", ["api", "forget"]) => devices::revoke(e, &d.id).map(|_| Reply::Json(200, json!({"ok": true}), Some(format!("{COOKIE}=; Path=/; Max-Age=0; HttpOnly; SameSite=Strict")))).unwrap_or_else(|x| err(400, x)),
        _ => err(404, "not found"),
    }
}

/// The person's answer to an approval from the phone: what the window's click does, and only for approvals (the
/// phone is the person, paired by them). A `here_only` one (a new command, values leaving the engine) is answered at
/// the computer itself; from the phone its Allow also needs this phone's PIN. A Deny needs nothing more.
fn answer(e: &Engine, d: &devices::Device, id: &str, b: &Value) -> Reply {
    let Some(card) = crate::approvals::get(e, id) else { return err(404, format!("no approval {id}")) };
    let allow = b["allow"].as_bool().unwrap_or(false);
    if allow && card["hereOnly"] == true {
        if d.pin.is_none() {
            return err(409, "This one is for the computer itself. To allow it from this phone, set a PIN on the phone first.");
        }
        if let Err(x) = devices::check_pin(e, d, b["pin"].as_str().unwrap_or("")) {
            return err(403, x);
        }
    }
    match with_caller(Caller::Window, || crate::approvals::answer(e, id, allow, b["digest"].as_str().unwrap_or(""))) {
        Ok(v) => {
            let word = if allow { "allowed" } else { "denied" };
            e.store.add_event("phone.approval", card["project"].as_str(), Some(id), &format!("{word} from phone \"{}\": {}", d.name, card["title"].as_str().unwrap_or("")));
            ok(v)
        }
        Err((code, x)) => err(code, x),
    }
}

// the stream ------------------------------------------------------------------------------------------------------------

/// One open stream: counted, and its phone listed in [`WATCHING`] until it ends.
struct Slot(PathBuf, String);
impl Drop for Slot {
    fn drop(&mut self) {
        STREAMS.fetch_sub(1, Ordering::SeqCst);
        let mut g = WATCHING.lock().unwrap();
        if let Some(i) = g.iter().position(|(d, id)| d == &self.0 && id == &self.1) {
            g.remove(i);
        }
    }
}

/// Server-Sent Events, written straight to the socket (tiny_http's chunked writer would hold events back): a
/// `health` event at once and on every change, a keep-alive comment every 15 s.
fn stream(e: &Engine, rq: tiny_http::Request, d: &devices::Device, stop: &AtomicBool) {
    if STREAMS.fetch_add(1, Ordering::SeqCst) >= MAX_STREAMS {
        STREAMS.fetch_sub(1, Ordering::SeqCst);
        let _ = rq.respond(json_response(503, &json!({"error": "too many open streams"}), None));
        return;
    }
    WATCHING.lock().unwrap().push((e.data.clone(), d.id.clone()));
    let _slot = Slot(e.data.clone(), d.id.clone());
    e.bump();
    let mut w = rq.into_writer();
    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\nX-Accel-Buffering: no\r\n\r\n";
    if w.write_all(head.as_bytes()).is_err() {
        return;
    }
    let send = |w: &mut Box<dyn Write + Send>, v: &Value| -> bool { w.write_all(format!("event: health\ndata: {v}\n\n").as_bytes()).and_then(|_| w.flush()).is_ok() };
    let mut version = e.version();
    if !send(&mut w, &data::health(e)) {
        return;
    }
    let mut beat = Instant::now();
    while !stop.load(Ordering::SeqCst) && devices::get(e, &d.id).is_some() && crate::packages::installed(e, "phone") {
        let v = e.wait_change(version, Duration::from_secs(15));
        if v != version {
            version = v;
            if !send(&mut w, &data::health(e)) {
                return;
            }
        }
        if beat.elapsed() > Duration::from_secs(15) {
            beat = Instant::now();
            if w.write_all(b": keep-alive\n\n").and_then(|_| w.flush()).is_err() {
                return;
            }
        }
    }
}
