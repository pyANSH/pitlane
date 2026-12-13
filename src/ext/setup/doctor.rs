//! The doctor: one screen that says whether this computer is ready for Forge. The engine checks what it can see
//! (Docker, Tailscale, tools, disk); the window adds what only it can see (the port it talks on, WSL, the firewall),
//! because with the engine in WSL those two are different computers in all but name. Everything here is read-only;
//! a problem only gets a Fix button when the fix is safe and is the same thing the Setup page or the firewall row does.

use super::tools;
use crate::engine::Engine;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::Duration;

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Info,
    Warn,
    Bad,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Fix {
    /// Opens a page in the browser.
    Link { label: String, url: String },
    /// Asks the engine (the same call the Setup page's Install makes).
    Call { label: String, path: String },
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Check {
    pub id: String,
    pub title: String,
    pub level: Level,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<Fix>,
}

fn check(id: &str, title: &str, level: Level, text: impl Into<String>, fix: Option<Fix>) -> Check {
    Check { id: id.into(), title: title.into(), level, text: text.into(), fix }
}

fn install_fix(id: &str, name: &str) -> Option<Fix> {
    Some(Fix::Call { label: format!("Install {name}"), path: format!("/api/setup/install/{id}") })
}

// what the engine sees ------------------------------------------------------------------------------------------------

/// `up`: None when no Docker is installed at all.
pub(crate) fn judge_docker(up: Option<bool>) -> Check {
    let title = "Docker";
    match up {
        None => check("docker", title, Level::Warn, "Docker isn't installed. Projects with a database need it.", install_fix("docker", "Docker")),
        Some(false) => check("docker", title, Level::Warn, format!("Docker is installed but isn't running. {} Projects with a database won't start until it does.", crate::containers::start_hint()), None),
        Some(true) => check("docker", title, Level::Ok, "Docker is running.", None),
    }
}

/// `status`: the output of `tailscale status`, read only. Forge never changes Tailscale.
pub(crate) fn judge_tailscale(status: Result<&crate::ext::network::tailscale::TsStatus, &str>) -> Check {
    let title = "Tailscale";
    let link = || Some(Fix::Link { label: "Get Tailscale".into(), url: "https://tailscale.com/download".into() });
    match status {
        Err(m) if m.contains("isn't installed") || m.contains("not installed") || m.contains("not found") => check("tailscale", title, Level::Info, "Tailscale isn't installed. You only need it to reach this Forge from your other computers or phone.", link()),
        Err(_) => check("tailscale", title, Level::Warn, "Tailscale is installed, but Forge couldn't read its status. It may not be running.", None),
        Ok(s) if s.backend_state == "Running" => check("tailscale", title, Level::Ok, format!("Signed in as {}.", s.account.as_deref().unwrap_or("you")), None),
        Ok(_) => check("tailscale", title, Level::Warn, "Tailscale is installed but isn't signed in. Open Tailscale and sign in to reach your other computers.", None),
    }
}

/// (id, name, found).
pub(crate) fn judge_tools(found: &[(&str, &str, bool)]) -> Vec<Check> {
    found
        .iter()
        .map(|(id, name, have)| {
            let (level, text) = match (*have, *id) {
                (true, _) => (Level::Ok, format!("{name} is installed.")),
                (false, "git") => (Level::Bad, format!("{name} isn't installed. Forge needs it for almost every project.")),
                (false, _) => (Level::Info, format!("{name} isn't installed. You only need it for {name} projects.")),
            };
            let fix = if *have { None } else { install_fix(id, name) };
            check(id, name, level, text, fix)
        })
        .collect()
}

/// `name`: the drive's name; `free` in bytes. A full C: takes WSL down with it, so this warns early.
pub(crate) fn judge_disk(name: &str, free: u64) -> Check {
    const GB: u64 = 1 << 30;
    let text = format!("{} GB free on {name}.", free / GB);
    let level = if free < 5 * GB {
        Level::Bad
    } else if free < 15 * GB {
        Level::Warn
    } else {
        Level::Ok
    };
    let hint = match level {
        Level::Ok => text,
        _ => format!("{text} Forge, Docker and your projects need room to work: free up some space on this drive."),
    };
    check(&format!("disk-{name}"), "Disk space", level, hint, None)
}

fn engine_place(in_wsl: bool, distro: Option<&str>, os: &str, data: &str, version: &str) -> Check {
    let place = if in_wsl { format!("inside WSL ({})", distro.unwrap_or("Linux")) } else { format!("on {os}") };
    check("engine", "Forge's engine", Level::Ok, format!("Forge {version} runs {place}. Its data is in {data}."), None)
}

/// The engine's half of the report, each slow probe on its own thread.
pub fn report(e: &Engine, fresh: bool) -> Value {
    let (docker, ts, tools_found) = std::thread::scope(|s| {
        let d = s.spawn(|| crate::containers::daemon_up(Duration::from_secs(6)));
        let t = s.spawn(crate::ext::network::tailscale::status_anywhere);
        let f = s.spawn(|| tools::detect_all(fresh));
        (d.join().ok().flatten(), t.join().unwrap_or_else(|_| Err("no answer".into())), f.join().unwrap_or_default())
    });
    let mut checks = vec![judge_docker(docker), judge_tailscale(ts.as_ref().map_err(|m| m.as_str()))];
    let found: Vec<(&str, &str, bool)> = ["git", "node", "python", "go", "rust"]
        .iter()
        .filter_map(|id| {
            let t = tools::get(id)?;
            Some((t.id, t.name, tools_found.get(t.id).is_some_and(|f| f.installed)))
        })
        .collect();
    checks.extend(judge_tools(&found));
    // Forge's own drive, and in WSL also C:, the disk WSL's own file lives on.
    for (d, _, _) in crate::disk::drives(&e.data, &[]) {
        checks.push(judge_disk(&d.label, d.free));
    }
    let port = e.api_port.load(Ordering::Relaxed);
    checks.push(engine_place(crate::platform::in_wsl(), std::env::var("WSL_DISTRO_NAME").ok().as_deref(), crate::platform::OS, &e.data.to_string_lossy(), env!("CARGO_PKG_VERSION")));
    json!({
        "checks": checks,
        "engine": {"pid": std::process::id(), "port": port, "rememberedPort": crate::runtime::load().port, "os": crate::platform::OS, "inWsl": crate::platform::in_wsl()},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_says_what_to_do() {
        assert_eq!(judge_docker(None).level, Level::Warn);
        assert!(judge_docker(None).fix.is_some(), "installing is the same safe thing Setup offers");
        let stopped = judge_docker(Some(false));
        assert!(stopped.text.contains("isn't running") && stopped.fix.is_none());
        assert_eq!(judge_docker(Some(true)).level, Level::Ok);
    }

    #[test]
    fn tailscale_is_only_ever_read() {
        let missing = judge_tailscale(Err("Tailscale isn't installed"));
        assert!(matches!(missing.fix, Some(Fix::Link { .. })), "a link to install it, nothing else");
        let mut s = crate::ext::network::tailscale::TsStatus { backend_state: "NeedsLogin".into(), ..Default::default() };
        let out = judge_tailscale(Ok(&s));
        assert_eq!(out.level, Level::Warn);
        assert!(out.fix.is_none(), "signing in is the person's, in Tailscale");
        s.backend_state = "Running".into();
        s.account = Some("me@x".into());
        assert!(judge_tailscale(Ok(&s)).text.contains("me@x"));
        assert_eq!(judge_tailscale(Err("timed out")).level, Level::Warn);
    }

    #[test]
    fn git_is_required_and_other_runtimes_arent() {
        let c = judge_tools(&[("git", "Git", false), ("node", "Node.js", false), ("go", "Go", true)]);
        assert_eq!((c[0].level, c[1].level, c[2].level), (Level::Bad, Level::Info, Level::Ok));
        assert!(c[0].fix.is_some() && c[2].fix.is_none());
        assert!(matches!(&c[1].fix, Some(Fix::Call { path, .. }) if path == "/api/setup/install/node"));
    }

    #[test]
    fn disk_warns_before_it_is_too_late() {
        let gb = 1u64 << 30;
        assert_eq!(judge_disk("C:", 2 * gb).level, Level::Bad);
        assert_eq!(judge_disk("C:", 13 * gb).level, Level::Warn);
        assert_eq!(judge_disk("C:", 100 * gb).level, Level::Ok);
        assert!(judge_disk("C:", 13 * gb).text.contains("13 GB free on C:"));
    }

    #[test]
    fn the_engines_report_has_every_check_it_promises() {
        let tmp = std::env::temp_dir().join(format!("forge-doctor-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        let v = report(&e, false);
        let ids: Vec<&str> = v["checks"].as_array().unwrap().iter().filter_map(|c| c["id"].as_str()).collect();
        for want in ["docker", "tailscale", "git", "node", "engine"] {
            assert!(ids.contains(&want), "{want} missing from {ids:?}");
        }
        assert!(ids.iter().any(|i| i.starts_with("disk-")), "{ids:?}");
        assert_eq!(v["engine"]["pid"], std::process::id());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_report_reads_back_as_plain_json() {
        let v = serde_json::to_value(judge_docker(None)).unwrap();
        assert_eq!(v["level"], "warn");
        assert_eq!(v["fix"]["kind"], "call");
    }
}
