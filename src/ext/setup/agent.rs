//! Install with an agent: instead of a download page, Forge hands the install (or a project that won't start) to
//! Claude Code with a ready request, then watches for the tool to arrive.
//!
//! * Claude Code: a terminal window opens and Claude starts with the request already sent. The request goes through a
//!   file, never typed into a shell: a small sh script (Linux, macOS, WSL) runs `claude "$(cat request.md)"`; on
//!   Windows a PowerShell script hands Claude a one-line "read this file" pointer (PowerShell 5.1 mangles long quoted
//!   arguments). The script drops a marker file when Claude exits.
//! * Copy: the request goes on the clipboard, for any agent.
//!
//! Jobs live in memory (like Setup's install jobs). A poller looks for the tool every 4 s while a job waits, flips it
//! to done, and leaves an event. Tailscale is never handed to an agent (it is the user's remote link). No env value
//! and no log line ever goes into a request.

use super::{preflight, tools};
use crate::engine::Engine;
use crate::platform;
use crate::supervisor::{State, run_capture};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Copy,
}

impl Agent {
    pub fn parse(s: &str) -> Option<Agent> {
        match s {
            "claude" => Some(Agent::Claude),
            "copy" => Some(Agent::Copy),
            _ => None,
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Copy => "copy",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Copy => "your agent",
        }
    }
}

// what this computer is ---------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct Here {
    pub os: tools::Os,
    pub distro: String,
    pub arch: &'static str,
    /// WSL_DISTRO_NAME when inside WSL.
    pub wsl: Option<String>,
    /// Installers present here.
    pub managers: Vec<&'static str>,
}

pub const MANAGERS: &[&str] = &["winget", "scoop", "choco", "brew", "mise", "uv", "apt-get", "dnf", "pacman", "zypper", "apk", "snap", "flatpak", "npm"];

pub fn here() -> Here {
    Here {
        os: tools::os(),
        distro: tools::distro(),
        arch: std::env::consts::ARCH,
        wsl: if platform::in_wsl() { std::env::var("WSL_DISTRO_NAME").ok() } else { None },
        managers: MANAGERS.iter().copied().filter(|m| tools::find(m).is_some()).collect(),
    }
}

// targets ------------------------------------------------------------------------------------------------------------------

/// How Forge tells the thing arrived.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Check {
    #[default]
    Nothing,
    Tool(&'static str),
    Extra(&'static str),
    Requirement { project: String, id: String },
    Fix { project: String },
    /// Done when the project's connections map (`report_connections`) was stored at or after `since` (ms).
    Map { project: String, since: u64 },
}

/// One thing to get onto this computer (or one project to fix).
#[derive(Clone, Debug, Serialize)]
pub struct Target {
    /// Job key: tool id (`docker`), extra id, requirement id (`runtime:node@>=20`), `fix:<project>`, `map:<project>`.
    pub key: String,
    pub name: String,
    pub why: String,
    /// "Needed version: >=20 (from package.json:5)".
    pub need: Option<String>,
    pub options: Vec<tools::Plan>,
    /// `docker --version`.
    pub verify: Vec<String>,
    pub link: String,
    /// One more line for the How block.
    pub after: Option<String>,
    pub project: Option<String>,
    pub service: Option<String>,
    /// Project folder (fixes).
    pub path: Option<String>,
    #[serde(skip)]
    pub check: Check,
}

/// Agent-only targets: nothing Forge installs without an agent.
pub struct Extra {
    pub id: &'static str,
    pub name: &'static str,
    pub why: &'static str,
    pub verify: &'static [&'static str],
    pub link: &'static str,
    pub notes: &'static str,
}

pub const EXTRAS: &[Extra] = &[
    Extra {
        id: "android-sdk",
        name: "Android SDK (platform tools, emulator, one system image)",
        why: "build and run phone apps",
        verify: &["adb version", "emulator -version"],
        link: "https://developer.android.com/studio#command-tools",
        notes: "Prefer the command-line tools (sdkmanager) over the full Android Studio unless I ask. Set ANDROID_HOME (and add platform-tools and emulator to PATH) in my shell profile. Create one virtual phone with avdmanager if none exists. Java 17+ is needed for sdkmanager.",
    },
    Extra { id: "openssh", name: "OpenSSH client", why: "terminals on your other devices", verify: &["ssh -V"], link: "https://www.openssh.com", notes: "Windows: the built-in OpenSSH Client optional feature." },
];

#[cfg(test)]
const TEST_EXTRA: Extra = Extra { id: "forge-test-missing", name: "Forge test tool", why: "tests", verify: &["forge-no-such-bin --version"], link: "https://example.invalid", notes: "" };

/// Never handed to an agent.
pub const NEVER: &[&str] = &["tailscale"];

pub fn extra(id: &str) -> Option<&'static Extra> {
    #[cfg(test)]
    if id == TEST_EXTRA.id {
        return Some(&TEST_EXTRA);
    }
    EXTRAS.iter().find(|x| x.id == id)
}

fn refused() -> String {
    "Forge doesn't hand Tailscale to an agent: install it yourself from tailscale.com/download".into()
}

fn verify_of(t: &tools::Tool) -> String {
    let bin = t.bins.first().copied().unwrap_or(t.id);
    format!("{bin} {}", t.version_args.join(" ")).trim().to_string()
}

fn after_of(id: &str) -> Option<String> {
    match id {
        "gh" => Some("Then tell me to run `gh auth login` myself (it signs me in to GitHub in the browser).".into()),
        "docker" => Some("If it's Docker Engine on Linux, add me to the docker group and tell me to sign out and back in.".into()),
        _ => None,
    }
}

fn tool_target(t: &'static tools::Tool) -> Target {
    Target {
        key: t.id.into(),
        name: t.name.into(),
        why: t.why.into(),
        need: None,
        options: tools::plans_here(t, None),
        verify: vec![verify_of(t)],
        link: t.link.into(),
        after: after_of(t.id),
        project: None,
        service: None,
        path: None,
        check: Check::Tool(t.id),
    }
}

/// Setup catalogue ids (aliases too: `podman` is Docker) and extras.
pub fn tool_targets(ids: &[String]) -> Result<Vec<Target>, String> {
    if ids.is_empty() {
        return Err("nothing to install".into());
    }
    let mut out: Vec<Target> = vec![];
    for id in ids {
        let id = id.trim();
        if NEVER.contains(&id) || tools::get(id).is_some_and(|t| NEVER.contains(&t.id)) {
            return Err(refused());
        }
        let t = if let Some(t) = tools::get(id) {
            tool_target(t)
        } else if let Some(x) = extra(id) {
            Target {
                key: x.id.into(),
                name: x.name.into(),
                why: x.why.into(),
                need: None,
                options: vec![],
                verify: x.verify.iter().map(|s| s.to_string()).collect(),
                link: x.link.into(),
                after: (!x.notes.is_empty()).then(|| x.notes.to_string()),
                project: None,
                service: None,
                path: None,
                check: Check::Extra(x.id),
            }
        } else {
            return Err(format!("Forge doesn't know {id}"));
        };
        if !out.iter().any(|o| o.key == t.key) {
            out.push(t);
        }
    }
    Ok(out)
}

fn is_env_file(f: &str) -> bool {
    let base = f.rsplit(['/', '\\']).next().unwrap_or(f);
    base.starts_with(".env") || base.ends_with(".env")
}

/// Targets from a project's requirements (secrets and hardware are never an agent's: values are typed by the person).
pub fn requirement_targets(e: &Engine, project: &str, ids: &[String]) -> Result<Vec<Target>, String> {
    let p = e.project(project)?;
    let v = preflight::for_project(e, &p.id, false)?;
    let reqs: Vec<preflight::Requirement> = serde_json::from_value(v["requirements"].clone()).unwrap_or_default();
    let mut out = vec![];
    for id in ids {
        let r = reqs.iter().find(|r| &r.id == id).ok_or_else(|| format!("{} doesn't need {id}", p.name))?;
        if NEVER.contains(&r.name.as_str()) {
            return Err(refused());
        }
        if matches!(r.kind.as_str(), "secret" | "hardware") {
            continue;
        }
        let ev: Vec<String> = r.evidence.iter().filter(|x| !is_env_file(&x.file)).take(2).map(|x| format!("{}{}", x.file, x.line.map(|l| format!(":{l}")).unwrap_or_default())).collect();
        let tool = if r.kind == "service" { tools::get("docker") } else { tools::get(&r.name) };
        let options: Vec<tools::Plan> = r.install.iter().filter_map(|x| serde_json::from_value(x.clone()).ok()).collect();
        let (name, why) = match (r.kind.as_str(), tool) {
            ("service", Some(t)) => (format!("{} (for {})", t.name, r.name), format!("{} runs {} for the project {}", t.name, r.name, p.name)),
            ("system-lib", _) => (format!("the system package {}", r.name), format!("the project {} builds against it", p.name)),
            (_, Some(t)) => (t.name.to_string(), format!("{} (the project {} uses it)", t.why, p.name)),
            _ => (r.name.clone(), format!("the project {} uses it", p.name)),
        };
        let need = r.version.as_ref().filter(|_| r.kind != "service").map(|v| format!("Needed version: {v}{}.", if ev.is_empty() { String::new() } else { format!(" (from {})", ev.join(", ")) }));
        let verify = match (r.kind.as_str(), tool) {
            ("system-lib", _) => vec![],
            (_, Some(t)) => vec![verify_of(t)],
            _ => vec![format!("{} --version", r.name)],
        };
        out.push(Target {
            key: req_key(&p.id, &r.id),
            name,
            why,
            need,
            options,
            verify,
            link: tool.map(|t| t.link.to_string()).unwrap_or_default(),
            after: tool.and_then(|t| after_of(t.id)),
            project: Some(p.id.clone()),
            service: None,
            path: Some(p.path.clone()),
            check: Check::Requirement { project: p.id.clone(), id: r.id.clone() },
        });
    }
    if out.is_empty() {
        return Err("Those are values you type yourself (in Keys and settings), not something an agent installs".into());
    }
    Ok(out)
}

pub fn fix_target(e: &Engine, project: &str, service: Option<&str>) -> Result<Target, String> {
    let p = e.project(project)?;
    let svc = match service.filter(|s| !s.is_empty()) {
        Some(s) => Some(e.store.services(Some(&p.id)).into_iter().find(|x| x.name == s || x.id == s).map(|x| x.name).ok_or_else(|| format!("{} has no part named {s}", p.name))?),
        None => None,
    };
    Ok(Target {
        key: format!("fix:{}", p.id),
        name: p.name.clone(),
        why: String::new(),
        need: None,
        options: vec![],
        verify: vec![],
        link: String::new(),
        after: None,
        project: Some(p.id.clone()),
        service: svc,
        path: Some(p.path.clone()),
        check: Check::Fix { project: p.id },
    })
}

/// Labelling everything a project's code connects to (`report_connections`).
pub fn map_target(e: &Engine, project: &str) -> Result<Target, String> {
    let p = e.project(project)?;
    Ok(Target {
        key: format!("map:{}", p.id),
        name: p.name.clone(),
        why: String::new(),
        need: None,
        options: vec![],
        verify: vec![],
        link: String::new(),
        after: None,
        project: Some(p.id.clone()),
        service: None,
        path: Some(p.path.clone()),
        check: Check::Map { project: p.id, since: crate::logs::now_ms() },
    })
}

// the request --------------------------------------------------------------------------------------------------------------

fn computer_line(h: &Here) -> String {
    let wsl = h.wsl.as_ref().map(|w| format!(", inside WSL (\"{w}\"): install it inside this Linux, not on Windows")).unwrap_or_default();
    format!("This computer: {}, {}{wsl}.", h.distro, h.arch)
}

fn what_block(t: &Target, out: &mut String) {
    if !t.why.is_empty() {
        out.push_str(&format!("What it's for: {}.\n", t.why.trim_end_matches('.')));
    }
    if let Some(n) = &t.need {
        out.push_str(n);
        out.push('\n');
    }
    // Download pages are the official link below; the suggestions are the commands.
    let cmds: Vec<&tools::Plan> = t.options.iter().filter(|p| !matches!(p, tools::Plan::Link { .. })).collect();
    if !cmds.is_empty() {
        out.push_str("\nForge's suggestions, best first:\n");
        for (i, p) in cmds.iter().enumerate() {
            out.push_str(&format!("{}. {}: `{}`\n", i + 1, p.label(), p.text()));
        }
    }
    if !t.link.is_empty() {
        out.push_str(&format!("Official instructions: {}\n", t.link));
    }
}

fn verify_text(t: &Target) -> Option<String> {
    match t.verify.len() {
        0 => None,
        1 => Some(format!("`{}`", t.verify[0])),
        _ => Some(format!("`{}` and `{}`", t.verify[0], t.verify[1])),
    }
}

/// The request for installing `targets` (pure).
pub fn prompt(here: &Here, targets: &[Target], forge_mcp: bool) -> String {
    let mut s = String::new();
    let one = targets.len() == 1;
    if one {
        s.push_str(&format!("Forge asked me to set up {} on this computer. Please install it for me.\n\n", targets[0].name));
    } else {
        let names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
        s.push_str(&format!("Forge asked me to set up {} things on this computer: {}. Please install them for me.\n\n", targets.len(), names.join(", ")));
    }
    s.push_str(&computer_line(here));
    s.push('\n');
    s.push_str(&format!("Installers here: {}.\n", if here.managers.is_empty() { "none found".to_string() } else { here.managers.join(", ") }));
    if one {
        what_block(&targets[0], &mut s);
    } else {
        for (i, t) in targets.iter().enumerate() {
            s.push_str(&format!("\n{}. {}\n", i + 1, t.name));
            what_block(t, &mut s);
            if let Some(v) = verify_text(t) {
                s.push_str(&format!("Check: {v} prints a version.\n"));
            }
        }
    }
    s.push_str("\nHow:\n");
    s.push_str("- Use the best way for this computer. Prefer ways that need no admin password (mise, uv, Homebrew, winget).\n");
    s.push_str("- Before any command that needs sudo or an admin prompt, tell me what it does; I type the password myself.\n");
    s.push_str("- Don't change anything unrelated, and never print or ask me for passwords, tokens or keys.\n");
    if one {
        match verify_text(&targets[0]) {
            Some(v) => s.push_str(&format!("- Make sure a new terminal finds it, then check: {v} prints a version.\n")),
            None => s.push_str("- Make sure it's installed with this computer's package manager.\n"),
        }
    } else {
        s.push_str("- Make sure a new terminal finds each one, then run its check above.\n");
    }
    for t in targets {
        if let Some(a) = &t.after {
            s.push_str(&format!("- {a}\n"));
        }
    }
    if forge_mcp {
        let calls: Vec<String> = targets.iter().map(|t| format!("tool \"{}\"{}", t.key, t.project.as_ref().filter(|_| t.key.contains(':')).map(|p| format!(" and projectId \"{p}\"")).unwrap_or_default())).collect();
        s.push_str(&format!("- Finally call the forge tool check_install with {}; Forge also notices by itself.\n", calls.join(", then with ")));
    } else {
        s.push_str("- Finally tell me to press Check again on Forge's Setup page; Forge also notices by itself.\n");
    }
    s
}

/// The request for a project that doesn't start (pure).
pub fn fix_prompt(here: &Here, t: &Target, forge_mcp: bool) -> String {
    let id = t.project.clone().unwrap_or_default();
    let svc = t.service.as_ref();
    let mut s = String::new();
    s.push_str(&format!(
        "Forge can't get the project \"{}\" ({}) running{}.\n",
        t.name,
        t.path.clone().unwrap_or_default(),
        svc.map(|x| format!(": the {x} part fails")).unwrap_or_default()
    ));
    s.push_str(&format!("This computer: {}, {}{}.\n", here.distro, here.arch, here.wsl.as_ref().map(|w| format!(", WSL \"{w}\"")).unwrap_or_default()));
    s.push_str(&format!(
        "Use the forge tools: diagnose (projectId \"{id}\"{}), service_logs, requirements, and if it has no way to run yet, propose_manifest. Fix the cause in the code or the setup, then start it with the forge start tool and check it answers. Env values are never visible to you: if a setting is missing, tell me its name and I'll add it in Forge > {} > Keys and settings. Ask before installing anything that needs an admin password.\n",
        svc.map(|x| format!(", service \"{x}\"")).unwrap_or_default(),
        t.name
    ));
    if !forge_mcp {
        s.push_str("If you don't have the forge tools, tell me to connect Forge first (Settings > Claude Code).\n");
    }
    s
}

/// The request for labelling what a project connects to (pure). `env`: the environment it runs in now; `services`: its
/// service names.
pub fn map_prompt(t: &Target, env: &str, services: &[String], forge_mcp: bool) -> String {
    let id = t.project.clone().unwrap_or_default();
    let mut s = String::new();
    s.push_str(&format!(
        "Please read the code of the project \"{}\" ({}, Forge projectId \"{id}\") and find everything it connects to, so Forge can point each one at a local copy or another server per environment.\n",
        t.name,
        t.path.clone().unwrap_or_default()
    ));
    if !services.is_empty() {
        s.push_str(&format!("Its services in Forge: {}.\n", services.join(", ")));
    }
    s.push_str("\nHow:\n");
    s.push_str(&format!("- Use the forge tools code_search and code_outline (projectId \"{id}\") first, then read the files they point to.\n"));
    s.push_str("- Find every connection: databases (SQLite files too), caches, search, queues and streams, object storage, mail, analytics stores, other services of this system called over HTTP or gRPC, and third-party APIs. They are read from env vars, from config files (config/*.yml, settings.py, application.properties, appsettings.json and the like) or hard-coded.\n");
    s.push_str("- For each one: an id (a lowercase slug like main-db), a label (what it is for: Main database), its kind, the env var names that configure it with the part each holds (url, host, port, user, password, database...), the services that use it, usedIn as path:line, and hardcoded as path:line where an address is written in the code.\n");
    s.push_str(&format!("- Call the forge tool report_connections once with the whole list (projectId \"{id}\").\n"));
    s.push_str("- Never put a value anywhere: no passwords, keys, tokens or URLs with credentials, in the report or in what you tell me. Names, paths and words only.\n");
    s.push_str("- For a hard-coded one, propose (do not make) the smallest change that reads an env var instead, and ask me.\n");
    s.push_str(&format!(
        "- Finally read environment_map (projectId \"{id}\", environment \"{env}\") and tell me in a few lines what is mapped. Then ask whether to set up the local copy (action apply in a local environment) or point any connection at another server.\n"
    ));
    if !forge_mcp {
        s.push_str("If you don't have the forge tools, tell me to connect Forge first (Settings > Claude Code).\n");
    }
    s
}

// finding the agents ---------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Agents {
    pub claude: Option<String>,
    pub claude_from: Option<&'static str>,
    /// Claude Code is inside this WSL distro (Forge on Windows, no Windows Claude Code): `claude` is its Linux path.
    pub claude_wsl: Option<String>,
    /// Claude Code already has Forge's tools (user scope), so it can call check_install.
    pub forge_mcp: bool,
    pub preferred: Option<Agent>,
    /// A terminal window can be opened here.
    pub terminal: bool,
}

/// Where Claude Code lands besides PATH (pure; `env` reads environment variables).
pub fn claude_candidates(os: tools::Os, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<(PathBuf, &'static str)> {
    match os {
        tools::Os::Windows => {
            let profile = env("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| home.to_path_buf());
            let mut v = vec![(profile.join(".local").join("bin").join("claude.exe"), "~/.local/bin")];
            if let Some(a) = env("APPDATA") {
                v.push((PathBuf::from(a).join("npm").join("claude.cmd"), "npm"));
            }
            v
        }
        _ => {
            let mut v = vec![(home.join(".local").join("bin").join("claude"), "~/.local/bin"), (home.join(".claude").join("local").join("claude"), "~/.claude/local")];
            if let Some(p) = env("NPM_CONFIG_PREFIX") {
                v.push((PathBuf::from(p).join("bin").join("claude"), "npm"));
            }
            v.push((home.join(".npm-global").join("bin").join("claude"), "npm"));
            v.push((home.join(".local").join("share").join("mise").join("shims").join("claude"), "mise"));
            if os == tools::Os::Macos {
                v.push((PathBuf::from("/opt/homebrew/bin/claude"), "Homebrew"));
            }
            v.push((PathBuf::from("/usr/local/bin/claude"), "/usr/local/bin"));
            v
        }
    }
}

/// `command -v <bin>` in a login shell (Unix): what a new terminal would find.
pub fn login_which(bin: &str) -> Option<PathBuf> {
    if cfg!(windows) || !bin.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)) {
        return None;
    }
    let (code, out) = run_capture(&mut platform::shell(&format!("command -v {bin}")), Duration::from_secs(5)).ok()?;
    let p = PathBuf::from(out.lines().map(str::trim).rfind(|l| l.starts_with('/'))?);
    (code == 0 && p.is_file()).then_some(p)
}

pub fn find_claude_in(home: &Path, which: &dyn Fn(&str) -> Option<PathBuf>, login_shell: bool) -> Option<(PathBuf, &'static str)> {
    if let Some(p) = which("claude") {
        return Some((p, "PATH"));
    }
    let env = |k: &str| std::env::var(k).ok();
    if let Some(c) = claude_candidates(tools::os(), home, &env).into_iter().find(|(p, _)| p.is_file()) {
        return Some(c);
    }
    if login_shell {
        return login_which("claude").map(|p| (p, "login shell"));
    }
    None
}

pub fn find_claude(home: &Path) -> Option<(PathBuf, &'static str)> {
    find_claude_in(home, &platform::which, true)
}

// Claude Code inside WSL (Forge on Windows) ----------------------------------------------------------------------------

/// Claude Code installed only inside WSL, found by a Forge running on Windows. Forge opens it there (a Windows
/// Terminal tab into the distro) with every path translated, and its Forge tools are this `forge.exe` reached through
/// WSL's Windows interop (`/mnt/c/.../forge.exe mcp`), so they talk to the Windows engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WslClaude {
    pub distro: String,
    /// Linux path: `/home/me/.local/bin/claude`.
    pub path: String,
    /// Linux home: `/home/me`.
    pub home: String,
    /// Where Windows drives are mounted: `/mnt/`.
    pub root: String,
}

/// Looks for Claude in the default distro and says where (key=value lines, so a chatty profile can't shift them).
/// A `claude` under /mnt is Windows' own (interop PATH): not this one. `\134` is a backslash (`C:\`) kept out of the
/// Windows command line.
pub const WSL_PROBE: &str = r#"c=$(command -v claude 2>/dev/null)
case "$c" in /mnt/*|"") c="";; esac
if [ -z "$c" ]; then
  for f in "$HOME/.local/bin/claude" "$HOME/.claude/local/claude" "$HOME/.npm-global/bin/claude" "$HOME/.local/share/mise/shims/claude" /usr/local/bin/claude; do
    if [ -x "$f" ]; then c=$f; break; fi
  done
fi
if [ -z "$c" ] && command -v bash >/dev/null 2>&1; then
  c=$(bash -ic 'command -v claude' 2>/dev/null </dev/null | tail -n 1)
fi
case "$c" in /mnt/*) c="";; /*) ;; *) c="";; esac
printf 'forge-claude=%s\nforge-home=%s\nforge-distro=%s\nforge-root=%s\n' "$c" "$HOME" "$WSL_DISTRO_NAME" "$(wslpath -u "$(printf 'C:\134')" 2>/dev/null)"
"#;

/// Reads `WSL_PROBE`'s output. None when Claude isn't there (or the answer makes no sense).
pub fn parse_wsl_probe(out: &str) -> Option<WslClaude> {
    let get = |k: &str| out.lines().rev().find_map(|l| l.trim_end_matches('\r').strip_prefix(k).map(str::to_string)).unwrap_or_default();
    let (path, home, distro, root) = (get("forge-claude="), get("forge-home="), get("forge-distro="), get("forge-root="));
    if !path.starts_with('/') || !home.starts_with('/') || distro.is_empty() || distro.contains(['\\', '/']) {
        return None;
    }
    // `/mnt/c/` -> `/mnt/`; automount elsewhere (`/c/`) -> `/`.
    let root = root.trim().strip_suffix("c/").filter(|r| r.starts_with('/')).unwrap_or("/mnt/").to_string();
    Some(WslClaude { distro, path, home, root })
}

/// A Windows path as the Linux in `distro` sees it: `C:\x\y` -> `<root>c/x/y`; `\\wsl$\<distro>\x` and
/// `\\wsl.localhost\<distro>\x` -> `/x`. None: another distro, a network share, a relative path.
pub fn win_to_wsl(p: &str, distro: &str, root: &str) -> Option<String> {
    let p = p.replace('/', "\\");
    let p = if let Some(r) = p.strip_prefix("\\\\?\\UNC\\") { format!("\\\\{r}") } else { p.strip_prefix("\\\\?\\").unwrap_or(&p).to_string() };
    let join = |parts: &mut dyn Iterator<Item = &str>| parts.filter(|x| !x.is_empty()).collect::<Vec<_>>().join("/");
    if let Some(unc) = p.strip_prefix("\\\\") {
        let mut it = unc.split('\\');
        let host = it.next()?;
        let d = it.next()?;
        if !(host.eq_ignore_ascii_case("wsl$") || host.eq_ignore_ascii_case("wsl.localhost")) || !d.eq_ignore_ascii_case(distro) {
            return None;
        }
        return Some(format!("/{}", join(&mut it)));
    }
    let b = p.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_alphabetic() || b[1] != b':' || (b.len() > 2 && b[2] != b'\\') {
        return None;
    }
    let root = if root.ends_with('/') { root.to_string() } else { format!("{root}/") };
    let rest = join(&mut p[2..].split('\\'));
    let drive = (b[0] as char).to_ascii_lowercase();
    Some(if rest.is_empty() { format!("{root}{drive}") } else { format!("{root}{drive}/{rest}") })
}

/// A Linux path inside `distro` as Windows reads it: `\\wsl$\Ubuntu\home\me`.
pub fn wsl_unc(distro: &str, linux: &str) -> PathBuf {
    PathBuf::from(format!("\\\\wsl$\\{distro}{}", linux.replace('/', "\\")))
}

/// Looks like a Windows absolute path (`C:\..`, `C:/..`, `\\server\..`).
fn win_abs(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with("\\\\") || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
}

impl WslClaude {
    pub fn path_of(&self, p: &Path) -> Result<String, String> {
        let s = p.to_string_lossy();
        win_to_wsl(&s, &self.distro, &self.root).ok_or_else(|| {
            let other = s.to_ascii_lowercase().starts_with("\\\\wsl");
            if other { format!("{s} is in another WSL distro; Claude Code was found in {}", self.distro) } else { format!("Claude Code in WSL can't reach {s}") }
        })
    }

    /// Every Windows path in a JSON value (settings: the hook's forge.exe, additionalDirectories) as WSL sees it.
    pub fn json(&self, v: &mut Value) {
        match v {
            Value::String(s) if win_abs(s) => {
                if let Some(t) = win_to_wsl(s, &self.distro, &self.root) {
                    *s = t;
                }
            }
            Value::Array(a) => a.iter_mut().for_each(|x| self.json(x)),
            Value::Object(o) => o.values_mut().for_each(|x| self.json(x)),
            _ => {}
        }
    }

    /// Where this Claude keeps `~/.claude.json`, read from Windows.
    pub fn home_unc(&self) -> PathBuf {
        wsl_unc(&self.distro, &self.home)
    }
}

/// The first lines of a request Claude in WSL gets: where it is and where things run.
pub fn wsl_note(w: &WslClaude) -> String {
    format!(
        "Note from Forge: you are Claude Code inside WSL (\"{d}\"), and Forge runs on Windows. Windows paths in this request are under {r}<drive>/ here (C:\\Users\\me is {r}c/Users/me). Projects run on Windows: install Windows programs from here through Windows interop (winget.exe, powershell.exe), not inside this Linux, unless the request says otherwise.\n\n",
        d = w.distro,
        r = w.root
    )
}

type WslCache = Mutex<Option<(Instant, Option<WslClaude>)>>;

fn wsl_cache() -> &'static WslCache {
    static C: OnceLock<WslCache> = OnceLock::new();
    C.get_or_init(Default::default)
}

/// Claude Code inside the default WSL distro, for a Forge on Windows (None elsewhere, or when wsl.exe isn't there).
/// One probe at a time, kept 10 minutes (`fresh`: again when older than 15 s); the probe gives up after 20 s (a cold
/// WSL boots first).
pub fn wsl_claude(fresh: bool) -> Option<WslClaude> {
    if !cfg!(windows) {
        return None;
    }
    let mut g = wsl_cache().lock().unwrap();
    if let Some((at, w)) = g.as_ref() {
        let max = if fresh { Duration::from_secs(15) } else { Duration::from_secs(600) };
        if at.elapsed() < max {
            return w.clone();
        }
    }
    let w = if crate::runtime::wsl_available() {
        crate::runtime::wsl_exec(None, &["/bin/sh", "-lc", WSL_PROBE], Duration::from_secs(20)).ok().and_then(|(_, out)| parse_wsl_probe(&out))
    } else {
        None
    };
    *g = Some((Instant::now(), w.clone()));
    w
}

/// The `forge` MCP server entry Claude gets (`command` is this forge, as the Claude that runs it sees it). Claude in
/// WSL starts `forge.exe` through interop: the variables cross into Windows only when WSLENV names them (as they
/// are: they hold Windows values).
pub fn mcp_server(command: &str, env_in: &[(String, String)], wsl: bool) -> Value {
    let mut server = json!({"command": command, "args": ["mcp"]});
    let mut env = serde_json::Map::new();
    for (k, v) in env_in {
        env.insert(k.clone(), json!(v));
    }
    if wsl && !env.is_empty() {
        let names: Vec<&str> = env.keys().map(String::as_str).collect();
        let list = names.join(":");
        env.insert("WSLENV".into(), json!(list));
    }
    if !env.is_empty() {
        server["env"] = Value::Object(env);
    }
    server
}

/// `~/.claude.json` has a `forge` MCP server (user scope, or for `cwd`).
pub fn forge_connected(home: &Path, cwd: Option<&Path>) -> bool {
    let Ok(t) = std::fs::read_to_string(home.join(".claude.json")) else { return false };
    let Ok(v) = serde_json::from_str::<Value>(&t) else { return false };
    v["mcpServers"].get("forge").is_some() || cwd.is_some_and(|c| v["projects"][c.to_string_lossy().as_ref()]["mcpServers"].get("forge").is_some())
}

fn can_open_terminal() -> bool {
    if cfg!(windows) || cfg!(target_os = "macos") {
        return true;
    }
    (platform::in_wsl() && platform::which("wt.exe").is_some()) || (platform::has_display() && platform::TERMINALS.iter().any(|(t, _)| platform::which(t).is_some()))
}

type AgentCache = Mutex<Option<(Instant, Agents)>>;

fn agent_cache() -> &'static AgentCache {
    static C: OnceLock<AgentCache> = OnceLock::new();
    C.get_or_init(Default::default)
}

pub fn preferred(e: &Engine) -> Option<Agent> {
    e.store.setting("agent").and_then(|v| v.as_str().and_then(Agent::parse))
}

/// Claude Code on this computer (kept a minute).
pub fn agents(e: &Engine, fresh: bool) -> Agents {
    if !fresh && let Some((at, a)) = agent_cache().lock().unwrap().as_ref()
        && at.elapsed() < Duration::from_secs(60)
    {
        return Agents { preferred: preferred(e), ..a.clone() };
    }
    let home = platform::home();
    let c = find_claude(&home);
    // Windows Claude Code first; else the one inside WSL.
    let w = if c.is_none() { wsl_claude(fresh) } else { None };
    let a = Agents {
        claude: c.as_ref().map(|x| x.0.to_string_lossy().into_owned()).or_else(|| w.as_ref().map(|w| w.path.clone())),
        claude_from: c.map(|x| x.1).or(w.as_ref().map(|_| "WSL")),
        claude_wsl: w.as_ref().map(|w| w.distro.clone()),
        forge_mcp: match &w {
            Some(w) => forge_connected(&w.home_unc(), None),
            None => forge_connected(&home, None),
        },
        preferred: preferred(e),
        terminal: can_open_terminal(),
    };
    *agent_cache().lock().unwrap() = Some((Instant::now(), a.clone()));
    a
}

/// The arguments that add Forge's tools to Claude Code for every folder (user scope).
pub fn connect_args(forge: &str) -> Vec<String> {
    ["mcp", "add", "--scope", "user", "forge", "--", forge, "mcp"].iter().map(|x| x.to_string()).collect()
}

/// Connects Claude Code to Forge with Claude's own CLI (the welcome's "Connect Claude Code"). Nothing to do when it
/// already is; an error when Claude Code isn't here.
pub fn connect_claude(e: &Engine) -> Result<Value, String> {
    let home = platform::home();
    let native = find_claude(&home);
    if native.is_none()
        && let Some(w) = wsl_claude(false)
    {
        return connect_claude_wsl(e, &w);
    }
    if forge_connected(&home, None) {
        write_machine_setup(&home, this_forge());
        return Ok(json!({"connected": true, "already": true}));
    }
    let Some((claude, _)) = native else { return Err("Claude Code isn't on this computer".into()) };
    let forge = crate::update::kind::launch_path().map_err(|x| x.to_string())?.to_string_lossy().into_owned();
    let (code, out) = run_capture(Command::new(&claude).args(connect_args(&forge)).current_dir(&home), Duration::from_secs(30))?;
    if code != 0 {
        return Err(format!("Claude Code said: {}", out.lines().last().unwrap_or("it didn't work").trim()));
    }
    write_machine_setup(&home, Ok(forge.clone()));
    *agent_cache().lock().unwrap() = None;
    let _ = agents(e, true);
    Ok(json!({"connected": true}))
}

/// The one prompt every Claude Code session on this machine gets while Forge runs:
/// `forge hook prompt` prints it at session start, and only when the engine answers.
pub const FORGE_PROMPT: &str = "Forge is running on this computer: it runs and watches the user's projects. Use it through the forge MCP tools. Apps: list_projects, start / stop / restart (never `npm run dev`, `vite`, `uvicorn`, `docker compose up` and the like in Bash); output with service_logs and diagnose (never `tail -f`). Databases: connect. Keys and settings: env_names, set_env_from_user (never open or print env files; you only ever see names). Code: code_search and code_outline before Grep, Glob or Read. Sharing: share. New projects: new_project or add_project. Everything else (logs search, env files, groups, deploys when switched on): `more` lists it and runs it. Installs, builds, tests and git stay in Bash.";

const SHARE_SKILL: &str = include_str!("../../../plugin/skills/forge-share/SKILL.md");
const SKILL_MARKER: &str = "forge-managed:forge-share";

/// Puts Forge's sharing skill where every Claude session on this machine finds it. True when it wrote. A file
/// without Forge's marker is the person's own and stays as it is.
pub fn write_machine_skill(home: &Path) -> Result<bool, String> {
    let dir = home.join(".claude").join("skills").join("forge-share");
    let file = dir.join("SKILL.md");
    if let Ok(now) = std::fs::read_to_string(&file)
        && (now == SHARE_SKILL || !now.contains(SKILL_MARKER))
    {
        return Ok(false);
    }
    std::fs::create_dir_all(&dir).map_err(|x| x.to_string())?;
    std::fs::write(&file, SHARE_SKILL).map_err(|x| x.to_string())?;
    Ok(true)
}

/// Marks the SessionStart hook Forge put in `~/.claude/settings.json` (its args), so it's updated, never duplicated.
const PROMPT_ARGS: [&str; 2] = ["hook", "prompt"];

fn is_prompt_hook(h: &Value) -> bool {
    h["args"] == json!(PROMPT_ARGS) || h["command"].as_str().is_some_and(|c| c.trim_end().ends_with("hook prompt"))
}

/// Adds (or points at `exe` again) Forge's SessionStart hook in `~/.claude/settings.json`, keeping everything else
/// there as it is. True when it wrote. A settings file that isn't JSON is left alone.
pub fn write_prompt_hook(home: &Path, exe: &str) -> Result<bool, String> {
    let file = home.join(".claude").join("settings.json");
    let mut v: Value = match std::fs::read_to_string(&file) {
        Ok(t) if !t.trim().is_empty() => serde_json::from_str(&t).map_err(|_| format!("{} isn't valid JSON, so Forge left it alone", file.display()))?,
        _ => json!({}),
    };
    if !v.is_object() {
        return Err(format!("{} isn't a JSON object, so Forge left it alone", file.display()));
    }
    let want = json!({"type": "command", "command": exe, "args": PROMPT_ARGS, "timeout": 5});
    let starts = v["hooks"]["SessionStart"].as_array().cloned().unwrap_or_default();
    let mine: Vec<&Value> = starts.iter().flat_map(|g| g["hooks"].as_array().into_iter().flatten()).filter(|h| is_prompt_hook(h)).collect();
    if mine.len() == 1 && *mine[0] == want {
        return Ok(false);
    }
    let mut kept: Vec<Value> = starts
        .into_iter()
        .filter_map(|mut g| {
            let Some(hs) = g["hooks"].as_array() else { return Some(g) };
            let hs: Vec<Value> = hs.iter().filter(|h| !is_prompt_hook(h)).cloned().collect();
            if hs.is_empty() {
                return None;
            }
            g["hooks"] = Value::Array(hs);
            Some(g)
        })
        .collect();
    kept.push(json!({"hooks": [want]}));
    if !v["hooks"].is_object() {
        v["hooks"] = json!({});
    }
    v["hooks"]["SessionStart"] = Value::Array(kept);
    std::fs::create_dir_all(file.parent().unwrap()).map_err(|x| x.to_string())?;
    let text = serde_json::to_string_pretty(&v).map_err(|x| x.to_string())? + "\n";
    std::fs::write(&file, text).map_err(|x| x.to_string())?;
    Ok(true)
}

/// Forge's sharing skill and its session prompt for every Claude session under `home`; `exe` is this forge as that
/// Claude reaches it (a WSL path for Claude in WSL).
fn write_machine_setup(home: &Path, exe: Result<String, String>) {
    if let Err(x) = write_machine_skill(home) {
        eprintln!("forge: couldn't install Forge's skills: {x}");
    }
    if let Err(x) = exe.and_then(|exe| write_prompt_hook(home, &exe)) {
        eprintln!("forge: couldn't add Forge's session prompt to Claude Code: {x}");
    }
}

fn this_forge() -> Result<String, String> {
    crate::update::kind::launch_path().map(|p| p.to_string_lossy().into_owned()).map_err(|x| x.to_string())
}

fn this_forge_in(w: &WslClaude) -> Result<String, String> {
    w.path_of(&crate::update::kind::launch_path().map_err(|x| x.to_string())?)
}

/// At daemon start: refreshes the machine-wide skill and session prompt wherever Claude Code is already connected to Forge.
pub fn install_machine_skill() {
    let home = platform::home();
    if find_claude(&home).is_some() {
        if forge_connected(&home, None) {
            write_machine_setup(&home, this_forge());
        }
        return;
    }
    if let Some(w) = wsl_claude(false)
        && forge_connected(&w.home_unc(), None)
    {
        write_machine_setup(&w.home_unc(), this_forge_in(&w));
    }
}

/// `connect_claude` for Claude Code inside WSL: its own `claude mcp add`, pointing at this forge.exe through interop.
fn connect_claude_wsl(e: &Engine, w: &WslClaude) -> Result<Value, String> {
    if forge_connected(&w.home_unc(), None) {
        write_machine_setup(&w.home_unc(), this_forge_in(w));
        return Ok(json!({"connected": true, "already": true}));
    }
    let exe = w.path_of(&crate::update::kind::launch_path().map_err(|x| x.to_string())?)?;
    let script = r#""$1" mcp add --scope user forge -- "$2" mcp"#;
    let (ok, out) = crate::runtime::wsl_exec(Some(&w.distro), &["/bin/sh", "-c", script, "sh", &w.path, &exe], Duration::from_secs(30))?;
    if !ok {
        return Err(format!("Claude Code said: {}", out.lines().last().unwrap_or("it didn't work").trim()));
    }
    write_machine_setup(&w.home_unc(), Ok(exe.clone()));
    *agent_cache().lock().unwrap() = None;
    let _ = agents(e, true);
    Ok(json!({"connected": true}))
}

/// Anthropic's official Claude Code installers (code.claude.com/docs/en/setup, checked 2026-11-07). Constants, never
/// user input. Both install without admin rights into `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows).
pub const INSTALL_SH: &str = "https://claude.ai/install.sh";
pub const INSTALL_PS1: &str = "https://claude.ai/install.ps1";

/// Claude Code's own installer, for the menu's "Get Claude Code" (an agent can't install the agent).
pub fn claude_install_line() -> &'static str {
    if cfg!(windows) { "powershell -NoProfile -ExecutionPolicy Bypass -Command \"irm https://claude.ai/install.ps1 | iex\"" } else { "curl -fsSL https://claude.ai/install.sh | bash" }
}

/// What can run the official installer here: "powershell" (Windows), "curl" or "wget"; None when nothing can.
pub fn installer() -> Option<&'static str> {
    if cfg!(windows) {
        return Some("powershell");
    }
    ["curl", "wget"].into_iter().find(|t| platform::which(t).is_some())
}

/// Runs `claude_install_line` in a terminal window the person watches.
pub fn get_claude(e: &Engine) -> Result<Value, String> {
    let line = claude_install_line();
    tools::open_terminal_with(&e.data.join("agent"), line).map_err(|x| format!("could not open a terminal window: {x}. Run it yourself: {line}"))?;
    *agent_cache().lock().unwrap() = None;
    Ok(json!({"line": line}))
}

/// What the Setup page and the tour need in their one fetch.
pub fn summary(e: &Engine) -> Value {
    let a = agents(e, false);
    json!({"claude": a.claude.is_some(), "preferred": a.preferred})
}

// files ---------------------------------------------------------------------------------------------------------------------

const DESK_NOTE: &str = "Forge (the app that runs this person's projects) opened this session to install tools on this computer.\nDo only what the request asks. Ask before anything that needs an admin password, and run such commands so the\nperson types the password themselves. Never print, ask for or write passwords, tokens or env values.\nWhen you finish, call the forge tool `check_install` if you have it.\n";

pub fn slug(key: &str) -> String {
    let s: String = key.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    let s = s.trim_matches('-').to_string();
    let s: String = s.chars().take(40).collect();
    if s.is_empty() { "request".into() } else { s }
}

fn private_dir(d: &Path) -> Result<(), String> {
    std::fs::create_dir_all(d).map_err(|x| format!("{}: {x}", d.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_private(p: &Path, text: &str) -> Result<(), String> {
    // Windows PowerShell 5.1 reads a .ps1 without a BOM in the ANSI code page: non-ASCII paths would break.
    let bom = if p.extension().is_some_and(|x| x == "ps1") { "\u{FEFF}" } else { "" };
    std::fs::write(p, format!("{bom}{text}")).map_err(|x| format!("{}: {x}", p.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// The agent folder (`<data>/agent`) and its desk (where tool installs start).
pub fn dirs(data: &Path) -> Result<(PathBuf, PathBuf), String> {
    let base = data.join("agent");
    let desk = base.join("desk");
    private_dir(&base)?;
    private_dir(&desk)?;
    let note = desk.join("CLAUDE.md");
    if std::fs::read_to_string(&note).ok().as_deref() != Some(DESK_NOTE) {
        write_private(&note, DESK_NOTE)?;
    }
    Ok((base, desk))
}

/// Drops request files, scripts and markers older than a week.
fn sweep(base: &Path, desk: &Path) {
    let week = Duration::from_secs(7 * 24 * 3600);
    for d in [base, desk] {
        for f in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = f.path();
            let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("");
            let name = p.file_name().and_then(|x| x.to_str()).unwrap_or("");
            if name == "CLAUDE.md" || !matches!(ext, "md" | "sh" | "ps1" | "cmd" | "exited") {
                continue;
            }
            if f.metadata().and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).is_some_and(|age| age > week) {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// `--mcp-config` file so Claude has Forge's tools even before the person connected them. No values in it. `extra`
/// (a setup run's id and port) makes it the session's own file.
fn mcp_config(base: &Path, extra: &[(String, String)], stamp: &str, wsl: Option<&WslClaude>) -> Result<PathBuf, String> {
    let exe = crate::update::kind::launch_path().map_err(|x| x.to_string())?;
    let command = match wsl {
        Some(w) => w.path_of(&exe)?,
        None => exe.to_string_lossy().into_owned(),
    };
    let mut env: Vec<(String, String)> = ["FORGE_PORT", "FORGE_HOME"].iter().filter_map(|k| std::env::var(k).ok().map(|v| (k.to_string(), v))).collect();
    for (k, v) in extra {
        env.retain(|(x, _)| x != k);
        env.push((k.clone(), v.clone()));
    }
    let server = mcp_server(&command, &env, wsl.is_some());
    let name = match (extra.is_empty(), wsl.is_some()) {
        (true, false) => "forge-mcp.json".to_string(),
        (true, true) => "forge-mcp-wsl.json".to_string(),
        (false, _) => format!("{stamp}.mcp.json"),
    };
    let p = base.join(name);
    write_private(&p, &serde_json::to_string_pretty(&json!({"mcpServers": {"forge": server}})).unwrap_or_default())?;
    Ok(p)
}

pub(crate) fn sh_q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn ps_q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// How a terminal script starts Claude.
pub struct Launch<'a> {
    pub cwd: &'a Path,
    /// Claude's path when Forge found it.
    pub claude: Option<&'a Path>,
    pub mcp: Option<&'a Path>,
    /// More arguments, unquoted (`--settings <file>`, `-n <name>`, `--strict-mcp-config`, `--add-dir <dir>`).
    pub extra: &'a [String],
    pub marker: &'a Path,
    /// Run Anthropic's official installer first when Claude isn't there.
    pub install: bool,
    /// After installing: register Forge for every Claude session (this forge executable).
    pub connect: Option<&'a str>,
}

/// The terminal script that runs Claude with the request file (Linux, macOS, WSL).
/// The request goes first: `--mcp-config` takes several values, so anything after it would be read as another config.
/// Claude's own folder goes on PATH (an npm / nvm install is a node script with node next to it).
#[cfg(test)]
pub fn sh_script(cwd: &Path, claude: &Path, mcp: Option<&Path>, request: &Path, marker: &Path) -> String {
    sh_launch(&Launch { cwd, claude: Some(claude), mcp, extra: &[], marker, install: false, connect: None }, request)
}

/// `sh_script` with more arguments and, with `install`, the official installer when Claude isn't found.
pub fn sh_launch(l: &Launch, request: &Path) -> String {
    let mut args: Vec<String> = l.extra.iter().map(|a| sh_q(a)).collect();
    if let Some(m) = l.mcp {
        args.push("--mcp-config".into());
        args.push(sh_q(&m.to_string_lossy()));
    }
    let args = args.iter().map(|a| format!(" {a}")).collect::<String>();
    let cwd = sh_q(&l.cwd.to_string_lossy());
    let req = sh_q(&request.to_string_lossy());
    let marker = sh_q(&l.marker.to_string_lossy());
    let tail = format!(": > {marker}\necho\necho 'Forge: Claude is done here. Forge keeps track by itself; you can close this window.'\nread _forge_wait\n");
    if !l.install && let Some(claude) = l.claude {
        let path = claude.parent().map(|d| format!("PATH={}:\"$PATH\"\nexport PATH\n", sh_q(&d.to_string_lossy()))).unwrap_or_default();
        return format!("#!/bin/sh\n{path}cd {cwd} || exit 1\n{} \"$(cat {req})\"{args}\n{tail}", sh_q(&claude.to_string_lossy()));
    }
    let found = sh_q(&l.claude.map(|c| c.to_string_lossy().into_owned()).unwrap_or_default());
    let failed = sh_q(&format!("{}.failed", l.marker.to_string_lossy()));
    let connect = l.connect.map(|exe| format!("  \"$CLAUDE\" mcp add --scope user forge -- {} mcp >/dev/null 2>&1 || true\n", sh_q(exe))).unwrap_or_default();
    format!(
        "#!/bin/sh\ncd {cwd} || exit 1\nCLAUDE={found}\nif [ -z \"$CLAUDE\" ] || [ ! -x \"$CLAUDE\" ]; then\n  CLAUDE=\"$(command -v claude 2>/dev/null || true)\"\nfi\nif [ -z \"$CLAUDE\" ]; then\n  echo 'Forge: installing Claude Code with the official installer ({INSTALL_SH})'\n  {{ curl -fsSL {INSTALL_SH} || wget -qO- {INSTALL_SH}; }} | bash\n  CLAUDE=\"$HOME/.local/bin/claude\"\n  if [ ! -x \"$CLAUDE\" ]; then\n    : > {failed}\n    echo 'Forge: the install did not work (see above). Press Enter to close.'\n    read _forge_wait\n    exit 1\n  fi\n{connect}fi\nPATH=\"$(dirname \"$CLAUDE\")\":\"$PATH\"\nexport PATH\n\"$CLAUDE\" \"$(cat {req})\"{args}\n{tail}"
    )
}

/// The same for Windows PowerShell: Claude gets a one-line pointer to the request file (first, like `sh_script`).
#[cfg(test)]
pub fn ps1_script(cwd: &Path, claude: &Path, mcp: Option<&Path>, pointer: &str, marker: &Path) -> String {
    ps1_launch(&Launch { cwd, claude: Some(claude), mcp, extra: &[], marker, install: false, connect: None }, pointer)
}

/// `ps1_script` with more arguments and, with `install`, the official installer when Claude isn't found.
pub fn ps1_launch(l: &Launch, pointer: &str) -> String {
    let mut args: Vec<String> = l.extra.iter().map(|a| ps_q(a)).collect();
    if let Some(m) = l.mcp {
        args.push("--mcp-config".into());
        args.push(ps_q(&m.to_string_lossy()));
    }
    let args = args.iter().map(|a| format!(" {a}")).collect::<String>();
    let cwd = ps_q(&l.cwd.to_string_lossy());
    let marker = ps_q(&l.marker.to_string_lossy());
    let tail = format!("New-Item -ItemType File -Force -Path {marker} | Out-Null\r\nRead-Host 'Forge: Claude is done here. Press Enter to close'\r\n");
    if !l.install && let Some(claude) = l.claude {
        return format!("Set-Location -LiteralPath {cwd}\r\n& {} {}{args}\r\n{tail}", ps_q(&claude.to_string_lossy()), ps_q(pointer));
    }
    let found = ps_q(&l.claude.map(|c| c.to_string_lossy().into_owned()).unwrap_or_default());
    let failed = ps_q(&format!("{}.failed", l.marker.to_string_lossy()));
    let connect = l.connect.map(|exe| format!("  & $claude mcp add --scope user forge -- {} mcp | Out-Null\r\n", ps_q(exe))).unwrap_or_default();
    format!(
        "Set-Location -LiteralPath {cwd}\r\n$claude = {found}\r\nif (-not $claude -or -not (Test-Path -LiteralPath $claude)) {{\r\n  $c = Get-Command claude -ErrorAction SilentlyContinue\r\n  if ($c) {{ $claude = $c.Source }} else {{ $claude = '' }}\r\n}}\r\nif (-not $claude) {{\r\n  Write-Host 'Forge: installing Claude Code with the official installer ({INSTALL_PS1})'\r\n  irm {INSTALL_PS1} | iex\r\n  $claude = Join-Path $env:USERPROFILE '.local\\bin\\claude.exe'\r\n  if (-not (Test-Path -LiteralPath $claude)) {{\r\n    New-Item -ItemType File -Force -Path {failed} | Out-Null\r\n    Read-Host 'Forge: the install did not work (see above). Press Enter to close'\r\n    exit 1\r\n  }}\r\n{connect}}}\r\n& $claude {}{args}\r\n{tail}",
        ps_q(pointer)
    )
}

// jobs ------------------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentJob {
    pub key: String,
    pub name: String,
    pub agent: Agent,
    /// working | needs-you | finished | done | copied | failed | expired | dismissed
    pub state: String,
    pub message: Option<String>,
    pub thread: Option<String>,
    pub link: Option<String>,
    pub project: Option<String>,
    pub fix: bool,
    pub started: u64,
    pub ended: Option<u64>,
    #[serde(skip)]
    marker: Option<PathBuf>,
    #[serde(skip)]
    check: Check,
    #[serde(skip)]
    last_slow: u64,
}

const EXPIRE_MS: u64 = 45 * 60 * 1000;

fn reg() -> &'static Mutex<BTreeMap<String, AgentJob>> {
    static J: OnceLock<Mutex<BTreeMap<String, AgentJob>>> = OnceLock::new();
    J.get_or_init(Default::default)
}

pub fn pending(state: &str) -> bool {
    matches!(state, "working" | "needs-you" | "finished" | "copied")
}

pub fn job(key: &str) -> Option<AgentJob> {
    reg().lock().unwrap().get(key).cloned()
}

pub fn jobs_json() -> BTreeMap<String, AgentJob> {
    reg().lock().unwrap().clone()
}

pub fn dismiss(key: &str) -> bool {
    let mut g = reg().lock().unwrap();
    match g.get_mut(key) {
        Some(j) if j.state != "done" => {
            j.state = "dismissed".into();
            j.ended = Some(crate::logs::now_ms());
            true
        }
        _ => false,
    }
}

/// What a fresh look found.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Look {
    pub installed: bool,
    pub version: Option<String>,
    pub path: Option<String>,
    /// Found only by a login shell: Forge's own PATH (and so the projects it starts) misses it until a restart.
    #[serde(skip)]
    pub restart: bool,
}

/// `login_which` and, when it finds the program, Forge looks in that folder too from now on.
fn login_find(bin: &str) -> Option<PathBuf> {
    let p = login_which(bin)?;
    if let Some(d) = p.parent() {
        tools::learn_dir(d);
    }
    Some(p)
}

/// `slow`: also ask a login shell (a few hundred ms); the poller does that on its slow tick only.
fn look_extra(x: &Extra, slow: bool) -> Look {
    let Some(first) = x.verify.first() else { return Look::default() };
    let mut parts = first.split_whitespace();
    let bin = parts.next().unwrap_or("");
    let args: Vec<&str> = parts.collect();
    let path = tools::find(bin).or_else(|| if slow { login_find(bin) } else { None });
    let Some(path) = path else { return Look::default() };
    let r = run_capture(Command::new(&path).args(&args), Duration::from_secs(10)).ok();
    let ok = r.as_ref().is_some_and(|(c, _)| *c == 0);
    Look { installed: ok, version: r.and_then(|(_, o)| tools::parse_version(&o)), restart: !on_forge_path(&path.to_string_lossy()), path: Some(path.to_string_lossy().into_owned()) }
}

/// Is `path` on Forge's own PATH (what the projects it starts get)?
fn on_forge_path(path: &str) -> bool {
    let Some(dir) = Path::new(path).parent() else { return false };
    std::env::var_os("PATH").is_some_and(|v| std::env::split_paths(&v).any(|d| d == dir))
}

fn look_tool(t: &tools::Tool, slow: bool) -> Look {
    let f = tools::detect(t);
    if f.installed {
        let restart = f.path.as_deref().is_some_and(|p| !on_forge_path(p));
        return Look { installed: true, version: f.version, path: f.path, restart };
    }
    // A new terminal may find it where this process's PATH doesn't (an agent's install, before a Forge restart).
    if slow {
        for b in t.bins {
            if let Some(p) = login_find(b) {
                let version = run_capture(Command::new(&p).args(t.version_args), Duration::from_secs(10)).ok().and_then(|(_, o)| tools::parse_version(&o));
                return Look { installed: true, version, path: Some(p.to_string_lossy().into_owned()), restart: true };
            }
        }
    }
    Look::default()
}

fn look(e: &Engine, c: &Check, slow: bool) -> Look {
    match c {
        Check::Nothing => Look::default(),
        Check::Tool(id) => tools::get(id).map(|t| look_tool(t, slow)).unwrap_or_default(),
        Check::Extra(id) => extra(id).map(|x| look_extra(x, slow)).unwrap_or_default(),
        Check::Requirement { project, id } => match preflight::for_project(e, project, true) {
            Ok(v) => {
                let r = v["requirements"].as_array().and_then(|a| a.iter().find(|r| r["id"] == id.as_str()).cloned());
                match r {
                    // no longer needed counts as done
                    None => Look { installed: true, ..Default::default() },
                    Some(r) => Look { installed: r["status"] == "present", version: r["have"].as_str().map(String::from), ..Default::default() },
                }
            }
            Err(_) => Look::default(),
        },
        Check::Map { project, since } => Look { installed: crate::ext::envplus::connmap::mapped_at(e, project).is_some_and(|at| at >= *since), ..Default::default() },
        Check::Fix { project } => {
            let svcs = e.store.services(Some(project));
            let ok = !svcs.is_empty() && svcs.into_iter().all(|s| matches!(e.service_view(s).state, State::Running));
            Look { installed: ok, ..Default::default() }
        }
    }
}

/// A connections map was just stored: its map job (if one waits) is done.
pub fn mapped(e: &Engine, project: &str) {
    let key = format!("map:{project}");
    let Some(j) = job(&key) else { return };
    if j.state != "done" && look(e, &j.check, true).installed {
        mark_done(e, &key, false);
    }
}

/// A requirement job's key: two projects needing the same thing get a job each.
pub fn req_key(project: &str, req: &str) -> String {
    format!("{project}/{req}")
}

fn check_for(key: &str, project: Option<&str>) -> Check {
    if let Some(p) = key.strip_prefix("fix:") {
        return Check::Fix { project: p.into() };
    }
    if let Some(p) = key.strip_prefix("map:") {
        return Check::Map { project: p.into(), since: 0 };
    }
    if let Some((p, id)) = key.split_once('/')
        && id.contains(':')
        && !p.contains(':')
    {
        return Check::Requirement { project: p.into(), id: id.into() };
    }
    if let Some(t) = tools::get(key) {
        return Check::Tool(t.id);
    }
    if let Some(x) = extra(key) {
        return Check::Extra(x.id);
    }
    match project {
        Some(p) if key.contains(':') => Check::Requirement { project: p.into(), id: key.into() },
        _ => Check::Nothing,
    }
}

fn done_text(j: &AgentJob, restart: bool) -> String {
    if matches!(j.check, Check::Map { .. }) {
        format!("{}'s connections are labelled", j.name)
    } else if j.fix {
        format!("{} runs now", j.name)
    } else if restart {
        format!("{} is installed. Restart Forge so your projects can use it.", j.name)
    } else {
        format!("{} is installed", j.name)
    }
}

fn mark_done(e: &Engine, key: &str, restart: bool) {
    let j = {
        let mut g = reg().lock().unwrap();
        let Some(j) = g.get_mut(key) else { return };
        if j.state == "done" {
            return;
        }
        j.state = "done".into();
        j.ended = Some(crate::logs::now_ms());
        j.message = Some(done_text(j, restart));
        j.clone()
    };
    tools::forget();
    let map = matches!(j.check, Check::Map { .. });
    let summary = if map {
        format!("{} labelled {}'s connections", j.agent.label(), j.name)
    } else if j.fix {
        format!("{} got {} running", j.agent.label(), j.name)
    } else {
        format!("{} installed {}", j.agent.label(), j.name)
    };
    e.store.add_event(
        if map {
            "setup.mapped"
        } else if j.fix {
            "setup.fixed"
        } else {
            "setup.installed"
        },
        j.project.as_deref(),
        Some(key),
        &summary,
    );
    e.bump();
}

fn set_state(e: &Engine, key: &str, state: &str, message: Option<String>, now: u64) {
    let mut changed = false;
    if let Some(j) = reg().lock().unwrap().get_mut(key)
        && (j.state != state || j.message != message)
    {
        j.state = state.into();
        j.message = message;
        if matches!(state, "expired" | "failed") {
            j.ended = Some(now);
        }
        changed = true;
    }
    if changed {
        e.bump();
    }
}

/// A fresh look for one thing; updates its job. Used by the API (Check again), MCP check_install and the poller.
pub fn check(e: &Engine, key: &str, project: Option<&str>) -> Value {
    tools::forget();
    // An agent's check_install may name a bare requirement id plus projectId: that job's key is `<project>/<id>`.
    let full = match project {
        Some(p) if key.contains(':') && !key.contains('/') && !key.starts_with("fix:") && !key.starts_with("map:") => req_key(p, key),
        _ => key.to_string(),
    };
    let key = full.as_str();
    let j = job(key);
    let c = j.as_ref().map(|j| j.check.clone()).filter(|c| *c != Check::Nothing).unwrap_or_else(|| check_for(key, project));
    let l = look(e, &c, true);
    if l.installed && j.as_ref().is_some_and(|j| j.state != "done") {
        mark_done(e, key, l.restart);
    }
    let name = j.as_ref().map(|j| j.name.clone()).or_else(|| tools::get(key).map(|t| t.name.to_string())).or_else(|| extra(key).map(|x| x.name.to_string())).unwrap_or_else(|| key.to_string());
    let fix = matches!(c, Check::Fix { .. });
    let map = matches!(c, Check::Map { .. });
    let next = if c == Check::Nothing {
        format!("Forge doesn't know {key}: use a Setup tool id, an extra (android-sdk, openssh), or a requirement id with projectId.")
    } else if map {
        if l.installed { format!("{name}'s connections are labelled: tell the person what is mapped.") } else { format!("{name} has no connections map yet: call report_connections with the whole list.") }
    } else if l.installed {
        if fix {
            format!("{name} runs: tell the person it's ready.")
        } else if l.restart {
            format!("Forge finds {name}, but only in a new shell: tell the person it's installed and to restart Forge so projects can use it.")
        } else {
            format!("Forge finds {name}: tell the person it's ready.")
        }
    } else if fix {
        format!("{name} doesn't run yet: start it with the forge start tool, then check again.")
    } else {
        format!("Forge still can't find {name}. A new terminal or a Forge restart may be needed for PATH.")
    };
    json!({"job": job(key), "installed": l.installed, "version": l.version, "path": l.path, "next": next})
}

/// One round of the poller (`now` in ms). `only` limits it to one job (tests).
pub fn poll(e: &Engine, now: u64, only: Option<&str>) {
    let list: Vec<AgentJob> = reg().lock().unwrap().values().filter(|j| pending(&j.state) && only.is_none_or(|k| k == j.key)).cloned().collect();
    for j in list {
        if now.saturating_sub(j.started) > EXPIRE_MS {
            set_state(e, &j.key, "expired", Some(format!("Forge stopped waiting: press Check again when {} is done", j.name)), now);
            continue;
        }
        let slow_due = now.saturating_sub(j.last_slow) >= 12_000;
        // Requirement checks are heavy, and a copied request waits on a person: both every 15 s (and on focus).
        let rare = matches!(j.check, Check::Requirement { .. }) || j.state == "copied";
        if rare && now.saturating_sub(j.last_slow) < 15_000 {
            continue;
        }
        if (rare || slow_due)
            && let Some(x) = reg().lock().unwrap().get_mut(&j.key)
        {
            x.last_slow = now;
        }
        let l = look(e, &j.check, rare || slow_due);
        if l.installed {
            mark_done(e, &j.key, l.restart);
            continue;
        }
        // Not there yet: what is the agent doing?
        if j.marker.as_ref().is_some_and(|m| m.exists()) {
            set_state(e, &j.key, "finished", Some(format!("Claude finished, but Forge can't find {} yet", j.name)), now);
        }
    }
}

/// The poller: every 4 s while a job waits.
pub fn background(e: &Engine) {
    let e = e.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_secs(4));
            let any = reg().lock().unwrap().values().any(|j| pending(&j.state));
            if any {
                poll(&e, crate::logs::now_ms(), None);
            }
        }
    });
}

// launching --------------------------------------------------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn register(targets: &[Target], agent: Agent, state: &str, fix: bool, marker: Option<PathBuf>, thread: Option<String>, link: Option<String>, message: Option<String>) -> Vec<AgentJob> {
    let now = crate::logs::now_ms();
    let mut g = reg().lock().unwrap();
    targets
        .iter()
        .map(|t| {
            let j = AgentJob {
                key: t.key.clone(),
                name: t.name.clone(),
                agent,
                state: state.into(),
                message: message.clone(),
                thread: thread.clone(),
                link: link.clone(),
                project: t.project.clone(),
                fix,
                started: now,
                ended: None,
                marker: marker.clone(),
                check: t.check.clone(),
                last_slow: now,
            };
            g.insert(t.key.clone(), j.clone());
            j
        })
        .collect()
}

/// Which Forge Claude gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpMode {
    /// `--mcp-config` only when the person didn't connect Forge themselves.
    IfMissing,
    /// `--mcp-config` + `--strict-mcp-config`: this Forge and no other server (setup runs).
    Strict,
}

/// One agent session to open, with any request.
pub struct Spawn {
    /// File names: `<data>/agent/<slug>-<ms>.{md,sh,ps1,exited,settings.json}`.
    pub slug: String,
    pub cwd: PathBuf,
    pub prompt: String,
    pub mcp: McpMode,
    /// Claude only: session settings (permissions, hooks), passed with `--settings`.
    pub settings: Option<Value>,
    /// Claude only: `--add-dir`.
    pub add_dirs: Vec<PathBuf>,
    /// Claude missing: the script runs the official installer first.
    pub install_claude: bool,
    /// After that install: `claude mcp add --scope user forge`.
    pub connect: bool,
    /// Claude only: `-n`, the session's name.
    pub name: Option<String>,
    /// Claude only: more environment for Forge's MCP server in this session (`FORGE_SETUP_RUN`: the run it serves).
    pub mcp_env: Vec<(String, String)>,
}

pub struct Spawned {
    pub how: String,
    pub marker: Option<PathBuf>,
    pub thread: Option<String>,
    pub link: Option<String>,
    /// The request waits on the clipboard (Copy).
    pub copied: bool,
}

/// Opens an agent session with a request: Claude Code in a terminal window, or nothing (Copy: the
/// caller copies the request). Nothing here waits for the agent.
pub fn spawn(e: &Engine, agent: Agent, s: Spawn) -> Result<Spawned, String> {
    let (base, desk) = dirs(&e.data)?;
    sweep(&base, &desk);
    let home = platform::home();
    let stamp = format!("{}-{}", slug(&s.slug), crate::logs::now_ms());
    match agent {
        Agent::Copy => Ok(Spawned { how: "Request copied: paste it into your agent".into(), marker: None, thread: None, link: None, copied: true }),
        Agent::Claude => {
            let claude = find_claude(&home).map(|x| x.0);
            if claude.is_none()
                && let Some(w) = wsl_claude(false)
            {
                return spawn_wsl(&w, s, &base, &stamp);
            }
            if claude.is_none() && (!s.install_claude || installer().is_none()) {
                return Err("Claude Code isn't on this computer".into());
            }
            let request = base.join(format!("{stamp}.md"));
            write_private(&request, &s.prompt)?;
            let marker = base.join(format!("{stamp}.exited"));
            let mcp = match s.mcp {
                McpMode::Strict => Some(mcp_config(&base, &s.mcp_env, &stamp, None)?),
                McpMode::IfMissing if forge_connected(&home, Some(&s.cwd)) => None,
                McpMode::IfMissing => Some(mcp_config(&base, &s.mcp_env, &stamp, None)?),
            };
            let mut extra: Vec<String> = vec![];
            if let Some(v) = &s.settings {
                let f = base.join(format!("{stamp}.settings.json"));
                write_private(&f, &serde_json::to_string_pretty(v).unwrap_or_default())?;
                extra.extend(["--settings".to_string(), f.to_string_lossy().into_owned()]);
            }
            if let Some(n) = &s.name {
                extra.extend(["-n".to_string(), n.clone()]);
            }
            if s.mcp == McpMode::Strict {
                extra.push("--strict-mcp-config".into());
            }
            for d in &s.add_dirs {
                extra.extend(["--add-dir".to_string(), d.to_string_lossy().into_owned()]);
            }
            let exe = crate::update::kind::launch_path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            // npm's claude.cmd hands its arguments to cmd.exe, which runs `&`, `|`... and expands `%VAR%` even in
            // quotes: refuse rather than let a folder or user name run a command.
            if let Some(c) = claude.as_deref().filter(|c| is_batch(c)) {
                let all = extra.iter().map(String::as_str).chain(mcp.iter().filter_map(|m| m.to_str())).chain([s.cwd.to_str().unwrap_or("")]);
                if let Some(bad) = all.into_iter().find(|a| !cmd_safe(a)) {
                    return Err(format!("Claude Code here is npm's {} and can't safely take \"{bad}\". Install the native Claude Code (code.claude.com/docs/en/setup) or copy the request instead.", c.file_name().and_then(|f| f.to_str()).unwrap_or("claude.cmd")));
                }
            }
            let l = Launch { cwd: &s.cwd, claude: claude.as_deref(), mcp: mcp.as_deref(), extra: &extra, marker: &marker, install: s.install_claude && claude.is_none(), connect: (s.connect && !exe.is_empty()).then_some(exe.as_str()) };
            let script = if cfg!(windows) {
                // Never into a repo: the request file lives in Forge's own folders.
                let own = s.cwd.starts_with(&base);
                let in_desk = if own { s.cwd.join(format!("REQUEST-{stamp}.md")) } else { desk.join(format!("REQUEST-{stamp}.md")) };
                write_private(&in_desk, &s.prompt)?;
                let pointer = if own { format!("Read REQUEST-{stamp}.md in this folder and do what it asks.") } else { format!("Read {} and do what it asks.", in_desk.display()) };
                let p = base.join(format!("{stamp}.ps1"));
                write_private(&p, &ps1_launch(&l, &pointer))?;
                p
            } else {
                let p = base.join(format!("{stamp}.sh"));
                write_private(&p, &sh_launch(&l, &request))?;
                p
            };
            // A fixed title: names could hold `;` (Windows Terminal's separator) or `%VAR%` (cmd's start).
            platform::open_terminal_script(&s.cwd, "Forge - Claude Code", &script).map_err(|x| format!("could not open a terminal window: {x}. Copy the request instead."))?;
            let how = if claude.is_some() { "Claude Code opened in a terminal window" } else { "A terminal opened: Claude Code installs, then starts" };
            Ok(Spawned { how: how.into(), marker: Some(marker), thread: None, link: None, copied: false })
        }
    }
}

/// What a Claude session inside WSL runs: the sh script (every path as WSL sees it) and the window's arguments.
pub struct WslLaunch {
    pub script: String,
    /// Linux paths: where the window starts, the script to run.
    pub cwd: String,
    pub script_path: String,
}

/// Builds `spawn_wsl`'s script from Windows paths (pure: no file is touched). `extra` holds plain
/// arguments; `settings` / `mcp` / `add_dirs` / `request` / `marker` are Windows paths, translated here.
#[allow(clippy::too_many_arguments)]
pub fn wsl_launch(w: &WslClaude, cwd: &Path, request: &Path, marker: &Path, script: &Path, mcp: Option<&Path>, settings: Option<&Path>, name: Option<&str>, strict: bool, add_dirs: &[PathBuf]) -> Result<WslLaunch, String> {
    let mut extra: Vec<String> = vec![];
    if let Some(f) = settings {
        extra.extend(["--settings".to_string(), w.path_of(f)?]);
    }
    if let Some(n) = name {
        extra.extend(["-n".to_string(), n.to_string()]);
    }
    if strict {
        extra.push("--strict-mcp-config".into());
    }
    for d in add_dirs {
        extra.extend(["--add-dir".to_string(), w.path_of(d)?]);
    }
    let lcwd = w.path_of(cwd)?;
    let lmcp = mcp.map(|m| w.path_of(m)).transpose()?;
    let lmarker = w.path_of(marker)?;
    let lreq = w.path_of(request)?;
    let l = Launch { cwd: Path::new(&lcwd), claude: Some(Path::new(&w.path)), mcp: lmcp.as_deref().map(Path::new), extra: &extra, marker: Path::new(&lmarker), install: false, connect: None };
    Ok(WslLaunch { script: sh_launch(&l, Path::new(&lreq)), cwd: lcwd, script_path: w.path_of(script)? })
}

/// `spawn` for Claude Code inside WSL: the request (with a note on where it runs), settings and Forge's MCP entry
/// are written with WSL paths, then a Windows Terminal tab runs the script in the distro. The marker Forge watches
/// stays the Windows path of the same file.
fn spawn_wsl(w: &WslClaude, s: Spawn, base: &Path, stamp: &str) -> Result<Spawned, String> {
    let lcwd = w.path_of(&s.cwd)?;
    let request = base.join(format!("{stamp}.md"));
    write_private(&request, &format!("{}{}", wsl_note(w), s.prompt))?;
    let marker = base.join(format!("{stamp}.exited"));
    let mcp = match s.mcp {
        McpMode::IfMissing if forge_connected(&w.home_unc(), Some(Path::new(&lcwd))) => None,
        _ => Some(mcp_config(base, &s.mcp_env, stamp, Some(w))?),
    };
    let settings = match &s.settings {
        Some(v) => {
            let mut v = v.clone();
            w.json(&mut v);
            let f = base.join(format!("{stamp}.settings.json"));
            write_private(&f, &serde_json::to_string_pretty(&v).unwrap_or_default())?;
            Some(f)
        }
        None => None,
    };
    let script = base.join(format!("{stamp}.sh"));
    let l = wsl_launch(w, &s.cwd, &request, &marker, &script, mcp.as_deref(), settings.as_deref(), s.name.as_deref(), s.mcp == McpMode::Strict, &s.add_dirs)?;
    write_private(&script, &l.script)?;
    platform::open_wsl_terminal(base, "Forge - Claude Code", &w.distro, &l.cwd, &l.script_path).map_err(|x| format!("could not open a terminal window: {x}. Copy the request instead."))?;
    Ok(Spawned { how: format!("Claude Code opened in a terminal window ({}, WSL)", w.distro), marker: Some(marker), thread: None, link: None, copied: false })
}

/// The oldest Claude Code a setup session works with (exec-form hooks with `args` and `onFailure`).
pub const SETUP_MIN_CLAUDE: (u32, u32, u32) = (2, 1, 295);

/// `claude --version` as (major, minor, patch); None when it can't say.
pub fn claude_version(claude: &Path) -> Option<(u32, u32, u32)> {
    let (code, out) = run_capture(Command::new(claude).arg("--version"), Duration::from_secs(20)).ok()?;
    if code != 0 {
        return None;
    }
    parse_version(&out)
}

/// `claude_version` for the Claude Code `agents` found (inside WSL too).
pub fn claude_version_of(a: &Agents) -> Option<(u32, u32, u32)> {
    let c = a.claude.as_deref()?;
    let Some(distro) = &a.claude_wsl else { return claude_version(Path::new(c)) };
    let (ok, out) = crate::runtime::wsl_exec(Some(distro), &[c, "--version"], Duration::from_secs(20)).ok()?;
    if !ok {
        return None;
    }
    parse_version(&out)
}

/// "2.1.318 (Claude Code)" -> (2, 1, 318).
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let w = s.split_whitespace().find(|w| w.starts_with(|c: char| c.is_ascii_digit()) && w.contains('.'))?;
    let mut it = w.split('.').map(|x| x.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse::<u32>().ok());
    Some((it.next()??, it.next()??, it.next().flatten().unwrap_or(0)))
}

/// A batch shim (`claude.cmd`, `.bat`): cmd.exe parses its arguments.
pub fn is_batch(p: &Path) -> bool {
    p.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case("cmd") || x.eq_ignore_ascii_case("bat"))
}

/// Text cmd.exe takes literally (no `&|<>^%!"`).
pub fn cmd_safe(s: &str) -> bool {
    !s.chars().any(|c| "&|<>^%!\"".contains(c))
}

/// A private folder under `<data>/agent` with a CLAUDE.md (setup runs keep their rules there: Claude reads it as the
/// project memory of its working folder, so the rules survive a long session).
pub fn desk_with(data: &Path, name: &str, note: &str) -> Result<PathBuf, String> {
    let (base, _) = dirs(data)?;
    let d = base.join(name);
    private_dir(&d)?;
    let f = d.join("CLAUDE.md");
    if std::fs::read_to_string(&f).ok().as_deref() != Some(note) {
        write_private(&f, note)?;
    }
    Ok(d)
}

/// Hands `targets` to an agent. `agent` None: the remembered one. `remember`: store an explicit pick as the setting.
pub fn launch(e: &Engine, agent: Option<Agent>, targets: Vec<Target>, fix: bool, remember: bool) -> Result<Value, String> {
    let a = match agent {
        Some(a) => a,
        None => preferred(e).ok_or("pick Claude Code or Copy")?,
    };
    if targets.is_empty() {
        return Err("nothing to hand over".into());
    }
    let here = here();
    let cwd = if fix { targets[0].path.as_ref().map(|p| platform::native_path(p)) } else { None };
    let probe_dir = match &cwd {
        Some(c) => c.clone(),
        None => dirs(&e.data)?.1,
    };
    // Claude always has Forge's tools: without a connected forge server it gets one through --mcp-config.
    let tools_here = forge_connected(&platform::home(), Some(&probe_dir)) || a == Agent::Claude;
    let text = if fix { fix_prompt(&here, &targets[0], tools_here) } else { prompt(&here, &targets, tools_here) };
    launch_custom(e, Some(a), targets, cwd, &text, remember)
}

/// The launcher with a request the caller wrote (Bring's "Ask Claude to set this up"). `cwd` None: the desk.
/// Targets with a `fix:` key are watched as fixes (done when the project runs).
pub fn launch_custom(e: &Engine, agent: Option<Agent>, targets: Vec<Target>, cwd: Option<PathBuf>, text: &str, remember: bool) -> Result<Value, String> {
    let agent = match agent {
        Some(a) => a,
        None => preferred(e).ok_or("pick Claude Code or Copy")?,
    };
    if targets.is_empty() {
        return Err("nothing to hand over".into());
    }
    if remember && preferred(e) != Some(agent) {
        e.store.set_setting("agent", &json!(agent.id()))?;
    }
    let fix = targets.iter().all(|t| matches!(t.check, Check::Fix { .. }));
    let text = text.to_string();
    let cwd = match cwd {
        Some(c) => c,
        None => dirs(&e.data)?.1,
    };
    let sp = spawn(e, agent, Spawn { slug: targets[0].key.clone(), cwd, prompt: text.clone(), mcp: McpMode::IfMissing, settings: None, add_dirs: vec![], install_claude: false, connect: false, name: None, mcp_env: vec![] })?;
    let (state, msg) = match agent {
        Agent::Copy => ("copied", "Waiting for your agent"),
        Agent::Claude => ("working", "Claude Code is working in a terminal window"),
    };
    let jobs = register(&targets, agent, state, fix, sp.marker.clone(), sp.thread.clone(), sp.link.clone(), Some(msg.into()));
    let (how, thread, link) = (sp.how, sp.thread, sp.link);
    let names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
    let what = if targets.iter().all(|t| matches!(t.check, Check::Map { .. })) {
        "Map connections"
    } else if fix {
        "Fix"
    } else {
        "Install"
    };
    e.store.add_event("setup.agent", targets[0].project.as_deref(), Some(&targets[0].key), &format!("{what}: {} handed to {}", names.join(", "), agent.label()));
    e.bump();
    Ok(json!({"agent": agent, "how": how, "prompt": text, "jobs": jobs, "thread": thread, "link": link}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_hook_goes_in_once_and_keeps_the_rest() {
        let home = std::env::temp_dir().join(format!("forge-prompt-{}", crate::vault::random_hex(4)));
        let file = home.join(".claude/settings.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let mine = json!({"model": "opus", "hooks": {"PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "rtk.sh"}]}], "SessionStart": [{"hooks": [{"type": "command", "command": "caveman.sh"}]}, {"hooks": [{"type": "command", "command": "/old/forge hook prompt"}]}]}});
        std::fs::write(&file, mine.to_string()).unwrap();
        assert!(write_prompt_hook(&home, "/opt/forge").unwrap());
        assert!(!write_prompt_hook(&home, "/opt/forge").unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["model"], "opus");
        assert_eq!(v["hooks"]["PreToolUse"], mine["hooks"]["PreToolUse"]);
        let starts = v["hooks"]["SessionStart"].as_array().unwrap();
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[0]["hooks"][0]["command"], "caveman.sh");
        assert_eq!(starts[1]["hooks"][0], json!({"type": "command", "command": "/opt/forge", "args": ["hook", "prompt"], "timeout": 5}));
        // A new forge path replaces the old entry.
        assert!(write_prompt_hook(&home, "/new/forge").unwrap());
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(v["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
        assert_eq!(v["hooks"]["SessionStart"][1]["hooks"][0]["command"], "/new/forge");
        // Not JSON: left alone.
        std::fs::write(&file, "{ oops").unwrap();
        assert!(write_prompt_hook(&home, "/opt/forge").is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{ oops");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn machine_skill_installs_updates_and_leaves_your_own_alone() {
        let home = std::env::temp_dir().join(format!("forge-skill-{}", crate::vault::random_hex(4)));
        let file = home.join(".claude/skills/forge-share/SKILL.md");
        assert!(write_machine_skill(&home).unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SHARE_SKILL);
        assert!(!write_machine_skill(&home).unwrap());
        std::fs::write(&file, format!("old {SKILL_MARKER}")).unwrap();
        assert!(write_machine_skill(&home).unwrap());
        std::fs::write(&file, "my own version").unwrap();
        assert!(!write_machine_skill(&home).unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "my own version");
        let _ = std::fs::remove_dir_all(home);
    }

    fn here_wsl() -> Here {
        Here { os: tools::Os::Linux, distro: "Ubuntu 24.04".into(), arch: "x86_64", wsl: Some("Ubuntu".into()), managers: vec!["apt-get", "mise"] }
    }

    #[test]
    fn prompt_has_everything() {
        // SAFETY: tests only read this variable back to prove it's absent.
        unsafe { std::env::set_var("FORGE_TEST_SECRET", "hunter2") };
        let t = tool_targets(&["docker".into()]).unwrap();
        let p = prompt(&here_wsl(), &t, true);
        for want in ["Docker", "Ubuntu 24.04", "inside WSL", "apt-get", "https://docs.docker.com", "docker --version", "check_install"] {
            assert!(p.contains(want), "{want} in {p}");
        }
        for plan in &t[0].options {
            assert!(p.contains(&plan.text()), "{}", plan.text());
        }
        assert!(!p.contains("hunter2"));
        let p2 = prompt(&here_wsl(), &t, false);
        assert!(p2.contains("Check again") && !p2.contains("check_install"));
    }

    #[test]
    fn connect_claude_adds_forge_for_every_folder() {
        assert_eq!(connect_args("/opt/forge/forge").join(" "), "mcp add --scope user forge -- /opt/forge/forge mcp");
        let dir = std::env::temp_dir().join(format!("forge-connect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(!forge_connected(&dir, None));
        std::fs::write(dir.join(".claude.json"), r#"{"mcpServers":{"forge":{"command":"forge"}}}"#).unwrap();
        assert!(forge_connected(&dir, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prompt_multi_numbered() {
        let t = tool_targets(&["syft".into(), "osv-scanner".into()]).unwrap();
        let p = prompt(&here_wsl(), &t, false);
        assert!(p.contains("\n1. Syft\n") && p.contains("\n2. osv-scanner\n"), "{p}");
        assert_eq!(p.matches("How:").count(), 1);
        assert!(p.contains("2 things"));
    }

    #[test]
    fn targets_refuse_tailscale() {
        assert!(tool_targets(&["tailscale".into()]).is_err());
        assert_eq!(tool_targets(&["podman".into()]).unwrap()[0].key, "docker");
        let a = tool_targets(&["android-sdk".into()]).unwrap();
        assert_eq!(a[0].check, Check::Extra("android-sdk"));
        assert!(a[0].after.as_deref().unwrap_or("").contains("sdkmanager"));
        assert!(tool_targets(&["no-such-thing".into()]).is_err());
        assert!(tool_targets(&[]).is_err());
        assert_eq!(tool_targets(&["gh".into()]).unwrap()[0].after.as_deref().map(|a| a.contains("gh auth login")), Some(true));
    }

    fn engine_with_project(tag: &str) -> (PathBuf, Engine, crate::store::Project) {
        let tmp = std::env::temp_dir().join(format!("forge-agent-{tag}-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("projects").join("shop");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("package.json"), r#"{"scripts":{"dev":"vite"},"engines":{"node":">=20"}}"#).unwrap();
        std::fs::write(proj.join(".env.example"), "STRIPE_SECRET_KEY=\n").unwrap();
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::api::as_window(|| e.patch_settings(&json!({"projectFolders": {"personal": tmp.join("projects").to_string_lossy()}}))).unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        (tmp, e, p)
    }

    #[test]
    fn requirement_targets_skip_secrets() {
        let (tmp, e, p) = engine_with_project("req");
        let v = preflight::for_project(&e, &p.id, true).unwrap();
        let ids: Vec<String> = v["requirements"].as_array().unwrap().iter().filter_map(|r| r["id"].as_str().map(String::from)).collect();
        let secrets: Vec<String> = ids.iter().filter(|i| i.starts_with("secret:")).cloned().collect();
        let node = ids.iter().find(|i| i.starts_with("runtime:node")).cloned().expect("node requirement");
        let mut both = secrets.clone();
        both.push(node.clone());
        let t = requirement_targets(&e, &p.id, &both).unwrap();
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].key, req_key(&p.id, &node));
        assert!(t[0].need.as_deref().unwrap_or("").contains(">=20"), "{:?}", t[0].need);
        if !secrets.is_empty() {
            assert!(requirement_targets(&e, &p.id, &secrets).is_err());
        }
        assert!(requirement_targets(&e, &p.id, &["runtime:nope".into()]).is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn fix_prompt_names_tools() {
        let (tmp, e, p) = engine_with_project("fix");
        e.logs.push(&p.id, "web", "Error: password=topsecret123 rejected", true);
        let t = fix_target(&e, &p.id, None).unwrap();
        let s = fix_prompt(&here_wsl(), &t, false);
        for want in ["diagnose", "service_logs", "projectId", &p.id, "propose_manifest", "connect Forge first"] {
            assert!(s.contains(want), "{want} in {s}");
        }
        assert!(!s.contains("topsecret123"));
        assert!(fix_target(&e, &p.id, Some("nope")).is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn map_prompt_asks_for_the_report() {
        let (tmp, e, p) = engine_with_project("map");
        let t = map_target(&e, &p.id).unwrap();
        assert_eq!(t.key, format!("map:{}", p.id));
        assert!(matches!(&t.check, Check::Map { project, since } if *project == p.id && *since > 0));
        assert_eq!(check_for(&t.key, None), Check::Map { project: p.id.clone(), since: 0 });
        let s = map_prompt(&t, "local", &["web".into()], false);
        for want in ["report_connections", "projectId", &p.id, &p.path, "code_search", "code_outline", "environment_map", "Never put a value", "hard-coded", "propose (do not make)", "web", "connect Forge first"] {
            assert!(s.contains(want), "{want} in {s}");
        }
        assert!(!map_prompt(&t, "local", &[], true).contains("connect Forge first"));
        assert!(map_target(&e, "nope").is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn claude_candidates_per_os() {
        let home = Path::new("/h");
        let env = |k: &str| match k {
            "USERPROFILE" => Some("C:\\Users\\me".to_string()),
            "APPDATA" => Some("C:\\Users\\me\\AppData\\Roaming".to_string()),
            _ => None,
        };
        let w: Vec<PathBuf> = claude_candidates(tools::Os::Windows, home, &env).into_iter().map(|x| x.0).collect();
        assert!(w.contains(&PathBuf::from("C:\\Users\\me").join(".local").join("bin").join("claude.exe")));
        assert!(w.contains(&PathBuf::from("C:\\Users\\me\\AppData\\Roaming").join("npm").join("claude.cmd")));
        let none = |_: &str| None;
        let m: Vec<PathBuf> = claude_candidates(tools::Os::Macos, home, &none).into_iter().map(|x| x.0).collect();
        assert!(m.contains(&PathBuf::from("/opt/homebrew/bin/claude")));
        let l: Vec<PathBuf> = claude_candidates(tools::Os::Linux, home, &none).into_iter().map(|x| x.0).collect();
        assert!(l.contains(&home.join(".local").join("bin").join("claude")) && l.contains(&home.join(".claude").join("local").join("claude")));
        assert!(!l.contains(&PathBuf::from("/opt/homebrew/bin/claude")));
    }

    #[test]
    fn find_claude_in_home() {
        let home = std::env::temp_dir().join(format!("forge-claude-{}", crate::vault::random_hex(4)));
        let bin = home.join(".local").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join(if cfg!(windows) { "claude.exe" } else { "claude" });
        std::fs::write(&exe, "").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        if cfg!(windows) {
            // USERPROFILE decides on Windows; the candidate list is checked in claude_candidates_per_os.
            let _ = std::fs::remove_dir_all(home);
            return;
        }
        let none = |_: &str| None;
        let (p, from) = find_claude_in(&home, &none, false).unwrap();
        assert_eq!((p, from), (exe.clone(), "~/.local/bin"));
        let on_path = |_: &str| Some(PathBuf::from("/x/claude"));
        assert_eq!(find_claude_in(&home, &on_path, false).unwrap().1, "PATH");
        std::fs::remove_file(&exe).unwrap();
        assert!(find_claude_in(&home, &none, false).is_none());
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn launcher_script_quotes() {
        let data = std::env::temp_dir().join(format!("forge agent's {}", crate::vault::random_hex(4)));
        let (base, desk) = dirs(&data).unwrap();
        assert!(desk.join("CLAUDE.md").is_file());
        let req = base.join("docker-1.md");
        let marker = base.join("docker-1.exited");
        let sh = sh_script(&desk, Path::new("/home/me/.local/bin/claude"), Some(&base.join("forge-mcp.json")), &req, &marker);
        assert!(sh.contains("\"$(cat '") && sh.contains(": > '") && sh.contains("'\\''"), "{sh}");
        assert!(sh.contains("--mcp-config"));
        // `--mcp-config` takes several values: the request must come before it, or Claude reads it as a config.
        let run = sh.lines().find(|l| l.contains("--mcp-config")).unwrap();
        assert!(run.find("$(cat").unwrap() < run.find("--mcp-config").unwrap(), "{run}");
        assert!(sh.contains("PATH='/home/me/.local/bin':\"$PATH\"\nexport PATH"), "{sh}");
        #[cfg(unix)]
        {
            let f = base.join("t.sh");
            std::fs::write(&f, &sh).unwrap();
            let st = Command::new("sh").arg("-n").arg(&f).status().unwrap();
            assert!(st.success(), "sh -n: {sh}");
        }
        let ps = ps1_script(&desk, Path::new("C:\\Users\\me\\.local\\bin\\claude.exe"), None, "Read REQUEST-docker-1.md in this folder and do what it asks.", &marker);
        assert!(ps.contains("-LiteralPath") && ps.contains("Read REQUEST-docker-1.md") && ps.contains("''s"), "{ps}");
        let ps = ps1_script(&desk, Path::new("C:\\c.exe"), Some(Path::new("C:\\m.json")), "Read it.", &marker);
        let run = ps.lines().find(|l| l.contains("--mcp-config")).unwrap();
        assert!(run.find("Read it.").unwrap() < run.find("--mcp-config").unwrap(), "{run}");
        // PowerShell 5.1 needs the BOM to read non-ASCII paths right.
        let f = base.join("x.ps1");
        write_private(&f, "Set-Location 'C:\\Users\\Jürgen'").unwrap();
        assert!(std::fs::read_to_string(&f).unwrap().starts_with('\u{FEFF}'));
        assert_eq!(slug("runtime:node@>=20"), "runtime-node---20");
        let _ = std::fs::remove_dir_all(data);
    }

    fn ubuntu() -> WslClaude {
        WslClaude { distro: "Ubuntu".into(), path: "/home/me/.local/bin/claude".into(), home: "/home/me".into(), root: "/mnt/".into() }
    }

    #[test]
    fn windows_paths_as_wsl_sees_them() {
        let t = |p: &str| win_to_wsl(p, "Ubuntu", "/mnt/");
        assert_eq!(t("C:\\Users\\me\\shop").as_deref(), Some("/mnt/c/Users/me/shop"));
        assert_eq!(t("D:/work/a b/").as_deref(), Some("/mnt/d/work/a b"));
        assert_eq!(t("C:\\").as_deref(), Some("/mnt/c"));
        assert_eq!(t("\\\\?\\C:\\Program Files\\Forge\\forge.exe").as_deref(), Some("/mnt/c/Program Files/Forge/forge.exe"));
        assert_eq!(t("\\\\wsl$\\Ubuntu\\home\\me\\shop").as_deref(), Some("/home/me/shop"));
        assert_eq!(t("\\\\wsl.localhost\\ubuntu\\home\\me").as_deref(), Some("/home/me"), "distro names ignore case");
        assert_eq!(t("\\\\?\\UNC\\wsl.localhost\\Ubuntu\\srv").as_deref(), Some("/srv"));
        assert_eq!(t("\\\\wsl$\\Ubuntu").as_deref(), Some("/"));
        assert_eq!(t("\\\\wsl.localhost\\Debian\\home\\me"), None, "another distro");
        assert_eq!(t("\\\\server\\share\\x"), None, "a network share");
        assert_eq!(t("relative\\x"), None);
        assert_eq!(t("C:relative"), None);
        assert_eq!(win_to_wsl("C:\\x", "Ubuntu", "/").as_deref(), Some("/c/x"), "automount root /");
        assert_eq!(wsl_unc("Ubuntu", "/home/me/.claude.json"), PathBuf::from("\\\\wsl$\\Ubuntu\\home\\me\\.claude.json"));
        let w = ubuntu();
        assert!(w.path_of(Path::new("\\\\wsl$\\Debian\\x")).unwrap_err().contains("another WSL distro"));
        let mut v = json!({"hooks": {"PreToolUse": [{"hooks": [{"command": "C:\\Users\\me\\forge.exe", "args": ["hook", "--port", "7420"]}]}]}, "permissions": {"additionalDirectories": ["C:\\code\\a", "\\\\wsl$\\Ubuntu\\srv\\b"], "allow": ["Read(~/x)"]}});
        w.json(&mut v);
        assert_eq!(v["hooks"]["PreToolUse"][0]["hooks"][0]["command"], "/mnt/c/Users/me/forge.exe");
        assert_eq!(v["permissions"]["additionalDirectories"], json!(["/mnt/c/code/a", "/srv/b"]));
        assert_eq!(v["permissions"]["allow"], json!(["Read(~/x)"]));
        assert_eq!(v["hooks"]["PreToolUse"][0]["hooks"][0]["args"], json!(["hook", "--port", "7420"]));
    }

    #[test]
    fn wsl_probe_answers() {
        let out = "Welcome to Ubuntu\nforge-claude=/home/me/.local/bin/claude\r\nforge-home=/home/me\nforge-distro=Ubuntu-24.04\nforge-root=/mnt/c/\n";
        assert_eq!(parse_wsl_probe(out), Some(WslClaude { distro: "Ubuntu-24.04".into(), path: "/home/me/.local/bin/claude".into(), home: "/home/me".into(), root: "/mnt/".into() }));
        assert_eq!(parse_wsl_probe("forge-claude=\nforge-home=/home/me\nforge-distro=Ubuntu\nforge-root=/mnt/c/\n"), None, "no Claude");
        assert_eq!(parse_wsl_probe("forge-claude=/c\nforge-home=/root\nforge-distro=U\nforge-root=\n").unwrap().root, "/mnt/", "no wslpath: the default");
        assert_eq!(parse_wsl_probe("forge-claude=/c\nforge-home=/root\nforge-distro=U\nforge-root=/c/\n").unwrap().root, "/");
        assert_eq!(parse_wsl_probe("WSL is not installed"), None);
        // The probe itself, for real, when these tests run inside WSL.
        #[cfg(unix)]
        if platform::in_wsl() {
            let out = Command::new("sh").arg("-lc").arg(WSL_PROBE).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            for k in ["forge-claude=", "forge-home=", "forge-distro=", "forge-root="] {
                assert!(text.contains(k), "{k} in {text}");
            }
            assert!(text.contains("forge-root=/mnt/c/") || text.contains("forge-root=/"), "{text}");
            if let Some(w) = parse_wsl_probe(&text) {
                assert!(Path::new(&w.path).is_file() && !w.path.starts_with("/mnt/"), "{w:?}");
                assert_eq!(w.distro, std::env::var("WSL_DISTRO_NAME").unwrap());
            }
        }
    }

    #[test]
    fn wsl_launch_translates_everything() {
        let w = ubuntu();
        let base = Path::new("C:\\Users\\Jo's PC\\AppData\\Roaming\\forge\\agent");
        let cwd = Path::new("\\\\wsl.localhost\\Ubuntu\\home\\me\\shop");
        let l = wsl_launch(
            &w,
            cwd,
            &base.join("setup-1.md"),
            &base.join("setup-1.exited"),
            &base.join("setup-1.sh"),
            Some(&base.join("setup-1.mcp.json")),
            Some(&base.join("setup-1.settings.json")),
            Some("Forge setup"),
            true,
            &[PathBuf::from("D:\\code\\api")],
        )
        .unwrap();
        let a = "/mnt/c/Users/Jo'\\''s PC/AppData/Roaming/forge/agent";
        assert_eq!(l.cwd, "/home/me/shop");
        assert_eq!(l.script_path, "/mnt/c/Users/Jo's PC/AppData/Roaming/forge/agent/setup-1.sh");
        let sc = &l.script;
        for want in [
            "cd '/home/me/shop' || exit 1".to_string(),
            "PATH='/home/me/.local/bin':\"$PATH\"".to_string(),
            format!("'/home/me/.local/bin/claude' \"$(cat '{a}/setup-1.md')\" '--settings' '{a}/setup-1.settings.json' '-n' 'Forge setup' '--strict-mcp-config' '--add-dir' '/mnt/d/code/api' --mcp-config '{a}/setup-1.mcp.json'"),
            format!(": > '{a}/setup-1.exited'"),
        ] {
            assert!(sc.contains(&want), "{want}\nin\n{sc}");
        }
        assert!(!sc.contains("C:\\") && !sc.contains("wsl.localhost") && !sc.contains("D:"), "no Windows path left: {sc}");
        assert!(!sc.contains('\r'));
        #[cfg(unix)]
        {
            let f = std::env::temp_dir().join(format!("forge-wsl-{}.sh", crate::vault::random_hex(4)));
            std::fs::write(&f, sc).unwrap();
            assert!(Command::new("sh").arg("-n").arg(&f).status().unwrap().success(), "sh -n: {sc}");
            let _ = std::fs::remove_file(f);
        }
        assert!(wsl_launch(&w, Path::new("\\\\wsl$\\Debian\\x"), &base.join("a.md"), &base.join("a.exited"), &base.join("a.sh"), None, None, None, false, &[]).is_err());

        // The window: Windows Terminal into the distro, else a plain console; no shell parses the line.
        let (p, args) = platform::wsl_terminal_argv(true, "Forge - Claude Code", "Ubuntu", "/home/me/a;b", &l.script_path);
        assert_eq!(p, "wt");
        assert_eq!(args, ["-w", "0", "nt", "--title", "Forge - Claude Code", "wsl.exe", "-d", "Ubuntu", "--cd", r"/home/me/a\;b", "--exec", "/bin/sh", "-l", "/mnt/c/Users/Jo's PC/AppData/Roaming/forge/agent/setup-1.sh"]);
        let (p, args) = platform::wsl_terminal_argv(false, "Forge - Claude Code", "Ubuntu", "/home/me/shop", "/x.sh");
        assert_eq!((p.as_str(), args[0].as_str(), args.last().unwrap().as_str()), ("conhost.exe", "wsl.exe", "/x.sh"));

        // Forge's tools: this forge.exe through interop, its variables let across by WSLENV.
        let env = vec![("FORGE_PORT".to_string(), "7487".to_string()), ("FORGE_SETUP_RUN".to_string(), "run-1".to_string())];
        let m = mcp_server("/mnt/c/Program Files/Forge/forge.exe", &env, true);
        assert_eq!(m, json!({"command": "/mnt/c/Program Files/Forge/forge.exe", "args": ["mcp"], "env": {"FORGE_PORT": "7487", "FORGE_SETUP_RUN": "run-1", "WSLENV": "FORGE_PORT:FORGE_SETUP_RUN"}}));
        assert!(mcp_server("C:\\f.exe", &env, false)["env"].get("WSLENV").is_none());
        assert!(mcp_server("C:\\f.exe", &[], true).get("env").is_none());
        let note = wsl_note(&w);
        assert!(note.contains("inside WSL (\"Ubuntu\")") && note.contains("/mnt/c/Users/me") && note.contains("winget.exe"), "{note}");
    }

    /// On real Windows with WSL: the generated script, run by the same `wsl.exe` arguments the window gets (hidden
    /// here, `echo` standing in for Claude), sees the request and the translated paths, and its marker lands on the
    /// Windows side. `FORGE_REAL_WSL=1 forge-<hash>.exe real_wsl --ignored`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn real_wsl_runs_the_script_and_drops_the_marker() {
        if std::env::var("FORGE_REAL_WSL").is_err() {
            return;
        }
        let found = wsl_claude(true).expect("Claude Code in the default WSL distro");
        let w = WslClaude { path: "/bin/echo".into(), ..found };
        let base = std::env::temp_dir().join(format!("forge wsl's {}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&base).unwrap();
        let req = base.join("r.md");
        std::fs::write(&req, "install docker; \"quoted\" $HOME").unwrap();
        let (marker, script) = (base.join("r.exited"), base.join("r.sh"));
        let mcp = base.join("r.mcp.json");
        let l = wsl_launch(&w, &base, &req, &marker, &script, Some(&mcp), None, Some("Forge setup"), true, &[]).unwrap();
        std::fs::write(&script, &l.script).unwrap();
        let (_, args) = platform::wsl_terminal_argv(false, "Forge - Claude Code", &w.distro, &l.cwd, &l.script_path);
        let out = Command::new(&args[0]).args(&args[1..]).stdin(std::process::Stdio::null()).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("install docker; \"quoted\" $HOME"), "{text}");
        assert!(text.contains(&format!("--mcp-config {}", w.path_of(&mcp).unwrap())) && text.contains("-n Forge setup --strict-mcp-config"), "{text}");
        assert!(marker.is_file(), "marker on the Windows side: {text}");
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn jobs_flow() {
        let (tmp, e, _) = engine_with_project("jobs");
        let t = tool_targets(&["forge-test-missing".into()]).unwrap();
        let v = launch(&e, Some(Agent::Copy), t, false, false).unwrap();
        assert!(v["prompt"].as_str().unwrap().contains("Forge test tool"));
        assert_eq!(job("forge-test-missing").unwrap().state, "copied");
        let started = job("forge-test-missing").unwrap().started;
        poll(&e, started + 5_000, Some("forge-test-missing"));
        assert_eq!(job("forge-test-missing").unwrap().state, "copied");
        let c = check(&e, "forge-test-missing", None);
        assert_eq!(c["installed"], false);
        assert!(dismiss("forge-test-missing"));
        assert_eq!(job("forge-test-missing").unwrap().state, "dismissed");
        // ask again, then the clock moves past the wait
        let t = tool_targets(&["forge-test-missing".into()]).unwrap();
        launch(&e, Some(Agent::Copy), t, false, false).unwrap();
        let started = job("forge-test-missing").unwrap().started;
        poll(&e, started + EXPIRE_MS + 1, Some("forge-test-missing"));
        assert_eq!(job("forge-test-missing").unwrap().state, "expired");
        assert!(preferred(&e).is_none(), "not remembered without remember");
        let t = tool_targets(&["forge-test-missing".into()]).unwrap();
        launch(&e, Some(Agent::Copy), t, false, true).unwrap();
        assert_eq!(preferred(&e), Some(Agent::Copy));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn settings_agent() {
        let (tmp, e, _) = engine_with_project("set");
        e.patch_settings(&json!({"agent": "claude"})).unwrap();
        assert_eq!(e.settings()["agent"], "claude");
        assert_eq!(preferred(&e), Some(Agent::Claude));
        assert!(e.patch_settings(&json!({"agent": "rm -rf"})).is_err());
        e.patch_settings(&json!({"agent": null})).unwrap();
        assert_eq!(preferred(&e), None);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn fix_check_needs_running_services() {
        let (tmp, e, p) = engine_with_project("fixchk");
        assert!(!look(&e, &Check::Fix { project: p.id.clone() }, false).installed);
        assert_eq!(check_for("fix:shop", None), Check::Fix { project: "shop".into() });
        assert_eq!(check_for("podman", None), Check::Tool("docker"));
        assert_eq!(check_for("runtime:node@>=20", Some("shop")), Check::Requirement { project: "shop".into(), id: "runtime:node@>=20".into() });
        assert_eq!(check_for("runtime:node@>=20", None), Check::Nothing);
        assert_eq!(check_for("shop/runtime:node@>=20", None), Check::Requirement { project: "shop".into(), id: "runtime:node@>=20".into() });
        let _ = std::fs::remove_dir_all(tmp);
    }
}
