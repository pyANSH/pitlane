//! Named-person shares: the gate in front of an app on Funnel. Serve points at `/s/<shareId>` on the share gateway and
//! every request passes through here. A person gets an invite link and, separately, an access code; the link alone
//! opens nothing. Right code: a session cookie for that share. Wrong code five times: that invite is dead.
//!
//! Everything lives in memory: these shares close when Forge restarts, like every share on the internet. Only hashes
//! of invite tokens, codes and sessions are kept, except a new invite's link and code, held until the window shows
//! them once. Unknown, expired or revoked means refused; nothing here ever falls through to the app.

use super::dec;
use crate::store;
use crate::vault::{hex, random_bytes};
use ring::digest;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

pub const PREFIX: &str = "/s/";
const INVITE: &str = "/__forge/i/";
const MAX_TRIES: u32 = 5;
const MAX_PEOPLE: usize = 20;
const MAX_SESSIONS: usize = 8;
const MAX_BODY: usize = 4096;
/// No 0/O or 1/I/L: codes get read out loud.
const CODE_CHARS: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";

struct Person {
    id: String,
    name: String,
    token: Vec<u8>,
    code: Vec<u8>,
    tries: u32,
    revoked: bool,
    sessions: Vec<Vec<u8>>,
    last_seen: Option<i64>,
    /// (invite token, code) until the window shows them.
    reveal: Option<(String, String)>,
}

impl Person {
    fn locked(&self) -> bool {
        self.tries >= MAX_TRIES
    }
    fn live(&self) -> bool {
        !self.revoked && !self.locked()
    }
}

struct Gate {
    port: u16,
    expires_at: i64,
    people: Vec<Person>,
}

static GATES: LazyLock<Mutex<HashMap<String, Gate>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn sha(b: &[u8]) -> Vec<u8> {
    digest::digest(&digest::SHA256, b).as_ref().to_vec()
}

fn new_code() -> String {
    let mut out = String::with_capacity(8);
    while out.len() < 8 {
        let b: [u8; 32] = random_bytes();
        // 248 is the largest multiple of the alphabet's 31 characters: no bias.
        out.extend(b.iter().filter(|x| **x < 248).map(|x| CODE_CHARS[*x as usize % CODE_CHARS.len()] as char).take(8 - out.len()));
    }
    out
}

/// A typed code as stored: `abcd-efgh` and `ABCD EFGH` are the same code.
fn normal_code(s: &str) -> String {
    s.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_uppercase()).collect()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 40 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn cookie_name(id: &str) -> String {
    format!("forge_s_{id}")
}

pub fn open(share: &str, port: u16, expires_at: i64) {
    GATES.lock().unwrap().insert(share.to_string(), Gate { port, expires_at, people: vec![] });
}

pub fn close(share: &str) {
    GATES.lock().unwrap().remove(share);
}

pub fn exists(share: &str) -> bool {
    GATES.lock().unwrap().contains_key(share)
}

pub fn set_expiry(share: &str, expires_at: i64) {
    if let Some(g) = GATES.lock().unwrap().get_mut(share) {
        g.expires_at = expires_at;
    }
}

pub struct Invite {
    pub person_id: String,
    pub token: String,
}

/// Adds a person to an open gate. The code is only held for `reveal`; it is never returned here.
pub fn add(share: &str, name: &str) -> Result<Invite, String> {
    let mut g = GATES.lock().unwrap();
    let gate = g.get_mut(share).ok_or("that share is closed")?;
    if gate.people.len() >= MAX_PEOPLE {
        return Err(format!("A share can have up to {MAX_PEOPLE} people."));
    }
    let (token, code, id) = (hex(&random_bytes::<32>()), new_code(), format!("p-{}", hex(&random_bytes::<4>())));
    gate.people.push(Person {
        id: id.clone(),
        name: name.to_string(),
        token: sha(token.as_bytes()),
        code: sha(code.as_bytes()),
        tries: 0,
        revoked: false,
        sessions: vec![],
        last_seen: None,
        reveal: Some((token.clone(), code)),
    });
    Ok(Invite { person_id: id, token })
}

/// The invite's token and code, once: a second call gets nothing.
pub fn reveal(share: &str, person: &str) -> Option<(String, String)> {
    GATES.lock().unwrap().get_mut(share)?.people.iter_mut().find(|p| p.id == person)?.reveal.take()
}

/// Ends one person's access now: their link, code and open sessions. False when there is no such person.
pub fn revoke(share: &str, person: &str) -> bool {
    let mut g = GATES.lock().unwrap();
    let Some(p) = g.get_mut(share).and_then(|g| g.people.iter_mut().find(|p| p.id == person)) else { return false };
    p.revoked = true;
    p.sessions.clear();
    p.reveal = None;
    true
}

/// Names and states only: never a token, code or session.
pub fn people(share: &str) -> Vec<Value> {
    let g = GATES.lock().unwrap();
    let Some(gate) = g.get(share) else { return vec![] };
    gate.people
        .iter()
        .map(|p| {
            let state = if p.revoked {
                "revoked"
            } else if p.locked() {
                "locked"
            } else if p.last_seen.is_some() {
                "opened"
            } else {
                "waiting"
            };
            json!({"id": p.id, "name": p.name, "state": state, "lastSeen": p.last_seen, "codeWaiting": p.reveal.is_some()})
        })
        .collect()
}

/// What to do with a request on a gated path.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// On to the app: this head, on a `/port/<n>` path, with Forge's cookie taken out.
    Forward(String),
    /// A complete HTTP response.
    Reply(String),
}

pub fn is_gated(head: &str) -> bool {
    head.split(' ').nth(1).is_some_and(|t| t.starts_with(PREFIX))
}

fn content_length(head: &str) -> usize {
    head.split("\r\n").find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse().ok())).unwrap_or(0)
}

/// How much body `check` needs: only the code form has one worth reading, and never more than a form's worth.
pub fn body_wanted(head: &str) -> usize {
    let posted_form = head.starts_with("POST ") && head.split(' ').nth(1).is_some_and(|t| t.contains(INVITE));
    if posted_form { content_length(head).min(MAX_BODY) } else { 0 }
}

fn reply(status: &str, extra: &str, html: &str) -> Verdict {
    Verdict::Reply(format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nX-Content-Type-Options: nosniff\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; form-action 'self'\r\n{extra}\r\n{html}",
        html.len()
    ))
}

const STYLE: &str = "body{font:16px system-ui,sans-serif;background:#111;color:#eee;display:grid;place-items:center;min-height:100vh;margin:0;padding:16px;box-sizing:border-box}main{max-width:340px;width:100%}h1{font-size:20px;margin:0 0 8px}p{color:#aaa;margin:0 0 16px}.e{color:#f88}input,button{width:100%;box-sizing:border-box;font:inherit;padding:10px;border-radius:6px;border:1px solid #444;background:#1c1c1c;color:#eee}input{letter-spacing:.15em;margin-bottom:8px}button{background:#eee;color:#111;border:0;font-weight:600}";

fn page(title: &str, text: &str, form: bool, error: &str) -> String {
    let form = if form { r#"<form method="post" autocomplete="off"><input name="code" required autofocus aria-label="Access code" placeholder="Access code"><button>Open</button></form>"# } else { "" };
    let error = if error.is_empty() { String::new() } else { format!(r#"<p class="e">{error}</p>"#) };
    format!(r#"<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title}</title><style>{STYLE}</style><main><h1>{title}</h1><p>{text}</p>{error}{form}</main>"#)
}

fn ended() -> Verdict {
    reply("404 Not Found", "", &page("This link has ended", "Ask the person who shared it for a new one.", false, ""))
}

/// (method, share id, the app's path, HTTP version) of a gated request line.
fn parse(first: &str) -> Option<(&str, &str, &str, &str)> {
    let mut f = first.split(' ');
    let (method, target, version) = (f.next()?, f.next()?, f.next()?);
    let rest = target.strip_prefix(PREFIX)?;
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    valid_id(&rest[..end]).then(|| (method, &rest[..end], &rest[end..], version))
}

fn cookie_value<'a>(lines: &[&'a str], name: &str) -> Option<&'a str> {
    lines.iter().filter_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("cookie"))).find_map(|(_, v)| v.split(';').find_map(|c| c.trim().split_once('=').filter(|(k, _)| *k == name).map(|x| x.1)))
}

/// The head for the app: the gateway's own path, and no Forge cookie for it to log or leak.
fn forward_head(lines: &[&str], method: &str, port: u16, tail: &str, version: &str, cookie: &str) -> String {
    let mut out = format!("{method} {}{port}{tail} {version}\r\n", super::proxy::PATH);
    for l in lines.iter().skip(1).filter(|l| !l.is_empty()) {
        match l.split_once(':') {
            Some((k, v)) if k.trim().eq_ignore_ascii_case("cookie") => {
                let kept: Vec<&str> = v.split(';').map(str::trim).filter(|c| !c.is_empty() && c.split('=').next() != Some(cookie)).collect();
                if !kept.is_empty() {
                    out.push_str(&format!("{k}: {}\r\n", kept.join("; ")));
                }
            }
            _ => {
                out.push_str(l);
                out.push_str("\r\n");
            }
        }
    }
    out.push_str("\r\n");
    out
}

fn invite(gate_id: &str, gate: &mut Gate, token: &str, method: &str, body: &[u8], now: i64) -> Verdict {
    let hash = sha(token.as_bytes());
    let expires_at = gate.expires_at;
    let Some(p) = gate.people.iter_mut().find(|p| p.token == hash && p.live()) else { return ended() };
    const TITLE: &str = "Enter your access code";
    const TEXT: &str = "The person who shared this gave you a code. Enter it to open the app.";
    match method {
        "GET" => reply("200 OK", "", &page(TITLE, TEXT, true, "")),
        "POST" => {
            let form = String::from_utf8_lossy(body);
            let typed = form.split('&').find_map(|kv| kv.strip_prefix("code=")).map(dec).unwrap_or_default();
            if sha(normal_code(&typed).as_bytes()) != p.code {
                p.tries += 1;
                if p.locked() {
                    p.sessions.clear();
                    p.reveal = None;
                    return reply("403 Forbidden", "", &page("This invite is locked", "Too many wrong codes. Ask for a new invite.", false, ""));
                }
                return reply("401 Unauthorized", "", &page(TITLE, TEXT, true, "That code isn't right."));
            }
            p.tries = 0;
            let b: [u8; 32] = random_bytes();
            let session = hex(&b);
            if p.sessions.len() >= MAX_SESSIONS {
                p.sessions.remove(0);
            }
            p.sessions.push(sha(session.as_bytes()));
            p.last_seen = Some(now);
            let age = ((expires_at - now) / 1000).max(0);
            reply("303 See Other", &format!("Location: /\r\nSet-Cookie: {}={session}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age={age}\r\n", cookie_name(gate_id)), "")
        }
        _ => reply("405 Method Not Allowed", "", ""),
    }
}

/// The gate's decision for one request, None when it isn't a well-formed gated path (the gateway then refuses it).
pub fn check(head: &str, body: &[u8]) -> Option<Verdict> {
    check_at(head, body, store::now())
}

fn check_at(head: &str, body: &[u8], now: i64) -> Option<Verdict> {
    let lines: Vec<&str> = head.split("\r\n").collect();
    let (method, id, tail, version) = parse(lines.first()?)?;
    let mut g = GATES.lock().unwrap();
    let Some(gate) = g.get_mut(id) else { return Some(ended()) };
    if now >= gate.expires_at {
        return Some(ended());
    }
    let path = tail.split('?').next().unwrap_or("");
    if let Some(token) = path.strip_prefix(INVITE) {
        return Some(invite(id, gate, token, method, body, now));
    }
    let name = cookie_name(id);
    let session = cookie_value(&lines, &name).map(|v| sha(v.as_bytes()));
    let Some(p) = session.and_then(|s| gate.people.iter_mut().find(|p| p.live() && p.sessions.contains(&s))) else {
        return Some(reply("401 Unauthorized", "", &page("This app is private", "Open the invite link you were sent.", false, "")));
    };
    p.last_seen = Some(now);
    Some(Verdict::Forward(forward_head(&lines, method, gate.port, tail, version, &name)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::random_hex;

    const FAR: i64 = 9_000_000_000_000;

    fn gate() -> (String, Invite, String) {
        let id = format!("sh-{}", random_hex(4));
        open(&id, 5173, FAR);
        let inv = add(&id, "Sam").unwrap();
        let (_, code) = reveal(&id, &inv.person_id).unwrap();
        (id, inv, code)
    }

    fn get(id: &str, tail: &str, cookie: Option<&str>) -> String {
        let c = cookie.map(|c| format!("Cookie: {c}\r\n")).unwrap_or_default();
        format!("GET {PREFIX}{id}{tail} HTTP/1.1\r\nHost: x\r\n{c}\r\n")
    }

    fn post_code(id: &str, token: &str, code: &str) -> Verdict {
        let head = format!("POST {PREFIX}{id}{INVITE}{token} HTTP/1.1\r\nHost: x\r\n\r\n");
        check_at(&head, format!("code={code}").as_bytes(), 1000).unwrap()
    }

    fn cookie_from(v: &Verdict) -> String {
        let Verdict::Reply(r) = v else { panic!("expected a reply") };
        assert!(r.starts_with("HTTP/1.1 303"), "{r}");
        r.lines().find_map(|l| l.strip_prefix("Set-Cookie: ")).unwrap().split(';').next().unwrap().to_string()
    }

    fn status(v: &Verdict) -> &str {
        match v {
            Verdict::Reply(r) => r.split("\r\n").next().unwrap(),
            Verdict::Forward(_) => "forward",
        }
    }

    #[test]
    fn link_alone_opens_nothing() {
        let (id, inv, _) = gate();
        assert_eq!(status(&check_at(&get(&id, "/", None), b"", 1).unwrap()), "HTTP/1.1 401 Unauthorized");
        let form = check_at(&get(&id, &format!("{INVITE}{}", inv.token), None), b"", 1).unwrap();
        assert_eq!(status(&form), "HTTP/1.1 200 OK");
        assert_eq!(status(&check_at(&get(&id, "/", Some("forge_s_other=1")), b"", 1).unwrap()), "HTTP/1.1 401 Unauthorized");
        close(&id);
    }

    #[test]
    fn right_code_gives_a_session_and_the_cookie_stays_out_of_the_app() {
        let (id, inv, code) = gate();
        let lower: String = format!("{}-{}", &code[..4], &code[4..]).to_ascii_lowercase();
        let v = post_code(&id, &inv.token, &lower);
        let cookie = cookie_from(&v);
        let Verdict::Reply(r) = &v else { unreachable!() };
        assert!(r.contains("HttpOnly; Secure; SameSite=Lax"));
        let Some(Verdict::Forward(head)) = check_at(&get(&id, "/a?b=1", Some(&format!("theme=dark; {cookie}; x=y"))), b"", 2) else { panic!() };
        assert!(head.starts_with("GET /port/5173/a?b=1 HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("Cookie: theme=dark; x=y\r\n"), "{head}");
        assert!(!head.contains("forge_s_"), "{head}");
        let Some(Verdict::Forward(only)) = check_at(&get(&id, "", Some(&cookie)), b"", 2) else { panic!() };
        assert!(only.starts_with("GET /port/5173 HTTP/1.1"), "{only}");
        assert!(!only.to_ascii_lowercase().contains("cookie:"), "{only}");
        close(&id);
    }

    #[test]
    fn five_wrong_codes_kill_the_invite() {
        let (id, inv, code) = gate();
        for _ in 0..4 {
            assert_eq!(status(&post_code(&id, &inv.token, "WRONG")), "HTTP/1.1 401 Unauthorized");
        }
        assert_eq!(status(&post_code(&id, &inv.token, "WRONG")), "HTTP/1.1 403 Forbidden");
        assert_eq!(status(&post_code(&id, &inv.token, &code)), "HTTP/1.1 404 Not Found");
        assert_eq!(people(&id)[0]["state"], "locked");
        close(&id);
    }

    #[test]
    fn revoked_expired_and_closed_are_refused() {
        let (id, inv, code) = gate();
        let cookie = cookie_from(&post_code(&id, &inv.token, &code));
        assert!(matches!(check_at(&get(&id, "/", Some(&cookie)), b"", 2), Some(Verdict::Forward(_))));
        assert_eq!(status(&check_at(&get(&id, "/", Some(&cookie)), b"", FAR).unwrap()), "HTTP/1.1 404 Not Found");
        assert!(revoke(&id, &inv.person_id));
        assert_eq!(status(&check_at(&get(&id, "/", Some(&cookie)), b"", 2).unwrap()), "HTTP/1.1 401 Unauthorized");
        assert_eq!(status(&post_code(&id, &inv.token, &code)), "HTTP/1.1 404 Not Found");
        close(&id);
        assert_eq!(status(&check_at(&get(&id, "/", Some(&cookie)), b"", 2).unwrap()), "HTTP/1.1 404 Not Found");
    }

    #[test]
    fn websocket_upgrade_needs_the_session() {
        let (id, _, _) = gate();
        let head = format!("GET {PREFIX}{id}/ws HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n");
        assert_eq!(status(&check_at(&head, b"", 1).unwrap()), "HTTP/1.1 401 Unauthorized");
        close(&id);
    }

    #[test]
    fn nothing_secret_in_the_view_and_codes_show_once() {
        let id = format!("sh-{}", random_hex(4));
        open(&id, 1, FAR);
        let inv = add(&id, "Sam").unwrap();
        assert_eq!(people(&id)[0]["codeWaiting"], true);
        let (token, code) = reveal(&id, &inv.person_id).unwrap();
        assert_eq!(token, inv.token);
        assert!(reveal(&id, &inv.person_id).is_none());
        let view = serde_json::to_string(&people(&id)).unwrap();
        assert!(!view.contains(&token) && !view.contains(&code), "{view}");
        assert_eq!(code.len(), 8);
        assert!(code.bytes().all(|b| CODE_CHARS.contains(&b)));
        close(&id);
    }

    #[test]
    fn malformed_ids_are_not_gated_paths() {
        assert!(check_at("GET /s/a%20b/ HTTP/1.1\r\n\r\n", b"", 1).is_none());
        assert!(check_at("GET /port/5173/ HTTP/1.1\r\n\r\n", b"", 1).is_none());
    }

    #[test]
    fn only_the_code_form_reads_a_body() {
        let big = format!("POST {PREFIX}x{INVITE}t HTTP/1.1\r\nContent-Length: 999999\r\n\r\n");
        assert_eq!(body_wanted(&big), MAX_BODY);
        assert_eq!(body_wanted(&format!("POST {PREFIX}x/upload HTTP/1.1\r\nContent-Length: 10\r\n\r\n")), 0);
    }
}
