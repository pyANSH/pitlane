//! Who listens on which port, on every OS, and stopping a process by pid.
//! Linux: /proc/net/tcp{,6} + /proc/<pid>/fd socket inodes (no external tool).
//! macOS: `lsof -nP -iTCP -sTCP:LISTEN -F pcn`. Windows: `netstat -ano -p TCP` + `tasklist /FO CSV /NH`.

use serde::Serialize;
use std::collections::BTreeMap;
#[cfg(any(target_os = "linux", windows))]
use std::collections::HashMap;

#[derive(Serialize, Clone, Debug)]
pub struct Listener {
    pub port: u16,
    pub pid: Option<u32>,
    pub process: String,
    pub address: String,
}

pub fn listeners() -> Vec<Listener> {
    let mut v = imp();
    v.sort_by_key(|l| (l.port, l.pid));
    v.dedup_by_key(|l| (l.port, l.pid));
    v
}

/// /proc/net/tcp addresses are hex in host byte order: `0100007F` is 127.0.0.1; IPv6 is 4 such words.
#[cfg(target_os = "linux")]
fn proc_addr(hex: &str) -> String {
    if hex.chars().all(|x| x == '0') {
        return "*".into();
    }
    let word = |h: &str| u32::from_str_radix(h, 16).ok().map(|w| w.to_le_bytes());
    if hex.len() == 8 {
        return word(hex).map(|b| std::net::Ipv4Addr::from(b).to_string()).unwrap_or_else(|| hex.into());
    }
    if hex.len() == 32 {
        let mut bytes = [0u8; 16];
        for i in 0..4 {
            let Some(b) = word(&hex[i * 8..i * 8 + 8]) else { return hex.into() };
            bytes[i * 4..i * 4 + 4].copy_from_slice(&b);
        }
        let ip = std::net::Ipv6Addr::from(bytes);
        return ip.to_ipv4_mapped().map(|v4| v4.to_string()).unwrap_or_else(|| ip.to_string());
    }
    hex.into()
}

#[cfg(target_os = "linux")]
fn imp() -> Vec<Listener> {
    let mut inode_port: HashMap<u64, (u16, String)> = HashMap::new();
    for f in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(t) = std::fs::read_to_string(f) else { continue };
        for l in t.lines().skip(1) {
            let c: Vec<&str> = l.split_whitespace().collect();
            if c.len() < 10 || c[3] != "0A" {
                continue;
            }
            let Some((addr, port)) = c[1].split_once(':') else { continue };
            let Ok(port) = u16::from_str_radix(port, 16) else { continue };
            let address = proc_addr(addr);
            if let Ok(inode) = c[9].parse() {
                inode_port.insert(inode, (port, address));
            }
        }
    }
    let mut out = vec![];
    let mut seen = std::collections::HashSet::new();
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let Ok(pid) = e.file_name().to_string_lossy().parse::<u32>() else { continue };
            let Ok(fds) = std::fs::read_dir(e.path().join("fd")) else { continue };
            for fd in fds.flatten() {
                let Ok(link) = std::fs::read_link(fd.path()) else { continue };
                let l = link.to_string_lossy();
                if let Some(n) = l.strip_prefix("socket:[").and_then(|s| s.strip_suffix(']')).and_then(|s| s.parse::<u64>().ok())
                    && let Some((port, address)) = inode_port.get(&n)
                {
                    seen.insert(n);
                    let process = program_name(&e.path());
                    out.push(Listener { port: *port, pid: Some(pid), process, address: address.clone() });
                }
            }
        }
    }
    for (n, (port, address)) in inode_port {
        if !seen.contains(&n) {
            out.push(Listener { port, pid: None, process: String::new(), address });
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn imp() -> Vec<Listener> {
    let Ok(o) = std::process::Command::new("lsof").args(["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"]).output() else { return vec![] };
    let mut out = vec![];
    let (mut pid, mut cmd) = (None, String::new());
    for l in String::from_utf8_lossy(&o.stdout).lines() {
        match l.split_at(1) {
            ("p", v) => pid = v.parse().ok(),
            ("c", v) => cmd = v.to_string(),
            ("n", v) => {
                if let Some((addr, port)) = v.rsplit_once(':')
                    && let Ok(port) = port.parse()
                {
                    out.push(Listener { port, pid, process: cmd.clone(), address: addr.to_string() });
                }
            }
            _ => {}
        }
    }
    out
}

#[cfg(windows)]
fn imp() -> Vec<Listener> {
    use std::os::windows::process::CommandExt;
    let run = |c: &str, a: &[&str]| {
        std::process::Command::new(c).args(a).creation_flags(0x0800_0000).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
    };
    let names: HashMap<u32, String> = run("tasklist", &["/FO", "CSV", "/NH"])
        .lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split("\",\"").collect();
            Some((f.get(1)?.trim_matches('"').parse().ok()?, f.first()?.trim_matches('"').to_string()))
        })
        .collect();
    let mut out = vec![];
    for l in run("netstat", &["-ano", "-p", "TCP"]).lines().chain(run("netstat", &["-ano", "-p", "TCPv6"]).lines()) {
        let c: Vec<&str> = l.split_whitespace().collect();
        if c.len() < 5 || c[3] != "LISTENING" {
            continue;
        }
        let Some((addr, port)) = c[1].rsplit_once(':') else { continue };
        let (Ok(port), Ok(pid)) = (port.parse(), c[4].parse::<u32>()) else { continue };
        out.push(Listener { port, pid: Some(pid), process: names.get(&pid).cloned().unwrap_or_default(), address: addr.to_string() });
    }
    out
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn imp() -> Vec<Listener> {
    vec![]
}

/// Stop a process (and on Windows its children). Refuses pid 0/1 and Forge itself.
pub fn kill(pid: u32) -> Result<(), String> {
    if pid <= 1 || pid == std::process::id() {
        return Err("refusing to stop that process".into());
    }
    #[cfg(unix)]
    unsafe {
        if libc::kill(pid as i32, libc::SIGTERM) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        for _ in 0..30 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if libc::kill(pid as i32, 0) != 0 {
                return Ok(());
            }
        }
        libc::kill(pid as i32, libc::SIGKILL);
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let o = std::process::Command::new("taskkill").args(["/PID", &pid.to_string(), "/T", "/F"]).creation_flags(0x0800_0000).output().map_err(|e| e.to_string())?;
        if o.status.success() { Ok(()) } else { Err(String::from_utf8_lossy(&o.stderr).trim().to_string()) }
    }
}

/// Group listeners by whether they belong to a Forge project service.
pub fn classify(ls: Vec<Listener>, ours: &BTreeMap<u16, (String, String)>) -> serde_json::Value {
    let (mine, other): (Vec<_>, Vec<_>) = ls.into_iter().partition(|l| ours.contains_key(&l.port));
    serde_json::json!({
        "projects": mine.into_iter().map(|l| { let (p, s) = ours[&l.port].clone(); serde_json::json!({"port": l.port, "pid": l.pid, "process": l.process, "project": p, "service": s}) }).collect::<Vec<_>>(),
        "other": other,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn sees_own_listener() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let found = super::listeners().into_iter().find(|x| x.port == port).expect("listener visible");
        assert_eq!(found.pid, Some(std::process::id()));
    }
}

/// The program behind a pid: the first word of its command line (`node`, `python3`, `postgres`), falling back to
/// `comm` (which is the thread name for Node, "MainThread").
#[cfg(target_os = "linux")]
fn program_name(proc_dir: &std::path::Path) -> String {
    let cmd = std::fs::read(proc_dir.join("cmdline")).unwrap_or_default();
    let first = cmd.split(|b| *b == 0).next().map(|w| String::from_utf8_lossy(w).into_owned()).unwrap_or_default();
    let base = first.rsplit('/').next().unwrap_or("").trim().to_string();
    if !base.is_empty() {
        return base;
    }
    std::fs::read_to_string(proc_dir.join("comm")).unwrap_or_default().trim().to_string()
}

#[cfg(all(test, target_os = "linux"))]
mod addr_tests {
    #[test]
    fn proc_addresses() {
        assert_eq!(super::proc_addr("0100007F"), "127.0.0.1");
        assert_eq!(super::proc_addr("00000000"), "*");
        assert_eq!(super::proc_addr("0A00FFFE"), "254.255.0.10");
        assert_eq!(super::proc_addr("3500007F"), "127.0.0.53");
        assert_eq!(super::proc_addr("00000000000000000000000001000000"), "::1");
        assert_eq!(super::proc_addr("0000000000000000FFFF00000100007F"), "127.0.0.1");
    }
}
