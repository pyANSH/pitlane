//! The share gateway: between Tailscale Serve and a shared app. Serve keeps the tailnet name as `Host`
//! (`laptop.x.ts.net:8444`), which dev servers with a host check refuse (Vite's "Blocked request", Django's
//! DisallowedHost, webpack's "Invalid Host header"). Here `/port/<n>/rest` goes to `127.0.0.1:<n>/rest` with
//! `Host: localhost:<n>`, WebSockets too (hot reload), so apps never need their config changed. A redirect to
//! `localhost:<n>` is turned back into the public address (`X-Forwarded-Host`, set by Serve).
//!
//! It holds no state (the port is in the path) and listens on 127.0.0.1 only. One request per connection
//! (`Connection: close` upstream), which keeps it small; upgrades are piped both ways as they are.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::access::{self, Verdict};

pub const PORT: u16 = 18044;
pub const PATH: &str = "/port/";

static OWNED: AtomicBool = AtomicBool::new(false);
/// Ports with an open share: the only ports the proxy forwards to. (Anything else on this computer, Forge's own API
/// included, is not reachable through a share link.)
static SHARED: Mutex<Vec<u16>> = Mutex::new(Vec::new());

/// A share is open on `port`: the proxy may forward to it.
pub fn allow(port: u16) {
    let mut g = SHARED.lock().unwrap_or_else(|e| e.into_inner());
    if !g.contains(&port) {
        g.push(port);
    }
}

/// The last share on `port` closed.
pub fn deny(port: u16) {
    SHARED.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| *p != port);
}

/// Forge's own ports this process listens on beyond the usual numbers (the API on a port set by hand): the engine
/// names them when it binds (L9).
static OWN: Mutex<Vec<u16>> = Mutex::new(Vec::new());

/// `port` is one of this Forge's own: no share ever reaches it. (Tests' engines don't name theirs: many run in one
/// process and their ports are reused by other tests' apps.)
pub fn own_port(port: u16) {
    let mut g = OWN.lock().unwrap_or_else(|e| e.into_inner());
    if port != 0 && !g.contains(&port) {
        g.push(port);
    }
}

/// Ports of Forge's own that no share ever reaches, whatever the list says (the proxy itself, the API and remote
/// listeners' usual numbers, and the ones this engine really bound).
fn forge_port(p: u16) -> bool {
    p == PORT || (7420..=7423).contains(&p) || OWN.lock().unwrap_or_else(|e| e.into_inner()).contains(&p)
}

/// Whether the proxy forwards to `port`: a share is open on it, and it isn't one of Forge's own.
pub fn allowed(port: u16) -> bool {
    !forge_port(port) && SHARED.lock().unwrap_or_else(|e| e.into_inner()).contains(&port)
}
static STARTING: Mutex<()> = Mutex::new(());

/// The proxy target for an app on a loopback port.
pub fn backend(port: u16) -> String {
    format!("http://127.0.0.1:{PORT}{PATH}{port}")
}

/// The proxy target for a named-person share: every request goes through its gate.
pub fn gated_backend(share: &str) -> String {
    format!("http://127.0.0.1:{PORT}{}{share}", access::PREFIX)
}

/// Listens once per process. False when another program holds the port: fine for open shares when that is another
/// Forge (it serves the same `/port/` paths), never for gated ones (it doesn't know this Forge's gates).
pub fn ensure() -> bool {
    let _one = STARTING.lock().unwrap();
    if OWNED.load(Ordering::SeqCst) {
        return true;
    }
    let Ok(l) = TcpListener::bind(("127.0.0.1", PORT)) else { return false };
    OWNED.store(true, Ordering::SeqCst);
    std::thread::spawn(move || {
        for c in l.incoming().flatten() {
            std::thread::spawn(move || handle(c));
        }
    });
    true
}

/// The app's port and its own path from a gateway path; None when it isn't one.
pub fn gateway_route(target: &str) -> Option<(u16, String)> {
    let rest = target.strip_prefix(PATH)?;
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let port: u16 = rest[..end].parse().ok().filter(|p| *p > 0)?;
    let tail = &rest[end..];
    Some((port, if tail.starts_with('/') { tail.to_string() } else { format!("/{tail}") }))
}

/// A redirect to the app's own localhost address, moved to the public one the visitor came in on.
pub fn public_location(location: &str, port: u16, fwd_host: Option<&str>, fwd_proto: Option<&str>) -> String {
    let Some(host) = fwd_host else { return location.to_string() };
    for scheme in ["http://", "https://"] {
        for h in ["localhost", "127.0.0.1", "[::1]"] {
            let local = format!("{scheme}{h}:{port}");
            if location.len() >= local.len()
                && location[..local.len()].eq_ignore_ascii_case(&local)
                && matches!(location[local.len()..].chars().next(), None | Some('/' | '?' | '#'))
            {
                let proto = if fwd_proto == Some("http") { "http" } else { "https" };
                return format!("{proto}://{host}{}", &location[local.len()..]);
            }
        }
    }
    location.to_string()
}

fn header<'a>(lines: &[&'a str], name: &str) -> Option<&'a str> {
    lines.iter().find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()))
}

/// The request head as it goes upstream: path without the gateway prefix, `Host: localhost:<n>`, and (unless it is
/// an upgrade) `Connection: close`. None when it isn't a gateway path.
pub struct Upstream {
    pub port: u16,
    pub head: String,
    pub upgrade: bool,
    pub fwd_host: Option<String>,
    pub fwd_proto: Option<String>,
}

pub fn rewrite_request(head: &str) -> Option<Upstream> {
    let lines: Vec<&str> = head.split("\r\n").filter(|l| !l.is_empty()).collect();
    let mut first = lines.first()?.split(' ');
    let (method, target, version) = (first.next()?, first.next()?, first.next()?);
    let (port, path) = gateway_route(target)?;
    let upgrade = header(&lines, "upgrade").is_some() && header(&lines, "connection").is_some_and(|c| c.to_ascii_lowercase().contains("upgrade"));
    let mut out = format!("{method} {path} {version}\r\n");
    for l in &lines[1..] {
        let name = l.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
        if name == "host" || (!upgrade && matches!(name.as_str(), "connection" | "keep-alive" | "proxy-connection")) {
            continue;
        }
        out.push_str(l);
        out.push_str("\r\n");
    }
    out.push_str(&format!("Host: localhost:{port}\r\n"));
    if !upgrade {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    Some(Upstream { port, head: out, upgrade, fwd_host: header(&lines, "x-forwarded-host").map(String::from), fwd_proto: header(&lines, "x-forwarded-proto").map(String::from) })
}

/// Reads up to the end of an HTTP head; returns (head, bytes read past it).
fn read_head(s: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let n = s.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(i + 4);
            return Some((String::from_utf8_lossy(&buf).into_owned(), rest));
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    }
}

fn plain(c: &mut TcpStream, code: &str, text: &str) {
    let _ = write!(c, "HTTP/1.1 {code}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
}

fn handle(mut client: TcpStream) {
    let _ = client.set_read_timeout(Some(Duration::from_secs(60)));
    let Some((head, mut rest)) = read_head(&mut client) else { return };
    let mut gated = None;
    if access::is_gated(&head) {
        let want = access::body_wanted(&head);
        let mut chunk = [0u8; 1024];
        while rest.len() < want {
            match client.read(&mut chunk) {
                Ok(n) if n > 0 => rest.extend_from_slice(&chunk[..n]),
                _ => break,
            }
        }
        match access::check(&head, &rest) {
            Some(Verdict::Forward(h)) => gated = Some(h),
            Some(Verdict::Reply(r)) => {
                let _ = client.write_all(r.as_bytes());
                let _ = client.shutdown(Shutdown::Both);
                return;
            }
            None => {
                plain(&mut client, "404 Not Found", "not a Forge share path\n");
                return;
            }
        }
    }
    let _ = client.set_read_timeout(None);
    let Some(Upstream { port, head: up_head, upgrade, fwd_host, fwd_proto }) = rewrite_request(gated.as_deref().unwrap_or(&head)) else {
        plain(&mut client, "404 Not Found", "not a Forge share path\n");
        return;
    };
    if !allowed(port) {
        plain(&mut client, "403 Forbidden", "No share is open on that port.\n");
        return;
    }
    let Ok(mut up) = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(5)) else {
        plain(&mut client, "502 Bad Gateway", &format!("Nothing is answering on port {port}: is the app running?\n"));
        return;
    };
    if up.write_all(up_head.as_bytes()).is_err() || up.write_all(&rest).is_err() {
        return;
    }
    // Client -> app (request body, websocket frames).
    if let (Ok(mut c2), Ok(mut u2)) = (client.try_clone(), up.try_clone()) {
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut c2, &mut u2);
            let _ = u2.shutdown(Shutdown::Write);
        });
    }
    if !upgrade {
        // The response head, with a localhost redirect moved to the public address.
        let Some((rhead, rrest)) = read_head(&mut up) else {
            let _ = client.shutdown(Shutdown::Both);
            return;
        };
        let mut out = String::with_capacity(rhead.len());
        for l in rhead.split("\r\n") {
            match l.split_once(':') {
                Some((k, v)) if k.trim().eq_ignore_ascii_case("location") => {
                    out.push_str(&format!("{k}: {}", public_location(v.trim(), port, fwd_host.as_deref(), fwd_proto.as_deref())));
                }
                _ => out.push_str(l),
            }
            out.push_str("\r\n");
        }
        let out = out.trim_end_matches("\r\n").to_string() + "\r\n\r\n";
        if client.write_all(out.as_bytes()).is_err() || client.write_all(&rrest).is_err() {
            return;
        }
    }
    let _ = std::io::copy(&mut up, &mut client);
    let _ = client.shutdown(Shutdown::Both);
    let _ = up.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_gate_runs_on_real_sockets() {
        use super::super::access;
        let app = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = app.local_addr().unwrap().port();
        let gw = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let gw_port = gw.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in gw.incoming().flatten() {
                std::thread::spawn(move || handle(c));
            }
        });
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for mut c in app.incoming().flatten() {
                let (h, _) = read_head(&mut c).unwrap();
                seen_tx.send(h).unwrap();
                let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            }
        });
        let ask = |parts: &[&[u8]]| {
            let mut c = TcpStream::connect(("127.0.0.1", gw_port)).unwrap();
            for p in parts {
                c.write_all(p).unwrap();
                c.flush().unwrap();
                std::thread::sleep(Duration::from_millis(30));
            }
            let mut out = String::new();
            c.read_to_string(&mut out).unwrap();
            out
        };
        allow(port);
        access::open("sh-sock", port, i64::MAX);
        let inv = access::add("sh-sock", "Sam").unwrap();
        let (_, code) = access::reveal("sh-sock", &inv.person_id).unwrap();

        let r = ask(&[b"GET /s/sh-sock/ HTTP/1.1\r\nHost: x\r\n\r\n"]);
        assert!(r.starts_with("HTTP/1.1 401"), "{r}");
        assert!(seen_rx.try_recv().is_err(), "the app must not be reached");

        // The form's body arrives after its head, as it can on a real connection.
        let body = format!("code={code}");
        let head = format!("POST /s/sh-sock/__forge/i/{} HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n", inv.token, body.len());
        let r = ask(&[head.as_bytes(), body.as_bytes()]);
        assert!(r.starts_with("HTTP/1.1 303"), "{r}");
        let cookie = r.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap().split(';').next().unwrap().to_string();

        let r = ask(&[format!("GET /s/sh-sock/page HTTP/1.1\r\nHost: x\r\nCookie: {cookie}\r\n\r\n").as_bytes()]);
        assert!(r.ends_with("ok"), "{r}");
        let seen = seen_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(seen.starts_with("GET /page HTTP/1.1"), "{seen}");
        assert!(!seen.contains("forge_s_"), "{seen}");

        access::close("sh-sock");
        let r = ask(&[format!("GET /s/sh-sock/page HTTP/1.1\r\nHost: x\r\nCookie: {cookie}\r\n\r\n").as_bytes()]);
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");
        assert!(seen_rx.try_recv().is_err());
    }

    use super::*;

    #[test]
    fn only_ports_with_an_open_share_are_reached() {
        // A real "app" on a port nobody shared, and a stand-in for Forge's own listener.
        let app = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = app.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h2 = hits.clone();
        std::thread::spawn(move || {
            for mut c in app.incoming().flatten() {
                h2.fetch_add(1, Ordering::SeqCst);
                let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            }
        });
        let gw = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let gw_port = gw.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in gw.incoming().flatten() {
                std::thread::spawn(move || handle(c));
            }
        });
        let get = |p: u16| {
            let mut c = TcpStream::connect(("127.0.0.1", gw_port)).unwrap();
            c.write_all(format!("GET /port/{p}/ HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes()).unwrap();
            let mut out = String::new();
            c.read_to_string(&mut out).unwrap();
            out
        };
        assert!(get(port).starts_with("HTTP/1.1 403"), "no share, no way in");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        allow(port);
        assert!(get(port).ends_with("ok"));
        deny(port);
        assert!(get(port).starts_with("HTTP/1.1 403"));
        // Forge's own ports are refused even if something listed them, a non-default API port too (L9).
        // (Port 1: no test listens there; a real engine names the port it bound.)
        own_port(1);
        for p in [PORT, 7420, 7423, 1] {
            allow(p);
            assert!(!allowed(p), "{p}");
            assert!(get(p).starts_with("HTTP/1.1 403"), "{p}");
            deny(p);
        }
    }

    #[test]
    fn routes_and_locations() {
        assert_eq!(gateway_route("/port/5173/src/main.ts?t=1"), Some((5173, "/src/main.ts?t=1".into())));
        assert_eq!(gateway_route("/port/5173"), Some((5173, "/".into())));
        assert_eq!(gateway_route("/port/5173?x=1"), Some((5173, "/?x=1".into())));
        assert_eq!(gateway_route("/port/0/"), None);
        assert_eq!(gateway_route("/port/99999/"), None);
        assert_eq!(gateway_route("/other"), None);
        assert_eq!(public_location("http://localhost:5173/login", 5173, Some("laptop.ts.net:8444"), Some("https")), "https://laptop.ts.net:8444/login");
        assert_eq!(public_location("http://127.0.0.1:5173", 5173, Some("h"), Some("http")), "http://h");
        assert_eq!(public_location("http://localhost:51730/x", 5173, Some("h"), None), "http://localhost:51730/x");
        assert_eq!(public_location("/relative", 5173, Some("h"), None), "/relative");
        assert_eq!(backend(5173), "http://127.0.0.1:18044/port/5173");
    }

    #[test]
    fn request_rewrite() {
        let head = "GET /port/3000/api/x HTTP/1.1\r\nHost: laptop.ts.net:8444\r\nConnection: keep-alive\r\nX-Forwarded-Host: laptop.ts.net:8444\r\nAccept: */*\r\n\r\n";
        let u = rewrite_request(head).unwrap();
        assert_eq!((u.port, u.upgrade, u.fwd_host.as_deref()), (3000, false, Some("laptop.ts.net:8444")));
        assert_eq!(u.head, "GET /api/x HTTP/1.1\r\nX-Forwarded-Host: laptop.ts.net:8444\r\nAccept: */*\r\nHost: localhost:3000\r\nConnection: close\r\n\r\n");
        let ws = "GET /port/5173/?token=x HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        let u = rewrite_request(ws).unwrap();
        assert!(u.upgrade && u.head.contains("Connection: Upgrade\r\n") && u.head.contains("Host: localhost:5173") && !u.head.contains("Connection: close"));
        assert!(rewrite_request("GET /nope HTTP/1.1\r\n\r\n").is_none());
    }

    #[test]
    fn proxies_with_local_host() {
        // A tiny app on a free port that answers with the Host it saw and redirects.
        let app = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = app.local_addr().unwrap().port();
        allow(port);
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = app.accept() {
                let (head, _) = read_head(&mut s).unwrap();
                let host = head.lines().find(|l| l.starts_with("Host:")).unwrap_or("").to_string();
                let body = format!("{} {}", head.lines().next().unwrap_or(""), host);
                let _ = write!(s, "HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/next\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            }
        });
        let gw = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let gport = gw.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((c, _)) = gw.accept() {
                handle(c);
            }
        });
        let mut c = TcpStream::connect(("127.0.0.1", gport)).unwrap();
        write!(c, "GET /port/{port}/hello HTTP/1.1\r\nHost: laptop.ts.net\r\nX-Forwarded-Host: laptop.ts.net\r\nX-Forwarded-Proto: https\r\n\r\n").unwrap();
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        assert!(out.contains("Location: https://laptop.ts.net/next"), "{out}");
        assert!(out.contains(&format!("GET /hello HTTP/1.1 Host: localhost:{port}")), "{out}");
    }
}
