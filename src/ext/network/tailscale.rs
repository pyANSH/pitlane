//! This computer's Tailscale through its CLI: `tailscale` on PATH, else the app's own CLI (Windows
//! `C:\Program Files\Tailscale\tailscale.exe`, macOS `/Applications/Tailscale.app/Contents/MacOS/Tailscale`). Status,
//! devices, login, and the serve config shares read and write. Never a socket path.

use super::{Jobs, Res, first_json, job_view, last_line};
use crate::engine::Engine;
use crate::platform;
use crate::supervisor::run_capture;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tiny_http::Method;

/// The ports Funnel accepts unless the tailnet says otherwise.
pub const FUNNEL_PORTS: [u16; 3] = [443, 8443, 10000];
const FUNNEL_PORTS_CAP: &str = "https://tailscale.com/cap/funnel-ports?ports=";

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub host_name: String,
    pub dns_name: String,
    pub os: String,
    pub online: bool,
    pub ips: Vec<String>,
    pub last_seen: Option<String>,
    pub owner: Option<String>,
    pub tags: Vec<String>,
    pub tailscale_ssh: bool,
    pub exit_node: bool,
    pub relay: Option<String>,
    pub direct: bool,
    pub is_self: bool,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Funnel {
    pub allowed: bool,
    pub ports: Vec<u16>,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TsStatus {
    pub backend_state: String,
    pub version: Option<String>,
    pub auth_url: Option<String>,
    pub tailnet: Option<String>,
    pub magic_dns_suffix: Option<String>,
    pub account: Option<String>,
    /// This machine's MagicDNS name (`laptop.tail1234.ts.net`): where shares live.
    pub host: Option<String>,
    /// HTTPS certificates are on for this machine: shares are https, else plain http.
    pub https: bool,
    pub funnel: Funnel,
    #[serde(rename = "self")]
    pub me: Option<Device>,
    pub peers: Vec<Device>,
    pub health: Vec<String>,
}

impl TsStatus {
    pub fn running(&self) -> bool {
        self.backend_state == "Running"
    }
    /// External shares can be made: Funnel allowed for this machine, HTTPS on, a Funnel port known.
    pub fn funnel_available(&self) -> bool {
        self.funnel.allowed && self.https && !self.funnel.ports.is_empty()
    }
    pub fn funnel_reason(&self) -> &'static str {
        if !self.https {
            "External shares need HTTPS certificates: turn on HTTPS under DNS in the Tailscale admin console."
        } else {
            "Funnel is off for this machine: allow it in your tailnet's access controls (nodeAttrs \"funnel\")."
        }
    }
}

fn zero_time(t: Option<&str>) -> Option<String> {
    t.filter(|t| !t.is_empty() && !t.starts_with("0001")).map(String::from)
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn device(n: &Value, users: &Value, is_self: bool) -> Device {
    let u = n.get("UserID").and_then(|id| users.get(id.to_string()));
    let st = |k: &str| n.get(k).and_then(|v| v.as_str());
    Device {
        id: st("ID").or(st("DNSName")).or(st("HostName")).unwrap_or("?").into(),
        host_name: st("HostName").unwrap_or("?").into(),
        dns_name: st("DNSName").unwrap_or("").trim_end_matches('.').into(),
        os: st("OS").unwrap_or("").into(),
        online: is_self || n.get("Online").and_then(|v| v.as_bool()).unwrap_or(false),
        ips: strs(&n["TailscaleIPs"]),
        last_seen: zero_time(st("LastSeen")),
        owner: u.and_then(|u| u.get("DisplayName").or(u.get("LoginName"))).and_then(|v| v.as_str()).map(String::from),
        tags: strs(&n["Tags"]),
        tailscale_ssh: n["sshHostKeys"].as_array().is_some_and(|a| !a.is_empty()),
        exit_node: n.get("ExitNode").and_then(|v| v.as_bool()).unwrap_or(false),
        relay: st("Relay").filter(|r| !r.is_empty()).map(String::from),
        direct: st("CurAddr").is_some_and(|a| !a.is_empty()),
        is_self,
    }
}

/// `tailscale status --json`.
pub fn parse_status(s: &Value) -> TsStatus {
    let users = &s["User"];
    let me_raw = &s["Self"];
    let me = me_raw.get("HostName").and_then(|h| h.as_str()).filter(|h| !h.is_empty()).map(|_| device(me_raw, users, true));
    let host = me.as_ref().map(|d| d.dns_name.clone()).filter(|h| !h.is_empty());
    let mut caps: Vec<String> = me_raw["CapMap"].as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default();
    caps.extend(strs(&me_raw["Capabilities"]));
    let ports = match caps.iter().find_map(|c| c.strip_prefix(FUNNEL_PORTS_CAP)) {
        Some(list) => list.split(',').filter_map(|p| p.trim().parse::<u16>().ok()).filter(|p| *p > 0).collect(),
        None => FUNNEL_PORTS.to_vec(),
    };
    let mut peers: Vec<Device> = s["Peer"].as_object().map(|o| o.values().map(|p| device(p, users, false)).collect()).unwrap_or_default();
    peers.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.host_name.to_lowercase().cmp(&b.host_name.to_lowercase())));
    TsStatus {
        backend_state: s["BackendState"].as_str().unwrap_or("Unknown").into(),
        version: s["Version"].as_str().map(|v| v.split('-').next().unwrap_or(v).to_string()),
        auth_url: s["AuthURL"].as_str().filter(|u| !u.is_empty()).map(String::from),
        tailnet: s["CurrentTailnet"]["Name"].as_str().map(String::from),
        magic_dns_suffix: s["CurrentTailnet"]["MagicDNSSuffix"].as_str().map(String::from),
        account: me_raw.get("UserID").and_then(|id| users.get(id.to_string())).and_then(|u| u["LoginName"].as_str()).map(String::from),
        https: host.as_ref().is_some_and(|h| strs(&s["CertDomains"]).iter().any(|d| d == h)),
        funnel: Funnel { allowed: caps.iter().any(|c| c == "funnel"), ports },
        host,
        me,
        peers,
        health: strs(&s["Health"]),
    }
}

// the CLI ---------------------------------------------------------------------------------------------------------------

type Found = Option<(Option<PathBuf>, Instant)>;
static CLI: LazyLock<Mutex<Found>> = LazyLock::new(|| Mutex::new(None));

fn candidates() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = platform::which("tailscale").into_iter().collect();
    if cfg!(windows) {
        let pf = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        v.push(pf.join("Tailscale").join("tailscale.exe"));
    }
    if cfg!(target_os = "macos") {
        v.push(PathBuf::from("/Applications/Tailscale.app/Contents/MacOS/Tailscale"));
    }
    v
}

/// The CLI to drive (checked with `tailscale version`): a Linux one, else inside WSL Windows' `tailscale.exe`; a miss is asked again after a minute.
pub fn cli() -> Option<PathBuf> {
    let mut g = CLI.lock().unwrap();
    if let Some((p, at)) = g.as_ref()
        && (p.is_some() || at.elapsed() < Duration::from_secs(60))
    {
        return p.clone();
    }
    let works = |c: &PathBuf| {
        c.is_file() && {
            let mut cmd = Command::new(c);
            cmd.arg("version");
            run_capture(&mut cmd, Duration::from_secs(10)).is_ok_and(|(code, _)| code == 0)
        }
    };
    // Inside WSL a Linux CLI counts only when its own daemon answers (a leftover binary with no tailscaled would hide
    // Windows' node); `status --json` prints JSON even when logged out, nothing when no daemon runs.
    let interop = interop_cli().filter(|c| works(c));
    let has_daemon = |c: &PathBuf| {
        interop.is_none() || {
            let mut cmd = Command::new(c);
            cmd.args(["status", "--json"]);
            run_capture(&mut cmd, Duration::from_secs(10)).is_ok_and(|(_, out)| first_json(&out).is_some())
        }
    };
    // A working Linux CLI wins; inside WSL without one, Windows' own `tailscale.exe` does everything (serve and funnel too).
    let found = candidates().into_iter().find(|c| works(c) && has_daemon(c)).or(interop);
    *g = Some((found.clone(), Instant::now()));
    found
}

pub const MISSING: &str = "Tailscale isn't installed on this computer (https://tailscale.com/download)";

pub fn run(args: &[&str], timeout: Duration) -> Result<(i32, String), String> {
    let cli = cli().ok_or(MISSING)?;
    let mut cmd = Command::new(cli);
    cmd.args(args);
    run_capture(&mut cmd, timeout)
}

/// The only subcommands `run_read` runs (your other computers' Forge reads who is who; it never changes Tailscale).
pub const READ_ONLY: [&str; 3] = ["status", "whois", "ip"];

/// Inside WSL there is often no Linux `tailscale`: Windows' own CLI answers through interop.
fn interop_cli() -> Option<PathBuf> {
    if !platform::in_wsl() {
        return None;
    }
    let p = PathBuf::from("/mnt/c/Program Files/Tailscale/tailscale.exe");
    p.is_file().then_some(p)
}

/// A read-only subcommand (`READ_ONLY`), trying Windows' `tailscale.exe` first inside WSL. Anything else is refused here;
/// `run` (via `cli()`) is the path for serve and funnel.
pub fn run_read(args: &[&str], timeout: Duration) -> Result<(i32, String), String> {
    if !args.first().is_some_and(|a| READ_ONLY.contains(a)) {
        return Err("only status, whois and ip are read through this path".into());
    }
    let mut last = Err(MISSING.to_string());
    for c in read_order(interop_cli(), cli()) {
        let mut cmd = Command::new(c);
        cmd.args(args);
        last = run_capture(&mut cmd, timeout);
        if matches!(last, Ok((0, _))) {
            break;
        }
    }
    last
}

/// Which Tailscale says who this computer is. In WSL that is Windows' node, the one paired devices reach, so it is asked first.
fn read_order(windows: Option<PathBuf>, local: Option<PathBuf>) -> Vec<PathBuf> {
    windows.into_iter().chain(local).collect()
}

type Cached = Option<(Instant, Result<TsStatus, String>)>;
static STATUS: LazyLock<Mutex<Cached>> = LazyLock::new(|| Mutex::new(None));

/// As `status`, but an engine inside WSL also reads Windows' Tailscale: that is the one its computer uses.
pub fn status_anywhere() -> Result<TsStatus, String> {
    status().or_else(|e| {
        if cli().is_some() || interop_cli().is_none() {
            return Err(e);
        }
        let (_, out) = run_read(&["status", "--json"], Duration::from_secs(15))?;
        first_json(&out).map(|v| parse_status(&v)).ok_or(e)
    })
}

/// This computer's tailnet status, at most 3 s old.
pub fn status() -> Result<TsStatus, String> {
    if let Some((at, s)) = STATUS.lock().unwrap().as_ref()
        && at.elapsed() < Duration::from_secs(3)
    {
        return s.clone();
    }
    let r = run(&["status", "--json"], Duration::from_secs(15)).and_then(|(code, out)| {
        // Logged out or stopped still prints JSON (exit 1 on some versions).
        first_json(&out).map(|v| parse_status(&v)).ok_or_else(|| {
            let l = last_line(&out);
            if l.is_empty() { format!("tailscale exited with {code}") } else { l }
        })
    });
    *STATUS.lock().unwrap() = Some((Instant::now(), r.clone()));
    r
}

pub fn forget_status() {
    *STATUS.lock().unwrap() = None;
}

// serve config ----------------------------------------------------------------------------------------------------------

/// One port this machine serves (from `tailscale serve status --json`, foreground sessions included).
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Served {
    pub port: u16,
    pub https: bool,
    pub funnel: bool,
    /// What `/` proxies to.
    pub proxy: Option<String>,
    pub foreground: bool,
}

fn served_of(cfg: &Value, foreground: bool, out: &mut Vec<Served>) {
    let Some(tcp) = cfg["TCP"].as_object() else { return };
    for (port, t) in tcp {
        let Ok(p) = port.parse::<u16>() else { continue };
        let web = cfg["Web"].as_object().and_then(|w| w.iter().find(|(k, _)| k.rsplit(':').next() == Some(port.as_str())).map(|x| x.1));
        let funnel = cfg["AllowFunnel"].as_object().is_some_and(|f| f.iter().any(|(k, v)| k.rsplit(':').next() == Some(port.as_str()) && v.as_bool() == Some(true)));
        out.push(Served {
            port: p,
            https: t["HTTPS"].as_bool() == Some(true),
            funnel,
            proxy: web.and_then(|w| w["Handlers"]["/"]["Proxy"].as_str()).map(String::from),
            foreground,
        });
    }
}

pub fn parse_serve(cfg: &Value) -> Vec<Served> {
    let mut out = vec![];
    served_of(cfg, false, &mut out);
    if let Some(fg) = cfg["Foreground"].as_object() {
        for c in fg.values() {
            served_of(c, true, &mut out);
        }
    }
    out.sort_by_key(|s| s.port);
    out
}

pub fn serve_status() -> Result<Vec<Served>, String> {
    let (code, out) = run(&["serve", "status", "--json"], Duration::from_secs(15))?;
    match first_json(&out) {
        Some(v) => Ok(parse_serve(&v)),
        // Nothing served prints `{}` or nothing at all, depending on the version.
        None if code == 0 => Ok(vec![]),
        None => Err(last_line(&out)),
    }
}

/// The loopback port a share proxy reaches (`http://127.0.0.1:5173`, or through the share gateway `.../port/5173`).
pub fn target_port(proxy: &str) -> Option<u16> {
    let p = proxy.trim_end_matches('/');
    let rest = p.strip_prefix("http://127.0.0.1:").or_else(|| p.strip_prefix("http://localhost:"))?;
    let (port, tail) = rest.split_once('/').unwrap_or((rest, ""));
    match tail.strip_prefix("port/") {
        Some(inner) => inner.parse().ok(),
        None if tail.is_empty() => port.parse().ok(),
        None => None,
    }
}

/// The address; the scheme's default port left out.
pub fn share_url(host: &str, port: u16, https: bool) -> String {
    let def = if https { 443 } else { 80 };
    format!("{}://{host}{}/", if https { "https" } else { "http" }, if port == def { String::new() } else { format!(":{port}") })
}

/// Ports the user's work tools hold locally (Serve binds them too): never picked for a share.
const WORK_PORTS: [u16; 5] = [5431, 5432, 5001, 8080, 4430];

/// A free port on this machine's tailnet address. External: one of Funnel's. Internal: from 8444 (https) or 8080
/// (http) up, never a Funnel port, so those stay free for external shares.
pub fn pick_port(external: bool, https: bool, used: &[u16], funnel_ports: &[u16]) -> Option<u16> {
    if external {
        return funnel_ports.iter().copied().find(|p| !used.contains(p));
    }
    let def = if https { 443 } else { 80 };
    (if https { 8444u16 } else { 8080 }..u16::MAX).find(|p| *p != def && !funnel_ports.contains(p) && !WORK_PORTS.contains(p) && !used.contains(p))
}

/// `tailscale serve|funnel --https=<port> <target>` (foreground: it serves while the process runs).
pub fn serve_args(external: bool, port: u16, https: bool, target: &str) -> Vec<String> {
    vec![if external { "funnel" } else { "serve" }.into(), format!("--{}={port}", if https { "https" } else { "http" }), target.into()]
}

// routes ----------------------------------------------------------------------------------------------------------------

pub static LOGIN: LazyLock<Jobs> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn view() -> Value {
    let (status, error) = match status() {
        Ok(s) => (Some(s), None),
        Err(x) => (None, Some(x)),
    };
    json!({
        "cli": cli().map(|p| p.to_string_lossy().into_owned()),
        "status": status,
        "error": error,
        "login": job_view(&LOGIN, "host"),
    })
}

fn login(e: &Engine) -> Res {
    let st = status().map_err(|x| (502, x))?;
    if st.running() {
        return Ok(json!({"status": "done", "url": null}));
    }
    let cli = cli().ok_or((409, MISSING.to_string()))?;
    let mut cmd = Command::new(cli);
    cmd.arg("login");
    super::start_job(e, &LOGIN, "host", cmd, true, |e, ok| {
        forget_status();
        if ok {
            e.store.add_event("tailscale.login", None, Some("tailscale:host"), "This computer logged in to Tailscale");
        }
    })
    .map_err(|x| (502, x))
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, _b: &Value) -> Option<Res> {
    use Method::*;
    let r = match (m, seg) {
        (Get, ["api", "tailscale"]) => Ok(view()),
        // UI only: it opens a browser to approve this computer.
        (Post, ["api", "tailscale", "login"]) => login(e),
        (Delete, ["api", "tailscale", "login"]) => {
            super::cancel_job(&LOGIN, "host");
            e.bump();
            Ok(json!({"ok": true}))
        }
        (Get, ["api", "tailscale", "serve"]) => serve_status().map(|v| json!(v)).map_err(|x| (502, x)),
        _ => return None,
    };
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS_JSON: &str = r#"{
      "Version": "1.76.1-t1234-gabc", "BackendState": "Running", "AuthURL": "",
      "Self": {"ID": "n1", "HostName": "laptop", "DNSName": "laptop.tail1234.ts.net.", "OS": "windows", "UserID": 7,
               "TailscaleIPs": ["100.64.0.1", "fd7a::1"], "Online": true,
               "CapMap": {"funnel": null, "https://tailscale.com/cap/funnel-ports?ports=443,8443": null, "https": null}},
      "Peer": {
        "k1": {"ID": "n2", "HostName": "build-box", "DNSName": "build-box.tail1234.ts.net.", "OS": "linux", "Online": true,
               "TailscaleIPs": ["100.64.0.2"], "UserID": 7, "sshHostKeys": ["ssh-ed25519 AAA"], "CurAddr": "1.2.3.4:41641",
               "LastSeen": "0001-01-01T00:00:00Z", "Tags": ["tag:server"]},
        "k2": {"ID": "n3", "HostName": "Archive", "DNSName": "archive.tail1234.ts.net.", "OS": "linux", "Online": false,
               "TailscaleIPs": ["100.64.0.3"], "Relay": "fra", "LastSeen": "2026-10-01T10:00:00Z"},
        "k3": {"ID": "n4", "HostName": "alpha", "DNSName": "alpha.tail1234.ts.net.", "OS": "macOS", "Online": true}
      },
      "User": {"7": {"LoginName": "ada@example.com", "DisplayName": "Ada"}},
      "CurrentTailnet": {"Name": "example.com", "MagicDNSSuffix": "tail1234.ts.net", "MagicDNSEnabled": true},
      "CertDomains": ["laptop.tail1234.ts.net"], "Health": []
    }"#;

    #[test]
    fn status_parsing() {
        let s = parse_status(&serde_json::from_str(STATUS_JSON).unwrap());
        assert!(s.running());
        assert_eq!(s.version.as_deref(), Some("1.76.1"));
        assert_eq!(s.host.as_deref(), Some("laptop.tail1234.ts.net"));
        assert_eq!(s.account.as_deref(), Some("ada@example.com"));
        assert!(s.https);
        assert_eq!(s.funnel, Funnel { allowed: true, ports: vec![443, 8443] });
        assert!(s.funnel_available());
        let names: Vec<&str> = s.peers.iter().map(|p| p.host_name.as_str()).collect();
        assert_eq!(names, ["alpha", "build-box", "Archive"], "online first, then by name");
        let b = &s.peers[1];
        assert!(b.tailscale_ssh && b.direct && b.online);
        assert_eq!(b.last_seen, None);
        assert_eq!(b.owner.as_deref(), Some("Ada"));
        assert_eq!(b.tags, ["tag:server"]);
        assert_eq!(s.peers[2].relay.as_deref(), Some("fra"));
        assert!(s.me.as_ref().unwrap().is_self);

        let out = parse_status(&json!({"BackendState": "NeedsLogin", "AuthURL": "https://login.tailscale.com/a/x", "Self": {"HostName": "", "DNSName": ""}}));
        assert!(!out.running());
        assert_eq!(out.auth_url.as_deref(), Some("https://login.tailscale.com/a/x"));
        assert_eq!(out.host, None);
        assert!(!out.funnel_available());
        assert_eq!(out.funnel.ports, FUNNEL_PORTS.to_vec());
    }

    #[test]
    fn serve_parsing() {
        let cfg = json!({
            "TCP": {"443": {"HTTPS": true}},
            "Web": {"laptop.tail1234.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:3000"}}}},
            "Foreground": {"sess1": {
                "TCP": {"8443": {"HTTPS": true}},
                "Web": {"laptop.tail1234.ts.net:8443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:18044/port/5173"}}}},
                "AllowFunnel": {"laptop.tail1234.ts.net:8443": true}
            }}
        });
        let s = parse_serve(&cfg);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0], Served { port: 443, https: true, funnel: false, proxy: Some("http://127.0.0.1:3000".into()), foreground: false });
        assert!(s[1].funnel && s[1].foreground);
        assert_eq!(target_port(s[1].proxy.as_deref().unwrap()), Some(5173));
        assert_eq!(target_port("http://localhost:8000/"), Some(8000));
        assert_eq!(target_port("http://127.0.0.1:8000/api"), None);
        assert_eq!(target_port("https+insecure://127.0.0.1:8000"), None);
        assert!(parse_serve(&json!({})).is_empty());
    }

    #[test]
    fn ports_urls_and_commands() {
        assert_eq!(share_url("h.ts.net", 443, true), "https://h.ts.net/");
        assert_eq!(share_url("h.ts.net", 8444, true), "https://h.ts.net:8444/");
        assert_eq!(share_url("h.ts.net", 8081, false), "http://h.ts.net:8081/");
        assert_eq!(pick_port(true, true, &[443], &FUNNEL_PORTS), Some(8443));
        assert_eq!(pick_port(true, true, &FUNNEL_PORTS, &FUNNEL_PORTS), None);
        assert_eq!(pick_port(false, true, &[8444], &FUNNEL_PORTS), Some(8445));
        assert_eq!(pick_port(false, false, &[], &FUNNEL_PORTS), Some(8081), "8080 is a work port");
        assert_eq!(serve_args(false, 8444, true, "http://127.0.0.1:18044/port/5173"), ["serve", "--https=8444", "http://127.0.0.1:18044/port/5173"]);
        assert_eq!(serve_args(true, 443, true, "http://127.0.0.1:3000"), ["funnel", "--https=443", "http://127.0.0.1:3000"]);
    }

    #[test]
    fn read_path_runs_reads_only() {
        // `run_read` only ever runs reads, even though `cli()` may be Windows' CLI from inside WSL.
        for bad in [&["up"][..], &["down"], &["set", "--ssh"], &["serve", "3000"], &["funnel", "443"], &["cert", "x"], &["login"], &["logout"], &[]] {
            let r = run_read(bad, Duration::from_millis(10));
            assert_eq!(r.unwrap_err(), "only status, whois and ip are read through this path", "{bad:?}");
        }
        assert_eq!(READ_ONLY, ["status", "whois", "ip"]);
        let (w, l) = (PathBuf::from("win"), PathBuf::from("wsl"));
        assert_eq!(read_order(Some(w.clone()), Some(l.clone())), [w.clone(), l.clone()], "Windows' node is who this computer is");
        assert_eq!(read_order(None, Some(l.clone())), [l]);
        assert_eq!(read_order(Some(w.clone()), None), [w]);
        assert!(read_order(None, None).is_empty());
    }
}
