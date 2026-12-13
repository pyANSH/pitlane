//! network: this computer's Tailscale (status, login) and shares of a running service on the tailnet (Serve) or the
//! internet (Funnel, with an expiry, or for one named person behind a gate).
//!
//! Every share is a supervised process, so stopping Forge stops it. Pseudo-project in the supervisor and the logs:
//! `_shares` (tailscale serve / funnel). It starts with `_`, which a project id (a slug) never does.
//!
//! The tables of the AWS tunnels, gateways and machines this module once had stay in its migration, unused.

pub mod proxy;
mod access;
pub(crate) mod shares;
pub mod tailscale;

use super::Routed;
use crate::engine::Engine;
use crate::mcp::{n, req, s, tool};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tiny_http::Method;

/// Tunnels limited to some environments (comma-separated slugs, empty = all).
pub const TUNNEL_ENVS: &str = "ALTER TABLE aws_tunnels ADD COLUMN envs TEXT NOT NULL DEFAULT '';";

pub const SCHEMA: &str = r#"
CREATE TABLE project_aws (
  project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE, profile TEXT NOT NULL, region TEXT);
CREATE TABLE aws_tunnels (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, project_id TEXT REFERENCES projects(id) ON DELETE CASCADE,
  profile TEXT NOT NULL, region TEXT, target TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('remote-host','instance')),
  remote_host TEXT, remote_port INTEGER NOT NULL CHECK (remote_port BETWEEN 1 AND 65535),
  local_port INTEGER NOT NULL CHECK (local_port BETWEEN 1 AND 65535), auto_start INTEGER NOT NULL DEFAULT 1,
  wanted INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL);
CREATE TABLE shares (
  id TEXT PRIMARY KEY, service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  kind TEXT NOT NULL CHECK (kind IN ('internal','external','person')), url TEXT NOT NULL, recipient TEXT,
  created_at INTEGER NOT NULL, expires_at INTEGER, closed_at INTEGER,
  CHECK (kind <> 'external' OR expires_at IS NOT NULL));
CREATE INDEX shares_open ON shares(service_id) WHERE closed_at IS NULL;
CREATE TABLE service_flags (
  service_id TEXT PRIMARY KEY REFERENCES services(id) ON DELETE CASCADE, internal_only INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL);
CREATE TABLE gateways (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, name TEXT NOT NULL,
  port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535), created_at INTEGER NOT NULL, UNIQUE (project_id, name));
CREATE TABLE gateway_routes (
  id TEXT PRIMARY KEY, gateway_id TEXT NOT NULL REFERENCES gateways(id) ON DELETE CASCADE, path TEXT NOT NULL,
  to_service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE, strip_prefix INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, UNIQUE (gateway_id, path));
CREATE TABLE machines (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('pc','ec2','work','server')),
  tailnet_name TEXT, host TEXT, ssh_user TEXT, ssh_port INTEGER NOT NULL DEFAULT 22, os TEXT,
  role TEXT NOT NULL DEFAULT 'managed' CHECK (role IN ('managed','ssh-only')), created_at INTEGER NOT NULL);
"#;

pub(crate) type Res = Result<Value, (u16, String)>;

pub(crate) fn bad(m: impl Into<String>) -> (u16, String) {
    (400, m.into())
}
pub(crate) fn not_found(what: &str) -> (u16, String) {
    (404, format!("no {what}"))
}

/// `%3A` -> `:` (path segments arrive encoded; service ids hold a colon).
pub(crate) fn dec(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One argument of a command line run through the OS shell (`$SHELL -lc` / `cmd /C`): left alone when it is plain,
/// quoted otherwise. Inputs are validated before they get here; this only keeps paths with spaces whole.
pub(crate) fn shq(s: &str) -> String {
    let plain = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@,+".contains(c) || (cfg!(windows) && c == '\\'));
    if plain {
        s.to_string()
    } else if cfg!(windows) {
        format!("\"{}\"", s.replace('"', ""))
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// The first JSON object in a command's output (run_capture appends stderr after stdout).
pub(crate) fn first_json(text: &str) -> Option<Value> {
    let i = text.find(['{', '['])?;
    serde_json::Deserializer::from_str(&text[i..]).into_iter::<Value>().next()?.ok()
}

/// The last line worth showing from a command's output.
pub(crate) fn last_line(text: &str) -> String {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("").to_string()
}

pub(crate) fn short_id() -> String {
    let b: [u8; 4] = crate::vault::random_bytes();
    crate::vault::hex(&b)
}

/// A one-shot console command without a window on Windows.
pub(crate) fn quiet(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let _ = cmd;
}

// interactive jobs: `tailscale login` ---------------------------------------------------------------

/// A login running on this computer: it prints a URL (and maybe a code) and waits for the user in the browser.
#[derive(Default)]
pub(crate) struct Job {
    pub status: &'static str, // waiting | done | failed
    pub url: Option<String>,
    pub code: Option<String>,
    pub error: Option<String>,
    pub started: u64,
    child: Option<Arc<Mutex<Child>>>,
}

pub(crate) type Jobs = Mutex<HashMap<String, Job>>;

pub(crate) fn job_view(jobs: &Jobs, key: &str) -> Value {
    match jobs.lock().unwrap().get(key) {
        Some(j) => json!({"status": j.status, "url": j.url, "code": j.code, "error": j.error, "startedAt": j.started}),
        None => Value::Null,
    }
}

pub(crate) fn cancel_job(jobs: &Jobs, key: &str) {
    if let Some(j) = jobs.lock().unwrap().remove(key)
        && let Some(c) = j.child
    {
        let _ = c.lock().unwrap().kill();
    }
}

/// The URL and the device code a login prints (`https://...`, `ABCD-EFGH`).
pub(crate) fn parse_login_output(text: &str) -> (Option<String>, Option<String>) {
    let url = text.split_whitespace().find(|w| w.starts_with("https://")).map(|w| w.trim_end_matches(['.', ',', ')']).to_string());
    let is_code = |w: &str| {
        let b = w.as_bytes();
        b.len() == 9 && b[4] == b'-' && b.iter().enumerate().all(|(i, c)| i == 4 || c.is_ascii_uppercase() || c.is_ascii_digit())
    };
    let code = url
        .as_deref()
        .and_then(|u| u.split_once("user_code=").map(|x| x.1.split('&').next().unwrap_or("").to_string()))
        .filter(|c| is_code(c))
        .or_else(|| text.split_whitespace().find(|w| is_code(w)).map(String::from));
    (url, code)
}

/// Starts a login job (any running one under `key` is cancelled first) and waits up to 6 s for its URL.
pub(crate) fn start_job(
    e: &Engine,
    jobs: &'static Jobs,
    key: &str,
    mut cmd: Command,
    open_url: bool,
    on_done: impl FnOnce(&Engine, bool) + Send + 'static,
) -> Result<Value, String> {
    cancel_job(jobs, key);
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    quiet(&mut cmd);
    let mut child = cmd.spawn().map_err(|x| format!("could not start the login: {x}"))?;
    let outs: Vec<Box<dyn std::io::Read + Send>> = vec![Box::new(child.stdout.take().unwrap()), Box::new(child.stderr.take().unwrap())];
    let child = Arc::new(Mutex::new(child));
    jobs.lock().unwrap().insert(key.into(), Job { status: "waiting", started: crate::logs::now_ms(), child: Some(child.clone()), ..Default::default() });
    let text = Arc::new(Mutex::new(String::new()));
    for mut r in outs {
        let (text, e, key) = (text.clone(), e.clone(), key.to_string());
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let all = {
                    let mut t = text.lock().unwrap();
                    t.push_str(&String::from_utf8_lossy(&buf[..n]));
                    t.clone()
                };
                let (url, code) = parse_login_output(&all);
                let mut g = jobs.lock().unwrap();
                let Some(j) = g.get_mut(&key) else { break };
                let fresh = url.is_some() && j.url.is_none();
                if url.is_some() {
                    j.url = url.clone();
                }
                if code.is_some() {
                    j.code = code;
                }
                drop(g);
                if fresh {
                    if open_url && let Some(u) = &url {
                        let _ = crate::platform::open(u);
                    }
                    e.bump();
                }
            }
        });
    }
    {
        let (e, key, text) = (e.clone(), key.to_string(), text.clone());
        std::thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(600);
            let ok = loop {
                std::thread::sleep(Duration::from_millis(200));
                let mut c = child.lock().unwrap();
                match c.try_wait() {
                    Ok(Some(st)) => break st.success(),
                    Ok(None) if Instant::now() > end => {
                        let _ = c.kill();
                    }
                    Ok(None) => {}
                    Err(_) => break false,
                }
            };
            std::thread::sleep(Duration::from_millis(100));
            let mut g = jobs.lock().unwrap();
            let Some(j) = g.get_mut(&key).filter(|j| j.child.as_ref().is_some_and(|c| Arc::ptr_eq(c, &child))) else { return };
            j.child = None;
            j.status = if ok { "done" } else { "failed" };
            if !ok {
                let t = text.lock().unwrap();
                j.error = Some(crate::redact::scrub(&last_line(&t)).chars().take(300).collect());
            }
            drop(g);
            on_done(&e, ok);
            e.bump();
        });
    }
    for _ in 0..30 {
        let g = jobs.lock().unwrap();
        if g.get(key).is_none_or(|j| j.url.is_some() || j.status != "waiting") {
            break;
        }
        drop(g);
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(job_view(jobs, key))
}

// plug-in points ------------------------------------------------------------------------------------------------------

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, body: &Value) -> Routed {
    if seg.first() != Some(&"api") {
        return None;
    }
    tailscale::route(e, m, seg, q, body).or_else(|| shares::route(e, m, seg, q, body))
}

pub fn tools() -> Vec<Value> {
    let pid = s("Forge project id (the folder name; list_projects shows them)");
    vec![
        tool(
            "share",
            "Share a running service: internal (the tailnet only, Tailscale Serve), external (a public link on the internet, Tailscale Funnel; only 3 at once) or person (on the internet, but only for a named `recipient` holding an invite link and an access code). External and person expire after `hours`, default 1. Returns the URL. A person share returns the invite link; the access code is only ever shown to the user in the Forge window. A service locked internal only never goes on the internet. Prefer internal; only use external or person when the user asks.",
            json!({"projectId": pid.clone(), "service": s("service name"), "services": {"type": "array", "items": {"type": "string"}, "description": "several service names of the project instead of `service`: one result each"}, "kind": {"type": "string", "enum": ["internal", "external", "person"]}, "recipient": s("person only: their name"), "hours": n("external and person: 0.25 to 24, default 1")}),
            &["projectId", "kind"],
        ),
        tool("close_share", "Close an open share by id (from share or share_targets). Takes it off the tailnet or internet now.", json!({"shareId": s("share id")}), &["shareId"]),
        tool("share_targets", "What sharing can reach: this machine and what it can do (internal, public link, named person), the tailnet devices, and open shares.", json!({}), &[]),
    ]
}

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    let r = match name {
        "share" => (|| {
            let kind = req(a, "kind")?;
            let hours = a.get("hours").and_then(|h| h.as_f64()).unwrap_or(1.0);
            if !(0.25..=24.0).contains(&hours) {
                return Err("hours: 0.25 to 24".into());
            }
            if let Some(list) = a.get("services").and_then(|v| v.as_array()) {
                if kind == "person" {
                    return Err("services: several at once is for internal or external; a person share is one service".into());
                }
                let pid = req(a, "projectId")?.to_string();
                let items: Vec<(String, String)> = list.iter().filter_map(|x| x.as_str()).map(|x| (pid.clone(), x.to_string())).collect();
                if items.is_empty() {
                    return Err("services: at least one service name".into());
                }
                return Ok(json!({"results": shares::share_batch(&items, kind, hours, &|p, s, k, h| shares::share(e, p, s, k, h))}));
            }
            if kind == "person" {
                return shares::share_with(e, req(a, "projectId")?, req(a, "service")?, req(a, "recipient")?, hours);
            }
            shares::share(e, req(a, "projectId")?, req(a, "service")?, kind, hours)
        })(),
        "close_share" => req(a, "shareId").and_then(|id| shares::close_share(e, id)),
        "share_targets" => Ok(shares::targets(e)),
        _ => return None,
    };
    Some(r)
}

/// The share package's job: ends when the package is uninstalled (`job` cancelled).
pub fn background(e: &Engine, job: crate::packages::Job) {
    let e = e.clone();
    std::thread::spawn(move || {
        if !job.sleep(Duration::from_secs(2)) {
            return;
        }
        shares::on_daemon_start(&e);
        while job.alive() {
            shares::sweep(&e);
            if shares::any_open(&e) {
                job.sleep(Duration::from_secs(5));
            } else {
                // Idle: wake on the next change or after 30 s, never more than once a second.
                e.wait_change(e.version(), Duration::from_secs(30));
                job.sleep(Duration::from_secs(1));
            }
        }
    });
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoding_and_quoting() {
        assert_eq!(dec("demo%3Aweb"), "demo:web");
        assert_eq!(dec("a%2"), "a%2");
        assert_eq!(shq("--https=8444"), "--https=8444");
        if cfg!(windows) {
            assert_eq!(shq(r"C:\Program Files\Tailscale\tailscale.exe"), r#""C:\Program Files\Tailscale\tailscale.exe""#);
        } else {
            assert_eq!(shq("/opt/my tools/aws"), "'/opt/my tools/aws'");
            assert_eq!(shq("it's"), r"'it'\''s'");
        }
    }

    #[test]
    fn login_output() {
        let aws = "Attempting to automatically open the SSO authorization page in your default browser.\nIf the browser does not open, open the following URL:\n\nhttps://device.sso.eu-west-1.amazonaws.com/\n\nThen enter the code:\n\nABCD-EF12\n";
        assert_eq!(parse_login_output(aws), (Some("https://device.sso.eu-west-1.amazonaws.com/".into()), Some("ABCD-EF12".into())));
        let pkce = "open https://oidc.eu-west-1.amazonaws.com/authorize?response_type=code&user_code=WXYZ-1234&x=1 now";
        assert_eq!(parse_login_output(pkce).1.as_deref(), Some("WXYZ-1234"));
        let ts = "\nTo authenticate, visit:\n\n\thttps://login.tailscale.com/a/1a2b3c4d\n\n";
        assert_eq!(parse_login_output(ts), (Some("https://login.tailscale.com/a/1a2b3c4d".into()), None));
        assert_eq!(first_json("warning\n{\"a\":1}\nstderr junk"), Some(json!({"a": 1})));
    }
}
