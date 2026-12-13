//! Where the engine runs, decided by the window (and honoured by the CLI and `forge mcp`) before any engine exists.
//!
//! Every OS runs the engine natively. On Windows the user can instead pick a WSL distro: the window, the CLI and
//! `forge mcp` stay on Windows, while the engine (and so every project, toolchain and database) runs inside Linux.
//! WSL forwards the engine's 127.0.0.1 port to Windows, so the client side does not change at all.
//!
//! The choice lives in `client.json` next to the Windows data folder, not in the engine's database: it has to be
//! known before an engine is started.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const VER: &str = env!("CARGO_PKG_VERSION");

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LocalConfig {
    /// The welcome tour was finished or skipped.
    #[serde(default)]
    pub onboarded: bool,
    /// Empty: the engine runs on this computer. Otherwise the WSL distro it runs in (Windows only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wsl: Option<WslTarget>,
    /// The engine's port when the usual one (7420) is taken by another program (Forge v2, anything else).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// The Projects page's view, remembered: 0 Recent, 1 All, 2 Running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects_view: Option<u8>,
    /// Old Calm motion switch: still read (true = Calm when `motion` is unset) and written as `motion != "full"`, so an
    /// older build reading the file stays calm.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reduced_motion: bool,
    /// "system" | "dark" | "light" | "midnight" | "dim" | "sand" | "contrast". None = "system".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
    /// "ember" | "ocean" | "lagoon" | "orchid" | "graphite". None = "ember".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
    /// "full" | "calm" | "off". None = Calm when `reduced_motion`, else Full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<String>,
    /// The last dark and light themes picked (Ctrl+Shift+L flips between them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dark: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_light: Option<String>,
    /// Milestones already celebrated with confetti ("welcome", ...), so each one fires once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub celebrated: Vec<String>,
    /// The sidebar's More section is unfolded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sidebar_more_open: bool,
    /// Projects opened lately, newest first (max 10): the palette's Recent group.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent: Vec<String>,
    /// Palette commands run lately, newest first (max 5).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_cmds: Vec<String>,
    /// The Projects page's "N projects aren't in Forge yet" was hidden at this count (it shows again when more arrive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub found_dismissed: Option<usize>,
    /// Which zone the window shows times in: `local` (this computer, the default) or `server` (the engine's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub times: Option<String>,
    /// The Projects page's "Let Claude Code run these too" card was closed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub claude_card_closed: bool,
    /// Find projects also moves the env files it brings into the vault (off by default).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bring_move_env: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WslTarget {
    pub distro: String,
    /// The Linux `forge` inside the distro (absolute, or `forge` for PATH).
    pub forge: String,
}

fn path() -> PathBuf {
    crate::platform::data_dir().join("client.json")
}

pub fn load() -> LocalConfig {
    std::fs::read(path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save(c: &LocalConfig) -> Result<(), String> {
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(c).unwrap_or_default()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &p).map_err(|e| e.to_string())
}

/// The WSL target the engine should run in, when that's what the user chose (always `None` off Windows). The
/// window pins where it agreed the engine runs (`windowid::pin_wsl`, its own DPAPI record): when `client.json` names
/// another distro or engine path, the pinned one stays in use (nothing named only in the file is started) until the
/// person answers in the window (`location`, `answer_location`).
pub fn wsl_target() -> Option<WslTarget> {
    if cfg!(windows) && std::env::var_os("FORGE_NATIVE").is_none() { pick(load().wsl, crate::windowid::pinned_wsl()).0 } else { None }
}

/// What the window's place record says (`windowid::pinned_wsl`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pinned {
    /// The window agreed the engine runs here (None: on this computer).
    Yes(Option<WslTarget>),
    /// Never pinned: the window's first start (neither its key nor its place record exists).
    No,
    /// The record can't be read, or is gone while the key is there: the window asks before trusting any engine.
    Unknown,
}

/// Whether `client.json` still names where the window agreed the engine runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Location {
    Same,
    /// "Forge's engine location changed to `named`. Use it / Keep the old one" (`pinned` stays in use meanwhile).
    Changed { pinned: Option<WslTarget>, named: Option<WslTarget> },
    /// The window can't tell where it agreed the engine runs (REVIEW-1 M4): it trusts no engine until the person
    /// confirms `named` (the CLI meanwhile uses `named`, as an agent may anyway).
    Unconfirmed { named: Option<WslTarget> },
}

/// The target to use and whether the file changed.
fn pick(named: Option<WslTarget>, pinned: Pinned) -> (Option<WslTarget>, Location) {
    match pinned {
        Pinned::Yes(p) if p != named => (p.clone(), Location::Changed { pinned: p, named }),
        Pinned::Unknown => (named.clone(), Location::Unconfirmed { named }),
        _ => (named, Location::Same),
    }
}

/// For the window's prompt (P3; always `Same` off Windows).
pub fn location() -> Location {
    if cfg!(windows) && std::env::var_os("FORGE_NATIVE").is_none() { pick(load().wsl, crate::windowid::pinned_wsl()).1 } else { Location::Same }
}

/// The person's answer to a changed location: `use_named` pins what `client.json` names, else the file goes back to
/// the pinned place.
#[cfg(feature = "ui")]
pub fn answer_location(use_named: bool) -> Result<(), String> {
    let mut cfg = load();
    match crate::windowid::pinned_wsl() {
        _ if use_named => crate::windowid::pin_wsl(cfg.wsl),
        Pinned::Yes(p) => {
            cfg.wsl = p;
            save(&cfg)
        }
        Pinned::No | Pinned::Unknown => Ok(()),
    }
}

/// The window's first start (neither its key nor its place record exists, and no window had them before): what
/// `client.json` says now is what it agrees to, unless the engine there already trusts a window (REVIEW-2 M4: the
/// files were deleted, not never made), in which case it is not a first start: the window asks where, and that
/// engine's other pin shows Take back. A record that can't be read, or is gone while the key is there, is not
/// replaced: the window asks.
#[cfg(feature = "ui")]
pub fn pin_location_if_unset() {
    if cfg!(windows) && crate::windowid::pinned_wsl() == Pinned::No {
        let named = load().wsl;
        let id = match &named {
            Some(t) => wsl_engine_id(t),
            None => crate::windowid::engine_id(&crate::platform::data_dir()),
        };
        // Only a signed, fresh "no window pinned" leaves this a first start (REVIEW-2 N4): an engine that says it
        // trusts a window, or whose answer can't be confirmed (an older engine), means the window asks. The key is
        // the one a hello on the answer's port proves, never the one inside the answer (REVIEW-3 T3).
        if id.is_ok_and(|id| !matches!(crate::client::proven_state(&id), Some((false, _)))) {
            crate::windowid::not_a_first_start();
            return;
        }
        let _ = crate::windowid::pin_wsl(named);
    }
}

/// Windows user folders seen from an engine inside WSL (`/mnt/c/Users/<u>`, the ones with an AppData). Empty
/// elsewhere. Only lists one folder: nothing under the homes is read here.
pub fn windows_homes_from_wsl() -> Vec<PathBuf> {
    if !crate::platform::in_wsl() {
        return vec![];
    }
    let users = PathBuf::from("/mnt/c/Users");
    let Ok(rd) = std::fs::read_dir(&users) else { return vec![] };
    rd.flatten()
        .filter(|e| !matches!(e.file_name().to_string_lossy().as_ref(), "Public" | "Default" | "Default User" | "All Users" | "defaultuser0"))
        .map(|e| e.path())
        .filter(|p| p.join("AppData").is_dir())
        .collect()
}

/// Forge on Windows, seen from inside WSL: where its `client.json` says the engine runs. One computer has one engine:
/// the Windows side's choice decides, so the WSL side never starts a second engine or drifts to another port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WinHome {
    /// Not in WSL, a sandbox (`FORGE_HOME`), or no Forge on Windows: this side decides alone.
    Unknown,
    /// The engine runs in this distro, on this port (None: the usual one).
    Here(Option<u16>),
    /// The engine runs on Windows itself.
    Windows(Option<u16>),
    /// The engine runs in another WSL distro.
    Other(String),
}

impl WinHome {
    /// The port the Windows side uses, when the engine is reached on it.
    pub fn port(&self) -> Option<Option<u16>> {
        match self {
            WinHome::Here(p) | WinHome::Windows(p) => Some(*p),
            _ => None,
        }
    }

    /// Why no engine may start here (None: it may).
    pub fn refusal(&self, this: &str) -> Option<String> {
        match self {
            WinHome::Windows(_) => Some(format!(
                "Forge on this computer runs its engine on Windows, not in WSL ({this}), so none starts here. Open Forge on Windows, or make this distro its home: run `forge.exe wsl use {this}` on Windows."
            )),
            WinHome::Other(d) => Some(format!(
                "Forge on this computer runs its engine in the WSL distro {d}, not in {this}, so none starts here. Use Forge from {d}, or run `forge.exe wsl use {this}` on Windows."
            )),
            _ => None,
        }
    }
}

/// Pure: the Windows side's choice for distro `this`, from the `client.json` files found (one per Windows user with
/// Forge). A file naming this distro wins over the others.
pub fn win_home_from(this: &str, cfgs: &[LocalConfig]) -> WinHome {
    if let Some(c) = cfgs.iter().find(|c| c.wsl.as_ref().is_some_and(|t| t.distro.eq_ignore_ascii_case(this))) {
        return WinHome::Here(c.port);
    }
    match cfgs.first() {
        None => WinHome::Unknown,
        Some(c) => match &c.wsl {
            Some(t) => WinHome::Other(t.distro.clone()),
            None => WinHome::Windows(c.port),
        },
    }
}

/// The Windows side's choice, read from `/mnt/c/Users/<u>/AppData/Roaming/Forge/client.json`. `Unknown` outside WSL
/// and in a sandbox (`FORGE_HOME` set).
pub fn windows_home() -> WinHome {
    if !crate::platform::in_wsl() || std::env::var_os("FORGE_HOME").is_some() {
        return WinHome::Unknown;
    }
    let this = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
    let cfgs: Vec<LocalConfig> = windows_homes_from_wsl()
        .iter()
        .filter_map(|h| std::fs::read(h.join("AppData/Roaming/Forge/client.json")).ok())
        .filter_map(|b| serde_json::from_slice(&b).ok())
        .collect();
    win_home_from(&this, &cfgs)
}

/// Why no engine may start on this side of the computer (None: it may). Only ever Some inside WSL.
pub fn engine_refusal() -> Option<String> {
    windows_home().refusal(&std::env::var("WSL_DISTRO_NAME").unwrap_or_default())
}

// WSL ------------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Distro {
    pub name: String,
    pub default: bool,
    pub running: bool,
    pub version: u8,
}

/// `wsl.exe` writes UTF-16LE (with or without a BOM) when its output is a pipe; older builds and some locales write
/// UTF-8. Accept both.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn decode(bytes: &[u8]) -> String {
    let looks_utf16 = bytes.len() >= 2 && (bytes.starts_with(&[0xFF, 0xFE]) || bytes.iter().skip(1).step_by(2).take(32).filter(|b| **b == 0).count() > 4);
    if looks_utf16 {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        String::from_utf16_lossy(&units).trim_start_matches('\u{feff}').to_string()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Parses `wsl.exe -l -v`:
/// ```text
///   NAME            STATE           VERSION
/// * Ubuntu          Running         2
///   docker-desktop  Stopped         2
/// ```
/// Docker Desktop's own distros are left out: nobody keeps projects there.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_list(text: &str) -> Vec<Distro> {
    let mut out = vec![];
    for line in text.lines().skip(1) {
        let line = line.trim_end_matches('\0').trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let default = line.trim_start().starts_with('*');
        let cols: Vec<&str> = line.trim_start().trim_start_matches('*').split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let version = cols[cols.len() - 1].parse().unwrap_or(2);
        let state = cols[cols.len() - 2];
        let name = cols[..cols.len() - 2].join(" ");
        // Docker Desktop's distros and WSL's own helper (fsck-helper) aren't places anyone keeps projects.
        if name.starts_with("docker-desktop") || name == "fsck-helper" {
            continue;
        }
        out.push(Distro { name, default, running: state.eq_ignore_ascii_case("running"), version });
    }
    out.sort_by_key(|d| !d.default);
    out
}

/// What `probe` found inside a distro.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Probe {
    pub arch: String,
    pub forge: Option<String>,
    pub version: Option<String>,
}

/// Output of the probe script: arch, the forge path (or empty), `forge --version` (or empty). Only a native Linux
/// Forge counts (`forge 3.x.y (linux)`): another `forge` on PATH (Forge v2's script, an unrelated tool) is skipped.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn parse_probe(text: &str) -> Probe {
    let mut l = text.lines().map(str::trim);
    let arch = l.next().unwrap_or("").to_string();
    let forge = l.next().filter(|s| !s.is_empty()).map(String::from);
    let version = l.next().and_then(|v| v.split_whitespace().nth(1)).map(String::from);
    Probe { arch, forge, version }
}

#[cfg_attr(not(windows), allow(dead_code))]
const PROBE: &str = r#"uname -m
for f in "$HOME/.local/share/forge/bin/forge" "$(command -v forge 2>/dev/null)" "$HOME/.local/bin/forge" "$HOME/.cargo/bin/forge"; do
  case "$f" in ""|/mnt/*) continue;; esac
  [ -x "$f" ] || continue
  v=$("$f" --version 2>/dev/null | head -n 1)
  case "$v" in "forge "*"(linux)"*) echo "$f"; echo "$v"; exit 0;; esac
done
echo
true"#;

/// A Linux build of Forge shipped next to `forge.exe`, for installing into a distro.
pub fn bundled_linux(arch: &str) -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    [format!("forge-linux-{arch}"), "forge-linux".to_string()].into_iter().map(|n| dir.join(n)).find(|p| p.is_file())
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::io::{Read, Write};
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn wsl() -> Command {
        let mut c = Command::new("wsl.exe");
        c.creation_flags(CREATE_NO_WINDOW);
        c
    }

    /// Runs to completion (or `timeout`), returns (success, stdout bytes, stderr text).
    fn run(mut c: Command, input: Option<&[u8]>, timeout: Duration) -> Result<(bool, Vec<u8>, String), String> {
        c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = c.spawn().map_err(|e| format!("wsl.exe: {e}"))?;
        if let (Some(bytes), Some(mut w)) = (input, child.stdin.take()) {
            w.write_all(bytes).map_err(|e| format!("copying into WSL: {e}"))?;
        }
        let mut out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        let t1 = std::thread::spawn(move || {
            let mut b = vec![];
            let _ = out.read_to_end(&mut b);
            b
        });
        let t2 = std::thread::spawn(move || {
            let mut b = vec![];
            let _ = err.read_to_end(&mut b);
            b
        });
        let end = Instant::now() + timeout;
        let status = loop {
            if let Ok(Some(s)) = child.try_wait() {
                break s;
            }
            if Instant::now() > end {
                let _ = child.kill();
                return Err("WSL did not answer in time".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        let out = t1.join().unwrap_or_default();
        let err = decode(&t2.join().unwrap_or_default());
        Ok((status.success(), out, err.trim().to_string()))
    }

    pub fn available() -> bool {
        crate::platform::which("wsl.exe").is_some()
    }

    pub fn distros() -> Result<Vec<Distro>, String> {
        let mut c = wsl();
        c.args(["-l", "-v"]);
        let (ok, out, err) = run(c, None, Duration::from_secs(20))?;
        let text = decode(&out);
        if !ok {
            return Err(if err.is_empty() { text.trim().to_string() } else { err });
        }
        Ok(parse_list(&text))
    }

    pub fn probe(distro: &str) -> Result<Probe, String> {
        let mut c = wsl();
        c.args(["-d", distro, "--exec", "/bin/sh", "-lc", PROBE]);
        let (ok, out, err) = run(c, None, Duration::from_secs(60))?;
        if !ok {
            return Err(if err.is_empty() { format!("could not start {distro}") } else { err });
        }
        Ok(parse_probe(&decode(&out)))
    }

    /// Copies a Linux build into `~/.local/share/forge/bin/forge` inside the distro; returns that path.
    pub fn install(distro: &str, from: &std::path::Path) -> Result<String, String> {
        let bytes = std::fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?;
        let mut c = wsl();
        // Forge's own folder, never ~/.local/bin: a `forge` already there (Forge v2, another tool) stays untouched.
        let script = r#"set -e; d="$HOME/.local/share/forge/bin"; mkdir -p "$d"; cat > "$d/forge.tmp"; chmod +x "$d/forge.tmp"; mv -f "$d/forge.tmp" "$d/forge"; echo "$d/forge""#;
        c.args(["-d", distro, "--exec", "/bin/sh", "-c", script]);
        let (ok, out, err) = run(c, Some(&bytes), Duration::from_secs(120))?;
        if !ok {
            return Err(if err.is_empty() { "copy failed".into() } else { err });
        }
        Ok(decode(&out).trim().to_string())
    }

    /// Starts `forge daemon` inside the distro, detached. A login shell gives it the same PATH as a terminal there
    /// (mise, nvm, cargo), and SHELL is set so the engine runs dev commands in the user's own shell. `announce` (the
    /// window): its stdin and stdout are pipes through `wsl.exe`: the window hands it a one-time enrol secret
    /// (`--enrol-stdin`) and the identity line arrives on the receiver, as for an engine on this computer.
    pub fn spawn_daemon(t: &WslTarget, port: u16, announce: bool) -> Result<Option<std::sync::mpsc::Receiver<crate::windowid::Announced>>, String> {
        let mut c = wsl();
        // FORGE_WSL_HOME (a Linux path) gives the Linux engine its own data folder; FORGE_HOME is the Windows one.
        let script = r#"[ -n "$SHELL" ] || SHELL=$(getent passwd "$(id -un)" | cut -d: -f7); export SHELL; [ -n "$FORGE_WSL_HOME" ] && export FORGE_HOME="$FORGE_WSL_HOME"; exec "$0" daemon --port "$1" ${2:+"$2"}"#;
        c.args(["-d", &t.distro, "--cd", "~", "--exec", "/bin/sh", "-lc", script, &t.forge, &port.to_string(), if announce { "--enrol-stdin" } else { "" }]);
        let pass: Vec<&str> = ["FORGE_TOKEN", "FORGE_WSL_HOME"].into_iter().filter(|k| std::env::var_os(k).is_some()).collect();
        if !pass.is_empty() {
            let prev = std::env::var("WSLENV").unwrap_or_default();
            let extra = pass.join(":");
            c.env("WSLENV", if prev.is_empty() { extra } else { format!("{prev}:{extra}") });
        }
        c.stdin(if announce { Stdio::piped() } else { Stdio::null() }).stdout(if announce { Stdio::piped() } else { Stdio::null() }).stderr(Stdio::null());
        crate::client::keep_std_handles();
        // Never DETACHED_PROCESS here: it overrides CREATE_NO_WINDOW, and wsl.exe, a console program left without a
        // console, opens a visible terminal that stays until someone closes it.
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        c.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
        let mut child = c.spawn().map_err(|e| format!("could not start Forge in {}: {e}", t.distro))?;
        Ok(crate::client::hand_over(&mut child))
    }

    /// Runs a program in a distro (None: the default one) without the person's shell in between: (exit ok, stdout).
    pub fn exec(distro: Option<&str>, args: &[&str], timeout: Duration) -> Result<(bool, String), String> {
        let mut c = wsl();
        if let Some(d) = distro {
            c.args(["-d", d]);
        }
        c.arg("--exec").args(args);
        let (ok, out, err) = run(c, None, timeout)?;
        let out = decode(&out);
        if !ok && out.trim().is_empty() && !err.is_empty() {
            return Err(err);
        }
        Ok((ok, out))
    }

    /// Runs the distro's Forge (`t.forge`, no login shell in between) with `args`, its data folder as the engine's.
    pub fn forge(t: &WslTarget, args: &[&str], timeout: Duration) -> Result<(bool, String, String), String> {
        let mut c = wsl();
        let script = r#"[ -n "$FORGE_WSL_HOME" ] && export FORGE_HOME="$FORGE_WSL_HOME"; exec "$0" "$@""#;
        c.args(["-d", &t.distro, "--exec", "/bin/sh", "-c", script, &t.forge]).args(args);
        if std::env::var_os("FORGE_WSL_HOME").is_some() {
            let prev = std::env::var("WSLENV").unwrap_or_default();
            c.env("WSLENV", if prev.is_empty() { "FORGE_WSL_HOME".to_string() } else { format!("{prev}:FORGE_WSL_HOME") });
        }
        let (ok, out, err) = run(c, None, timeout)?;
        Ok((ok, decode(&out), err))
    }

    /// The WSL engine's identity, from `forge engine-id` there (it checks the lock holder answers).
    pub fn engine_id(t: &WslTarget) -> Result<crate::windowid::EngineId, String> {
        let (ok, out, err) = forge(t, &["engine-id"], Duration::from_secs(30))?;
        if !ok {
            return Err(if err.is_empty() { format!("`forge engine-id` failed in {}", t.distro) } else { err });
        }
        out.lines().rev().find_map(|l| serde_json::from_str(l.trim()).ok()).ok_or_else(|| "the engine's identity didn't parse".into())
    }

    /// `forge window reset --stop` in the distro (the window's Take back).
    pub fn window_reset(t: &WslTarget) -> Result<(), String> {
        let (ok, _, err) = forge(t, &["window", "reset", "--stop"], Duration::from_secs(60))?;
        if ok { Ok(()) } else { Err(if err.is_empty() { "forge window reset failed".into() } else { err }) }
    }

    /// `forge shutdown` in the distro (the CLI's fallback when the engine refuses it over the API).
    pub fn shutdown(t: &WslTarget) -> Result<(), String> {
        let (ok, _, err) = forge(t, &["shutdown"], Duration::from_secs(60))?;
        if ok { Ok(()) } else { Err(if err.is_empty() { "forge shutdown failed".into() } else { err }) }
    }

    /// A small file from the WSL engine's data folder (`relay.key`), names from Forge only.
    pub fn data_file(t: &WslTarget, name: &str) -> Option<String> {
        if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.') {
            return None;
        }
        let mut c = wsl();
        let script = r#"d="${FORGE_WSL_HOME:-${XDG_DATA_HOME:-$HOME/.local/share}/forge}"; cat "$d/$1""#;
        c.args(["-d", &t.distro, "--exec", "/bin/sh", "-lc", script, "sh", name]);
        if std::env::var_os("FORGE_WSL_HOME").is_some() {
            let prev = std::env::var("WSLENV").unwrap_or_default();
            c.env("WSLENV", if prev.is_empty() { "FORGE_WSL_HOME".to_string() } else { format!("{prev}:FORGE_WSL_HOME") });
        }
        let (ok, out, _) = run(c, None, Duration::from_secs(20)).ok()?;
        let k = decode(&out).trim().to_string();
        (ok && !k.is_empty()).then_some(k)
    }
}

#[cfg(not(windows))]
mod win {
    use super::*;
    const NO: &str = "WSL is only on Windows";
    pub fn available() -> bool {
        false
    }
    pub fn distros() -> Result<Vec<Distro>, String> {
        Err(NO.into())
    }
    pub fn probe(_: &str) -> Result<Probe, String> {
        Err(NO.into())
    }
    pub fn install(_: &str, _: &std::path::Path) -> Result<String, String> {
        Err(NO.into())
    }
    pub fn spawn_daemon(_: &WslTarget, _: u16, _: bool) -> Result<Option<std::sync::mpsc::Receiver<crate::windowid::Announced>>, String> {
        Err(NO.into())
    }
    pub fn data_file(_: &WslTarget, _: &str) -> Option<String> {
        None
    }
    pub fn exec(_: Option<&str>, _: &[&str], _: std::time::Duration) -> Result<(bool, String), String> {
        Err(NO.into())
    }
    pub fn engine_id(_: &WslTarget) -> Result<crate::windowid::EngineId, String> {
        Err(NO.into())
    }
    pub fn window_reset(_: &WslTarget) -> Result<(), String> {
        Err(NO.into())
    }
    pub fn shutdown(_: &WslTarget) -> Result<(), String> {
        Err(NO.into())
    }
}

#[allow(unused_imports)] // the headless build has no window to ask with
pub use win::{
    available as wsl_available, data_file as wsl_data_file, distros, engine_id as wsl_engine_id, exec as wsl_exec, install, probe, shutdown as wsl_shutdown, spawn_daemon as spawn_wsl_daemon,
    window_reset as wsl_window_reset,
};

/// What `switch` is doing, for a progress list (the tour) or plain lines (the CLI).
pub enum Progress {
    /// A step starts.
    Begin(String),
    /// The step that began last went fine.
    Done,
    /// Something that is already true.
    Line(String),
    /// Worth knowing, not a step.
    Note(String),
}

/// Moves the engine to where the user chose (`Some(distro)`: WSL, `None`: this computer): finds Forge in the distro
/// (installing the Linux build shipped next to forge.exe when it isn't there), stops an engine running in the other
/// place, saves the choice, starts the engine there and checks it answers from the right OS.
pub fn switch(c: &crate::client::Client, port: u16, distro: Option<&str>, on: &mut dyn FnMut(Progress)) -> Result<(), String> {
    use std::time::{Duration, Instant};
    let mut target: Option<WslTarget> = None;
    if let Some(d) = distro {
        on(Progress::Begin(format!("Checking {d}")));
        let p = probe(d)?;
        on(Progress::Done);
        let forge = match p.forge {
            Some(f) => {
                on(Progress::Line(format!("Found Forge {} in {d}", p.version.clone().unwrap_or_default())));
                if let Some(v) = p.version.as_deref().filter(|v| *v != VER) {
                    on(Progress::Note(format!("Forge in {d} is {v}, this one is {}: update it there when you can", VER)));
                }
                f
            }
            None => {
                on(Progress::Begin(format!("Installing Forge into {d}")));
                let src = bundled_linux(&p.arch).ok_or_else(|| {
                    format!(
                        "There is no Linux build of Forge next to forge.exe. Install Forge inside {d} (build it there with `cargo install --path native`, or put the Linux build next to forge.exe as forge-linux), then try again."
                    )
                })?;
                let f = install(d, &src)?;
                on(Progress::Done);
                f
            }
        };
        target = Some(WslTarget { distro: d.to_string(), forge });
    }
    // Another program asking (the CLI): the choice is saved and the window asks the person before it is used.
    if cfg!(windows) && !c.is_window() && crate::windowid::pinned_wsl() != Pinned::Yes(target.clone()) && crate::windowid::pinned_wsl() != Pinned::No {
        let mut cfg = load();
        cfg.wsl = target;
        save(&cfg).map_err(|e| format!("could not save the choice: {e}"))?;
        on(Progress::Note("Saved. Open the Forge window to confirm the new place: it asks once.".into()));
        return Ok(());
    }
    let want = if target.is_some() { "linux" } else { crate::platform::OS };
    let os_now = || c.get("/api/settings").ok().and_then(|v| v["os"].as_str().map(String::from)).unwrap_or_default();
    if c.alive() {
        let os = os_now();
        if os != want {
            on(Progress::Begin(format!("Stopping the engine on {}", if os == "linux" { "WSL" } else { "this computer" })));
            let _ = c.send("POST", "/api/shutdown", &serde_json::json!({}));
            let end = Instant::now() + Duration::from_secs(20);
            while c.alive() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(150));
            }
            if c.alive() {
                return Err("The running engine did not stop. Stop it (Settings, or `forge shutdown`), then try again.".into());
            }
            on(Progress::Done);
            // WSL's port forwarding keeps the port for ~25 s after the engine inside exits (measured, mirrored mode).
            if !crate::platform::port_free(port) {
                on(Progress::Begin(format!("Waiting for WSL to let go of port {port}")));
                let end = Instant::now() + Duration::from_secs(60);
                while !crate::platform::port_free(port) {
                    if Instant::now() > end {
                        return Err(format!("Port {port} is still taken. Try again in a minute."));
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
                on(Progress::Done);
            }
        }
    }
    let mut cfg = load();
    cfg.wsl = target.clone();
    save(&cfg).map_err(|e| format!("could not save the choice: {e}"))?;
    if c.is_window() {
        crate::windowid::pin_wsl(target.clone())?;
    }
    on(Progress::Begin(match &target {
        Some(t) => format!("Starting Forge inside {}", t.distro),
        None => "Starting Forge on this computer".into(),
    }));
    c.ensure(port)?;
    let os = os_now();
    if os != want {
        return Err(format!("An engine on {os} answered instead. Stop it (`forge shutdown`), then try again."));
    }
    on(Progress::Done);
    on(Progress::Line(match &target {
        Some(t) => format!("Forge is running in {}", t.distro),
        None => "Forge is running on this computer".into(),
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(s: &str) -> Vec<u8> {
        let mut b = vec![0xFF, 0xFE];
        for u in s.encode_utf16() {
            b.extend_from_slice(&u.to_le_bytes());
        }
        b
    }

    #[test]
    fn wsl_follows_the_windows_side_choice() {
        let at = |d: Option<&str>, port: Option<u16>| LocalConfig { wsl: d.map(|d| WslTarget { distro: d.into(), forge: "forge".into() }), port, ..Default::default() };
        assert_eq!(win_home_from("Ubuntu", &[]), WinHome::Unknown);
        assert_eq!(win_home_from("Ubuntu", &[at(Some("ubuntu"), Some(7422))]), WinHome::Here(Some(7422)));
        assert_eq!(win_home_from("Ubuntu", &[at(None, None)]), WinHome::Windows(None));
        assert_eq!(win_home_from("Ubuntu", &[at(Some("Debian"), None)]), WinHome::Other("Debian".into()));
        // Another Windows user's file doesn't hide the one naming this distro.
        assert_eq!(win_home_from("Ubuntu", &[at(None, Some(7420)), at(Some("Ubuntu"), Some(7421))]), WinHome::Here(Some(7421)));
        assert!(WinHome::Here(None).refusal("Ubuntu").is_none() && WinHome::Unknown.refusal("Ubuntu").is_none());
        assert!(WinHome::Windows(None).refusal("Ubuntu").unwrap().contains("forge.exe wsl use Ubuntu"));
        assert!(WinHome::Other("Debian".into()).refusal("Ubuntu").unwrap().contains("Debian"));
        assert_eq!(WinHome::Other("Debian".into()).port(), None);
        assert_eq!(WinHome::Windows(Some(7425)).port(), Some(Some(7425)));
    }

    #[test]
    fn decodes_wsl_output_both_ways() {
        let s = "  NAME      STATE    VERSION\r\n* Ubuntu    Running  2\r\n";
        assert_eq!(decode(&utf16(s)), s);
        assert_eq!(decode(s.as_bytes()), s);
        // No BOM, still UTF-16.
        let raw: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(decode(&raw), s);
    }

    #[test]
    fn parses_distro_list() {
        let text = "  NAME                   STATE           VERSION\r\n* Ubuntu-24.04           Running         2\r\n  docker-desktop         Stopped         2\r\n  fsck-helper            Stopped         2\r\n  Debian                 Stopped         1\r\n  My Arch                Stopped         2\r\n";
        let d = parse_list(text);
        assert_eq!(d.len(), 3);
        assert_eq!(d[0], Distro { name: "Ubuntu-24.04".into(), default: true, running: true, version: 2 });
        assert_eq!(d[1].name, "Debian");
        assert_eq!(d[1].version, 1);
        assert_eq!(d[2].name, "My Arch");
        assert!(parse_list("").is_empty());
    }

    #[test]
    fn parses_probe() {
        assert_eq!(
            parse_probe("x86_64\n/home/a/.local/bin/forge\nforge 3.0.0 (linux)\n"),
            Probe { arch: "x86_64".into(), forge: Some("/home/a/.local/bin/forge".into()), version: Some("3.0.0".into()) }
        );
        assert_eq!(parse_probe("aarch64\n\n"), Probe { arch: "aarch64".into(), forge: None, version: None });
    }

    #[test]
    fn config_round_trip_and_defaults() {
        let c: LocalConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(c, LocalConfig::default());
        let c = LocalConfig { onboarded: true, wsl: Some(WslTarget { distro: "Ubuntu".into(), forge: "/home/a/.local/bin/forge".into() }), projects_view: None, ..Default::default() };
        let back: LocalConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
        assert!(!serde_json::to_string(&LocalConfig::default()).unwrap().contains("wsl"));
        // Older client.json files load; the new fields round-trip and stay out of the file until set.
        let old: LocalConfig = serde_json::from_str(r#"{"onboarded":true,"projectsView":1}"#).unwrap();
        assert!(!old.reduced_motion && old.recent.is_empty());
        let c = LocalConfig { reduced_motion: true, sidebar_more_open: true, recent: vec!["shop".into()], ..Default::default() };
        let text = serde_json::to_string(&c).unwrap();
        assert!(text.contains("reducedMotion") && text.contains("sidebarMoreOpen"));
        assert_eq!(serde_json::from_str::<LocalConfig>(&text).unwrap(), c);
        assert_eq!(serde_json::to_string(&LocalConfig::default()).unwrap(), "{\"onboarded\":false}");
    }

    #[test]
    fn a_changed_location_keeps_the_pinned_one_until_the_person_answers() {
        let t = |d: &str, f: &str| Some(WslTarget { distro: d.into(), forge: f.into() });
        let ubuntu = t("Ubuntu", "/home/a/.local/share/forge/bin/forge");
        // Nothing pinned yet: the file counts.
        assert_eq!(pick(ubuntu.clone(), Pinned::No), (ubuntu.clone(), Location::Same));
        assert_eq!(pick(ubuntu.clone(), Pinned::Yes(ubuntu.clone())), (ubuntu.clone(), Location::Same));
        // Another distro, another engine path, or none at all: the pinned one is used, and the window asks.
        for named in [t("Evil", "/home/a/.local/share/forge/bin/forge"), t("Ubuntu", "/tmp/forge"), None] {
            let (use_now, loc) = pick(named.clone(), Pinned::Yes(ubuntu.clone()));
            assert_eq!(use_now, ubuntu, "{named:?}: the named binary is not started");
            assert_eq!(loc, Location::Changed { pinned: ubuntu.clone(), named });
        }
        // Pinned on this computer, the file names WSL.
        assert_eq!(pick(ubuntu.clone(), Pinned::Yes(None)).0, None);
        // The record can't be read: the window asks before it trusts the named engine.
        assert_eq!(pick(ubuntu.clone(), Pinned::Unknown).1, Location::Unconfirmed { named: ubuntu.clone() });
        assert_eq!(location(), Location::Same, "off Windows nothing is pinned");
    }

}
