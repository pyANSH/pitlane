//! The name proxy: `http://<service>.<project>.localhost` -> `127.0.0.1:<the service's port>`. Browsers resolve every
//! `*.localhost` name to this computer on their own (RFC 6761), so no hosts file and no DNS. The request goes on with
//! `Host: localhost:<port>` (dev servers with a host check accept it: Vite, Django, webpack) plus `X-Forwarded-Host`,
//! WebSockets too (hot reload); a redirect to `localhost:<port>` comes back as the name. One request per connection
//! (`Connection: close` upstream), like the share gateway (`ext::network::proxy`). Listens on loopback only. The
//! same handler serves the HTTPS listener: the client is then a [`super::tls::TlsStream`] and `proto` is `https`.

use super::Route;
use super::tls::Conn;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::time::Duration;

/// Reads up to the end of an HTTP head; returns (head, bytes read past it).
pub fn read_head<R: Read>(s: &mut R) -> Option<(String, Vec<u8>)> {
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

fn header<'a>(lines: &[&'a str], name: &str) -> Option<&'a str> {
    lines.iter().skip(1).find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()))
}

/// The name asked for, without its port, lower case (`Host: Web.Shop.localhost:8080` -> `web.shop.localhost`).
pub fn host_of(head: &str) -> Option<String> {
    let lines: Vec<&str> = head.split("\r\n").collect();
    let h = header(&lines, "host")?;
    let h = if h.starts_with('[') { h } else { h.split(':').next().unwrap_or(h) };
    Some(h.trim_end_matches('.').to_ascii_lowercase())
}

/// The request head as it goes to the app: `Host: localhost:<port>`, `X-Forwarded-Host` / `-Proto` (`proto`: `http`
/// or `https`), and (unless it is an upgrade) `Connection: close`. Second: whether it is an upgrade.
pub fn rewrite(head: &str, port: u16, proto: &str) -> Option<(String, bool)> {
    let lines: Vec<&str> = head.split("\r\n").filter(|l| !l.is_empty()).collect();
    let first = lines.first()?;
    let host = header(&lines, "host").unwrap_or("");
    let upgrade = header(&lines, "upgrade").is_some() && header(&lines, "connection").is_some_and(|c| c.to_ascii_lowercase().contains("upgrade"));
    let mut out = format!("{first}\r\n");
    for l in &lines[1..] {
        let name = l.split(':').next().unwrap_or("").trim().to_ascii_lowercase();
        if matches!(name.as_str(), "host" | "x-forwarded-host" | "x-forwarded-proto") || (!upgrade && matches!(name.as_str(), "connection" | "keep-alive" | "proxy-connection")) {
            continue;
        }
        out.push_str(l);
        out.push_str("\r\n");
    }
    out.push_str(&format!("Host: localhost:{port}\r\nX-Forwarded-Host: {host}\r\nX-Forwarded-Proto: {proto}\r\n"));
    if !upgrade {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    Some((out, upgrade))
}

fn plain<C: Write>(c: &mut C, code: &str, text: &str) {
    let _ = write!(c, "HTTP/1.1 {code}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
}

/// Serves one connection. `find`: the route for a name (the engine's table, looked up again when it misses);
/// `proto`: the scheme the client came in on.
pub fn handle<C: Conn>(mut client: C, proto: &str, find: &dyn Fn(&str) -> Option<Route>, known: &dyn Fn() -> Vec<String>) {
    let _ = client.set_read_timeout(Some(Duration::from_secs(60)));
    let Some((head, rest)) = read_head(&mut client) else { return };
    let Some(host) = host_of(&head) else {
        plain(&mut client, "400 Bad Request", "No Host header.\n");
        return;
    };
    let Some(route) = find(&host) else {
        let names = known();
        let list = if names.is_empty() { "No app runs in Forge right now.".to_string() } else { format!("Names Forge knows:\n{}", names.iter().map(|n| format!("  {proto}://{n}")).collect::<Vec<_>>().join("\n")) };
        plain(&mut client, "404 Not Found", &format!("Forge has no app named {host}.\n{list}\n"));
        return;
    };
    let Some((up_head, upgrade)) = rewrite(&head, route.port, proto) else { return };
    let _ = client.set_read_timeout(None);
    let Ok(mut up) = TcpStream::connect_timeout(&([127, 0, 0, 1], route.port).into(), Duration::from_secs(5)) else {
        plain(&mut client, "502 Bad Gateway", &format!("{} ({} of {}) isn't answering on port {}: is it running in Forge?\n", host, route.service, route.project, route.port));
        return;
    };
    if up.write_all(up_head.as_bytes()).is_err() || up.write_all(&rest).is_err() {
        return;
    }
    if let (Ok(mut c2), Ok(mut u2)) = (client.try_clone(), up.try_clone()) {
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut c2, &mut u2);
            let _ = u2.shutdown(Shutdown::Write);
        });
    }
    if !upgrade {
        let Some((rhead, rrest)) = read_head(&mut up) else {
            let _ = client.shutdown(Shutdown::Both);
            return;
        };
        let fwd = header_raw(&head, "host");
        let mut out = String::with_capacity(rhead.len());
        for l in rhead.split("\r\n") {
            match l.split_once(':') {
                Some((k, v)) if k.trim().eq_ignore_ascii_case("location") => {
                    out.push_str(&format!("{k}: {}", crate::ext::network::proxy::public_location(v.trim(), route.port, fwd.as_deref(), Some(proto))));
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

fn header_raw(head: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = head.split("\r\n").collect();
    header(&lines, name).map(String::from)
}

/// Listens on 127.0.0.1 (and ::1 when it can) at `port`, else at `fallback`. The port it got.
pub fn listen(port: u16, fallback: u16) -> Option<(u16, Vec<TcpListener>)> {
    for p in [port, fallback] {
        if let Ok(l4) = TcpListener::bind(("127.0.0.1", p)) {
            let mut v = vec![l4];
            if let Ok(l6) = TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, p)) {
                v.push(l6);
            }
            return Some((p, v));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_are_rewritten_for_the_app() {
        let head = "GET /x?y=1 HTTP/1.1\r\nHost: Web.Shop.localhost:8780\r\nConnection: keep-alive\r\nAccept: */*\r\n\r\n";
        assert_eq!(host_of(head).as_deref(), Some("web.shop.localhost"));
        let (out, up) = rewrite(head, 3000, "http").unwrap();
        assert!(!up);
        assert!(out.starts_with("GET /x?y=1 HTTP/1.1\r\nAccept: */*\r\nHost: localhost:3000\r\nX-Forwarded-Host: Web.Shop.localhost:8780\r\nX-Forwarded-Proto: http\r\nConnection: close\r\n\r\n"), "{out}");
        let ws = "GET /hmr HTTP/1.1\r\nHost: web.shop.localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n";
        let (out, up) = rewrite(ws, 5173, "https").unwrap();
        assert!(up && out.contains("Connection: Upgrade\r\n") && !out.contains("Connection: close") && out.contains("X-Forwarded-Proto: https\r\n"), "{out}");
    }

    #[test]
    fn a_name_reaches_its_app_on_real_sockets() {
        let app = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = app.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            for mut c in app.incoming().flatten() {
                let (h, _) = read_head(&mut c).unwrap();
                tx.send(h).unwrap();
                let _ = c.write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/login\r\nContent-Length: 2\r\n\r\nok").as_bytes());
            }
        });
        let gw = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let gw_port = gw.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in gw.incoming().flatten() {
                std::thread::spawn(move || {
                    let find = |h: &str| (h == "web.shop.localhost").then(|| Route { host: h.into(), project: "shop".into(), service: "web".into(), port });
                    handle(c, "http", &find, &|| vec!["web.shop.localhost".into()]);
                });
            }
        });
        let ask = |host: &str| {
            let mut c = TcpStream::connect(("127.0.0.1", gw_port)).unwrap();
            c.write_all(format!("GET /a HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes()).unwrap();
            let mut out = String::new();
            c.read_to_string(&mut out).unwrap();
            out
        };
        let r = ask(&format!("web.shop.localhost:{gw_port}"));
        assert!(r.starts_with("HTTP/1.1 302"), "{r}");
        assert!(r.contains(&format!("Location: http://web.shop.localhost:{gw_port}/login")), "{r}");
        let seen = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(seen.contains(&format!("Host: localhost:{port}")), "{seen}");
        let r = ask("api.shop.localhost");
        assert!(r.starts_with("HTTP/1.1 404") && r.contains("http://web.shop.localhost"), "{r}");
    }
}
