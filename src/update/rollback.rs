//! Going back by itself when a new Forge doesn't come up. An update replaces a program, and the new one may not start
//! at all, so everything here runs from the OLD version: on Linux and in WSL a copy of the old binary kept beside the
//! new one (for an AppImage, a copy of the old .AppImage), on macOS the binary inside the kept `Forge.previous.app`, on
//! Windows a copy of the old forge.exe the update script runs. It watches for the new version to answer as the
//! engine (a hello proven against `forge engine-id`, not a bare health answer) and keep answering for a minute. If that doesn't happen it puts the old one back, leaves a note for the
//! old engine (`.rollback.json`), and the old engine remembers the version as bad: never installed, never passed on.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The new version is fine.
pub const EXIT_HEALTHY: i32 = 10;
/// The new version failed and this computer should go back. Anything else (an old forge.exe that doesn't know
/// `__update-watch` exits 2) is no verdict at all, and the update script leaves things alone.
pub const EXIT_BAD: i32 = 20;

/// The new version must keep answering this long.
const STABLE_SECS: u64 = 60;
/// From the watcher's start: the installer and a booting WSL distro have already had their time before it runs.
const FIRST_ANSWER_SECS: u64 = 150;
/// The window starts after the engine and may wait on WSL's port for 45 s.
const WINDOW_SECS: u64 = 180;
/// A health check that times out now and then isn't a crash; this many in a row is.
const MISSES: u32 = 5;

pub const MARK_NAME: &str = ".rollback.json";
#[cfg_attr(not(unix), allow(dead_code))]
const PREVIOUS_SUFFIX: &str = "previous";
/// Set by the update script for the new window: where to say it opened.
const WINDOW_MARK_ENV: &str = "FORGE_UPDATE_WINDOW_MARK";

// deciding ------------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Probe {
    /// The engine on the port answered with this version.
    Up(String),
    Down,
    /// The engine this watcher started has exited (Linux only; elsewhere something else starts it).
    Exited { clean: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Why {
    NeverAnswered,
    WrongVersion(String),
    Crashed,
    NoWindow,
}

impl Why {
    /// Reads after "Forge 3.1.0 …, so this computer went back to 3.0.1".
    pub(crate) fn text(&self) -> String {
        match self {
            Why::NeverAnswered => "didn't start".into(),
            Why::WrongVersion(v) => format!("didn't start (Forge {v} answered instead)"),
            Why::Crashed => "stopped working right after it started".into(),
            Why::NoWindow => "didn't open its window".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Verdict {
    Wait,
    Healthy,
    Bad(Why),
}

/// The decision, separate from the clock and the network. `now` counts seconds from the start of the watch.
#[derive(Debug)]
pub(crate) struct Watch {
    pub want: String,
    pub first_answer: u64,
    pub stable: u64,
    /// When the new window must have said it opened. None: no window was open before the update.
    pub window_by: Option<u64>,
    up_since: Option<u64>,
    misses: u32,
    other: Option<String>,
}

impl Watch {
    pub(crate) fn new(want: &str, first_answer: u64, stable: u64, window_by: Option<u64>) -> Self {
        Watch { want: want.to_string(), first_answer, stable, window_by, up_since: None, misses: 0, other: None }
    }

    pub(crate) fn step(&mut self, now: u64, p: &Probe, window_ok: bool) -> Verdict {
        if let Some(by) = self.window_by
            && !window_ok
            && now >= by
        {
            return Verdict::Bad(Why::NoWindow);
        }
        match p {
            // Someone stopped it on purpose after it had come up: that's not a failed update.
            Probe::Exited { clean: true } if self.up_since.is_some() => Verdict::Healthy,
            Probe::Exited { .. } => Verdict::Bad(if self.up_since.is_some() { Why::Crashed } else { Why::NeverAnswered }),
            Probe::Up(v) if *v == self.want => {
                self.misses = 0;
                let since = *self.up_since.get_or_insert(now);
                if now.saturating_sub(since) < self.stable || (self.window_by.is_some() && !window_ok) { Verdict::Wait } else { Verdict::Healthy }
            }
            other => {
                if let Probe::Up(v) = other {
                    self.other = Some(v.clone());
                }
                if self.up_since.is_some() {
                    self.misses += 1;
                    return if self.misses >= MISSES { Verdict::Bad(Why::Crashed) } else { Verdict::Wait };
                }
                if now < self.first_answer {
                    return Verdict::Wait;
                }
                Verdict::Bad(match self.other.clone() {
                    Some(v) => Why::WrongVersion(v),
                    None => Why::NeverAnswered,
                })
            }
        }
    }
}

// the list of bad versions --------------------------------------------------------------------------------------------

pub(crate) fn is_bad(list: &Value, version: &str) -> bool {
    list.as_array().is_some_and(|a| a.iter().any(|x| x["version"] == version))
}

pub(crate) fn add_bad(list: &Value, entry: Value) -> Value {
    let mut a: Vec<Value> = list.as_array().cloned().unwrap_or_default();
    a.retain(|x| x["version"] != entry["version"]);
    a.push(entry);
    Value::Array(a)
}

/// None clears them all.
pub(crate) fn remove_bad(list: &Value, version: Option<&str>) -> Value {
    let mut a: Vec<Value> = list.as_array().cloned().unwrap_or_default();
    a.retain(|x| version.is_some_and(|v| x["version"] != v));
    Value::Array(a)
}

/// Which release folders to delete: everything but the newest and the one this computer runs (its installer is the way
/// back on Windows). A release the person went back from is not "the one it runs", so it goes.
pub(crate) fn to_prune(names: &[String], newest: &str, running: &str) -> Vec<String> {
    names.iter().filter(|n| !n.starts_with('.') && *n != newest && *n != running).cloned().collect()
}

// the update script on Windows ----------------------------------------------------------------------------------------

pub(crate) struct WslRestore<'a> {
    pub distro: &'a str,
    pub previous: &'a str,
    pub exe: &'a str,
    pub mark: &'a str,
    pub mark_from: &'a str,
}

pub(crate) struct Scripted<'a> {
    pub setup: &'a str,
    pub forge: &'a str,
    pub window: bool,
    pub wait_secs: u32,
    /// The copy of the OLD forge.exe that watches.
    pub watch: &'a str,
    pub port: u16,
    pub want: &'a str,
    pub from: &'a str,
    pub mark: &'a str,
    pub window_mark: &'a str,
    pub previous_setup: Option<&'a str>,
    pub wsl: Option<WslRestore<'a>>,
}

fn q(p: &str) -> String {
    format!("\"{}\"", p.replace('%', "%%"))
}

const SILENT: &str = "/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /NOCANCEL";

/// Install, bring Forge up, let the old forge.exe judge it, and on a bad verdict reinstall what was there.
pub(crate) fn watched_script(s: &Scripted) -> String {
    let mut l = vec!["@echo off".to_string(), format!("{} {SILENT}", q(s.setup))];
    let wait = |l: &mut Vec<String>| {
        if s.wait_secs > 0 {
            l.push(format!("ping -n {} 127.0.0.1 >nul", s.wait_secs + 1));
        }
    };
    wait(&mut l);
    l.push(format!("{} background", q(s.forge)));
    let mut watch = format!("{} __update-watch --port {} --want {} --from {} --mark {}", q(s.watch), s.port, s.want, s.from, q(s.mark));
    if s.window {
        l.push(format!("set \"{WINDOW_MARK_ENV}={}\"", s.window_mark.replace('%', "%%")));
        l.push(format!("start \"\" {}", q(s.forge)));
        l.push(format!("set \"{WINDOW_MARK_ENV}=\""));
        watch += &format!(" --window-mark {}", q(s.window_mark));
    }
    l.push(watch);
    l.push(format!("if not \"%errorlevel%\"==\"{EXIT_BAD}\" goto done"));
    l.push("taskkill /F /IM forge.exe >nul 2>&1".to_string());
    if let Some(w) = &s.wsl {
        l.push(format!("wsl.exe -d {} --exec {} __update-restore --exe {} --previous {} --mark {} --mark-from {}", q(w.distro), q(w.previous), q(w.exe), q(w.previous), q(w.mark), q(w.mark_from)));
    }
    if let Some(p) = s.previous_setup {
        l.push(format!("{} {SILENT}", q(p)));
    }
    wait(&mut l);
    l.push(format!("{} background", q(s.forge)));
    if s.window {
        l.push(format!("start \"\" {}", q(s.forge)));
    }
    l.push(":done".to_string());
    l.join("\r\n") + "\r\n"
}

// the watcher ---------------------------------------------------------------------------------------------------------

#[derive(Default, Debug, Clone)]
pub(crate) struct Params {
    pub port: u16,
    pub want: String,
    pub from: String,
    pub mark: PathBuf,
    pub window_mark: Option<PathBuf>,
    /// Set on Linux, macOS and in a plain WSL install: this watcher starts the new engine and restores the old one
    /// itself. `exe` is what starts it (a binary, an .AppImage, or the binary inside the bundle).
    pub exe: Option<PathBuf>,
    /// The kept old file, or with `bundle` the kept old `Forge.previous.app`.
    pub previous: Option<PathBuf>,
    /// macOS: the `Forge.app` that goes back whole.
    pub bundle: Option<PathBuf>,
    pub old_pid: Option<i32>,
    pub daemon_args: Vec<String>,
    pub first_answer: u64,
    pub stable: u64,
    pub window_by: u64,
}

pub(crate) fn parse(args: &[&str]) -> Params {
    let mut p = Params { first_answer: FIRST_ANSWER_SECS, stable: STABLE_SECS, window_by: WINDOW_SECS, ..Default::default() };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--port" => p.port = it.next().and_then(|x| x.parse().ok()).unwrap_or(0),
            "--want" => p.want = it.next().unwrap_or(&"").to_string(),
            "--from" => p.from = it.next().unwrap_or(&"").to_string(),
            "--mark" => p.mark = PathBuf::from(it.next().unwrap_or(&"")),
            "--window-mark" => p.window_mark = it.next().map(PathBuf::from),
            "--exe" => p.exe = it.next().map(PathBuf::from),
            "--previous" => p.previous = it.next().map(PathBuf::from),
            "--bundle" => p.bundle = it.next().map(PathBuf::from),
            "--old-pid" => p.old_pid = it.next().and_then(|x| x.parse().ok()),
            "--" => {
                p.daemon_args = it.by_ref().map(|x| x.to_string()).collect();
                break;
            }
            _ => {}
        }
    }
    p
}

/// R21: the engine on the port counts as up only when it proves it is the engine of this data folder: a hello on the
/// port, checked against the identity `forge engine-id` reads over the channel only that engine holds (its local
/// socket or pipe, through `wsl.exe` when it runs inside WSL). Any other answer, a health one included, is `Down`.
/// `known`: the identity read last (read again when the run changed, as after a restart).
fn proven(port: u16, known: &mut Option<crate::windowid::EngineId>) -> Probe {
    proven_with(port, known, &mut engine_identity)
}

fn proven_with(port: u16, known: &mut Option<crate::windowid::EngineId>, identity: &mut dyn FnMut() -> Result<crate::windowid::EngineId, String>) -> Probe {
    let quick: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_millis(1500))).build().into();
    for _ in 0..2 {
        if known.is_none() {
            *known = identity().ok();
        }
        let Some(id) = known.clone() else { return Probe::Down };
        let ask = crate::windowid::HelloAsk::new();
        let Some(v) = quick.post(format!("http://127.0.0.1:{port}/api/window/hello")).send_json(ask.body()).ok().and_then(|mut r| r.body_mut().read_json::<Value>().ok()) else {
            return Probe::Down;
        };
        if ask.check(&id, &v).is_ok() {
            return v["version"].as_str().map(|x| Probe::Up(x.to_string())).unwrap_or(Probe::Down);
        }
        // Another run (the engine restarted since) or something else answering: read the identity again, once.
        *known = None;
    }
    Probe::Down
}

/// Who the engine of this computer's data folder is, from a channel only it holds (as the window learns it).
fn engine_identity() -> Result<crate::windowid::EngineId, String> {
    match crate::runtime::wsl_target() {
        Some(t) => crate::runtime::wsl_engine_id(&t),
        None => crate::windowid::engine_id(&crate::platform::data_dir()),
    }
}

fn write_mark(p: &Params, why: &Why) {
    let note = json!({"version": p.want, "from": p.from, "why": why.text(), "at": crate::store::now()});
    if let Some(d) = p.mark.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    write_private(&p.mark, note.to_string().as_bytes());
}

/// A file only its owner can read or write: a new 0600 file renamed into place (L11), so a link at `path` is
/// replaced, never followed, and an existing file's looser mode is not kept.
fn write_private(path: &Path, bytes: &[u8]) {
    let _ = crate::vault::write_private(path, bytes);
}

/// The mark the watcher left, read only when it could have been written by this user alone: a regular file (never a
/// link) owned by us that nobody else can write.
pub(crate) fn read_mark(path: &Path) -> Option<Vec<u8>> {
    let m = std::fs::symlink_metadata(path).ok()?;
    if !m.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o022 != 0 {
            return None;
        }
    }
    if m.len() > 4096 {
        return None;
    }
    std::fs::read(path).ok()
}

/// What a mark may say: a version number (and, when `tried` is given, only the one this engine tried), where it came
/// from if that is a version number too, and a short reason. Anything else is dropped.
pub(crate) fn clean_note(bytes: &[u8], tried: Option<&str>) -> Option<Value> {
    let note: Value = serde_json::from_slice(bytes).ok()?;
    let v = note["version"].as_str()?;
    if super::manifest::parse_version(v).is_none() || !super::manifest::safe_name(v) {
        return None;
    }
    if tried.is_some_and(|t| t != v) {
        return None;
    }
    let from = note["from"].as_str().filter(|f| super::manifest::parse_version(f).is_some()).unwrap_or("the earlier version");
    let why: String = note["why"].as_str().unwrap_or("didn't start").chars().filter(|c| !c.is_control()).take(120).collect();
    Some(json!({"version": v, "from": from, "why": why, "at": note["at"].as_u64().unwrap_or(0)}))
}

/// Runs the watch to a verdict. `probe` is the health check; the Linux path starts the new engine and restores by itself.
pub(crate) fn run_watch(p: &Params, probe: &mut dyn FnMut() -> Probe, tick: Duration) -> i32 {
    if let Some(pid) = p.old_pid {
        wait_gone(pid);
    }
    let mut child = match &p.exe {
        Some(exe) => spawn_daemon(exe, &p.daemon_args).ok(),
        None => None,
    };
    let mut watch = Watch::new(&p.want, p.first_answer, p.stable, p.window_mark.is_some().then_some(p.window_by));
    let began = Instant::now();
    loop {
        let exited = child.as_mut().and_then(|c| c.try_wait().ok().flatten());
        let probed = match exited {
            Some(s) => Probe::Exited { clean: s.success() },
            None => probe(),
        };
        let window_ok = p.window_mark.as_ref().is_some_and(|f| f.is_file());
        match watch.step(began.elapsed().as_secs(), &probed, window_ok) {
            Verdict::Wait => std::thread::sleep(tick),
            Verdict::Healthy => {
                if let Some(f) = &p.window_mark {
                    let _ = std::fs::remove_file(f);
                }
                return EXIT_HEALTHY;
            }
            Verdict::Bad(why) => {
                write_mark(p, &why);
                if let (Some(exe), Some(prev)) = (&p.exe, &p.previous) {
                    stop_engines_at(exe);
                    if go_back(p, exe, prev).is_ok() {
                        let _ = spawn_daemon(exe, &p.daemon_args);
                    }
                }
                return EXIT_BAD;
            }
        }
    }
}

/// `forge __update-watch`.
pub fn cli_watch(args: &[&str]) -> i32 {
    let p = parse(args);
    if p.port == 0 || p.want.is_empty() {
        return 2;
    }
    let mut known = None;
    run_watch(&p, &mut || proven(p.port, &mut known), Duration::from_secs(1))
}

/// `forge __update-restore`, run inside WSL by the update script on Windows: back to the old binary, and the note for
/// the old engine moves from the Windows side to where that engine looks.
pub fn cli_restore(args: &[&str]) -> i32 {
    let p = parse(args);
    let (Some(exe), Some(prev)) = (p.exe.clone(), p.previous.clone()) else { return 2 };
    stop_engines_at(&exe);
    let mark_from = args.iter().position(|a| *a == "--mark-from").and_then(|i| args.get(i + 1));
    if let Some(from) = mark_from {
        if let Some(d) = p.mark.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        // Only a well-formed note crosses over, rewritten owner-only; the engine checks the version again.
        if let Some(note) = std::fs::read(from).ok().filter(|b| b.len() <= 4096).and_then(|b| clean_note(&b, None)) {
            write_private(&p.mark, note.to_string().as_bytes());
        }
        let _ = std::fs::remove_file(from);
    }
    if restore(&exe, &prev).is_ok() { 0 } else { 1 }
}

/// Renames the kept old binary over the new one. Works while either is running.
pub(crate) fn restore(exe: &Path, prev: &Path) -> Result<(), String> {
    std::fs::rename(prev, exe).map_err(|x| x.to_string())
}

/// The old version back in place: the whole bundle on macOS, the one file elsewhere.
fn go_back(p: &Params, exe: &Path, prev: &Path) -> Result<(), String> {
    match &p.bundle {
        Some(b) => super::bundle::restore(b, prev),
        None => restore(exe, prev),
    }
}

/// Where the old binary is kept: beside the current one.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn previous_path(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(".");
    name.push(PREVIOUS_SUFFIX);
    exe.with_file_name(name)
}

fn wait_gone(pid: i32) {
    #[cfg(unix)]
    {
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end && unsafe { libc::kill(pid, 0) } == 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

#[cfg(unix)]
fn spawn_daemon(exe: &Path, args: &[String]) -> std::io::Result<std::process::Child> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut c = Command::new(exe);
    c.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            close_inherited();
            Ok(())
        });
    }
    c.spawn()
}

/// In a child between fork and exec: closes every descriptor the child would inherit (open, not close-on-exec, above
/// stderr). The AppImage runtime leaves two in each program it starts: a folder on its mount and the pipe that keeps
/// its mount alive while anything holds it. Passed on to the watcher and the restarted engine, they kept the previous
/// version's mount (and its .AppImage) alive for as long as the new engine ran: one stale mount per update, seen live.
/// Close-on-exec descriptors (the standard library's exec-error pipe) are left alone. Async-signal-safe.
#[cfg(unix)]
pub(crate) unsafe fn close_inherited() {
    for fd in 3..1024 {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
            unsafe { libc::close(fd) };
        }
    }
}

#[cfg(not(unix))]
fn spawn_daemon(_: &Path, _: &[String]) -> std::io::Result<std::process::Child> {
    Err(std::io::Error::other("not on this system"))
}

/// Stops the engines (never a window) running from `exe`, whoever started them: the new engine may be up but sick, and
/// a window can have started one too. Must run before `restore`, while the path still names the new program.
///
/// For an AppImage `exe` is the .AppImage, but its engines run from a temporary FUSE mount (`/tmp/.mount_*/usr/bin/
/// forge`) whose source is the AppImage's file name. The runtime serving that mount runs from the file itself, with the
/// engine's arguments, and is left alone: it unmounts and exits once the engine is gone.
#[cfg(target_os = "linux")]
fn stop_engines_at(exe: &Path) {
    let me = std::process::id() as i32;
    let name = exe.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mounts = appimage_mounts(&std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default(), &name);
    let runs_here = |p: &Path| if mounts.is_empty() { p == exe } else { mounts.iter().any(|m| p.starts_with(m)) };
    let pids: Vec<i32> = std::fs::read_dir("/proc")
        .map(|rd| {
            rd.flatten()
                .filter_map(|x| x.file_name().to_str().and_then(|n| n.parse::<i32>().ok()))
                .filter(|pid| *pid != me)
                .filter(|pid| std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|p| runs_here(&p)))
                .filter(|pid| is_engine_cmdline(&std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();
    end_all(&pids);
}

/// Mount points of the FUSE mounts an AppImage runtime made for the file called `name`, from `/proc/self/mountinfo`
/// (`id parent dev root mountpoint opts ... - fuse.<name> <name> opts`; spaces are written `\040`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn appimage_mounts(mountinfo: &str, name: &str) -> Vec<PathBuf> {
    let unescape = |s: &str| s.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\");
    if name.is_empty() {
        return vec![];
    }
    mountinfo
        .lines()
        .filter_map(|l| {
            let (left, right) = l.split_once(" - ")?;
            let point = left.split(' ').nth(4)?;
            let mut r = right.split(' ');
            let (fstype, source) = (r.next()?, r.next()?);
            (fstype.starts_with("fuse") && unescape(source) == name).then(|| PathBuf::from(unescape(point)))
        })
        .collect()
}

/// macOS: the same from the process list (no /proc there). A bundle's binary is its own file, so the path is enough.
#[cfg(target_os = "macos")]
fn stop_engines_at(exe: &Path) {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let me = std::process::id();
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, ProcessRefreshKind::nothing().with_exe(UpdateKind::Always).with_cmd(UpdateKind::Always));
    let pids: Vec<i32> = sys
        .processes()
        .iter()
        .filter(|(pid, p)| pid.as_u32() != me && p.exe() == Some(exe))
        .filter(|(_, p)| {
            let raw: Vec<u8> = p.cmd().iter().flat_map(|a| a.as_encoded_bytes().iter().copied().chain([0u8])).collect();
            is_engine_cmdline(&raw)
        })
        .map(|(pid, _)| pid.as_u32() as i32)
        .collect();
    end_all(&pids);
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn stop_engines_at(_: &Path) {}

/// Asks, waits five seconds, then insists.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn end_all(pids: &[i32]) {
    for pid in pids {
        unsafe { libc::kill(*pid, libc::SIGTERM) };
    }
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end && pids.iter().any(|p| unsafe { libc::kill(*p, 0) } == 0) {
        std::thread::sleep(Duration::from_millis(100));
    }
    for pid in pids {
        unsafe { libc::kill(*pid, libc::SIGKILL) };
    }
}

#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
fn is_engine_cmdline(raw: &[u8]) -> bool {
    let mut parts = raw.split(|b| *b == 0);
    parts.next();
    matches!(parts.next(), Some(b"daemon" | b"__restart-after"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L11: the mark is written owner-only through a rename: a link planted at its path is replaced, not followed,
    /// and a file left with a looser mode is not kept so.
    #[cfg(unix)]
    #[test]
    fn the_mark_never_follows_a_link_and_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("forge-rb-mark-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        let victim = d.join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        let mark = d.join("mark");
        std::os::unix::fs::symlink(&victim, &mark).unwrap();
        write_private(&mark, b"{}");
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        assert!(read_mark(&mark).is_some(), "a real file of ours now");
        std::fs::set_permissions(&mark, std::fs::Permissions::from_mode(0o666)).unwrap();
        write_private(&mark, b"{\"n\":1}");
        assert_eq!(std::fs::metadata(&mark).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(d);
    }

    fn up(v: &str) -> Probe {
        Probe::Up(v.into())
    }

    /// R21: a server answering health (and anything else) like Forge is not the engine; the engine whose identity the
    /// channel gave is, with its version.
    #[test]
    fn only_the_engine_that_proves_itself_counts_as_up() {
        // Something that answers everything like Forge would.
        let s = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let fake = s.server_addr().to_ip().unwrap().port();
        std::thread::spawn(move || {
            for rq in s.incoming_requests() {
                let body = json!({"ok": true, "version": "3.1.0", "run": "fake", "key": "AAAA", "pin": "none", "sig": "AAAA"}).to_string();
                let _ = rq.respond(tiny_http::Response::from_string(body));
            }
        });
        let tmp = std::env::temp_dir().join(format!("forge-rollback-proof-{}", crate::vault::random_hex(4)));
        let e = crate::engine::Engine::open(tmp.join("d")).unwrap();
        let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
        let e2 = e.clone();
        std::thread::spawn(move || crate::api::serve(e2, port, None));
        let id = crate::windowid::identity(&e, port);
        let mut asked = 0;
        // The fake on its port, with the real engine's identity: not it.
        let mut known = None;
        assert_eq!(proven_with(fake, &mut known, &mut || -> Result<_, String> { Ok(id.clone()) }), Probe::Down);
        // No identity to check against: down, whatever answers.
        let mut known = None;
        assert_eq!(proven_with(fake, &mut known, &mut || -> Result<crate::windowid::EngineId, String> { Err("no socket".into()) }), Probe::Down);
        // The real engine: up with its version, and the identity is kept for the next probe.
        let mut known = None;
        let end = Instant::now() + Duration::from_secs(10);
        let mut got = Probe::Down;
        while Instant::now() < end && got == Probe::Down {
            got = proven_with(port, &mut known, &mut || -> Result<_, String> {
                asked += 1;
                Ok(id.clone())
            });
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(got, up(env!("CARGO_PKG_VERSION")));
        let before = asked;
        assert_eq!(proven_with(port, &mut known, &mut || -> Result<crate::windowid::EngineId, String> { panic!("asked again") }), up(env!("CARGO_PKG_VERSION")));
        assert!(before >= 1);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_version_that_keeps_answering_is_healthy() {
        let mut w = Watch::new("3.1.0", 150, 60, None);
        assert_eq!(w.step(0, &Probe::Down, false), Verdict::Wait);
        assert_eq!(w.step(10, &up("3.1.0"), false), Verdict::Wait);
        assert_eq!(w.step(69, &up("3.1.0"), false), Verdict::Wait);
        assert_eq!(w.step(70, &up("3.1.0"), false), Verdict::Healthy);
    }

    #[test]
    fn nothing_answering_by_the_deadline_is_bad() {
        let mut w = Watch::new("3.1.0", 150, 60, None);
        assert_eq!(w.step(149, &Probe::Down, false), Verdict::Wait);
        assert_eq!(w.step(150, &Probe::Down, false), Verdict::Bad(Why::NeverAnswered));
    }

    #[test]
    fn the_old_version_still_answering_is_not_the_new_one() {
        let mut w = Watch::new("3.1.0", 150, 60, None);
        assert_eq!(w.step(5, &up("3.0.1"), false), Verdict::Wait);
        assert_eq!(w.step(150, &up("3.0.1"), false), Verdict::Bad(Why::WrongVersion("3.0.1".into())));
    }

    #[test]
    fn a_crash_after_it_came_up_is_bad_but_one_missed_check_isnt() {
        let mut w = Watch::new("3.1.0", 150, 60, None);
        assert_eq!(w.step(0, &up("3.1.0"), false), Verdict::Wait);
        for t in 1..MISSES as u64 {
            assert_eq!(w.step(t, &Probe::Down, false), Verdict::Wait);
        }
        assert_eq!(w.step(5, &Probe::Down, false), Verdict::Bad(Why::Crashed));
        let mut w = Watch::new("3.1.0", 150, 60, None);
        w.step(0, &up("3.1.0"), false);
        w.step(1, &Probe::Down, false);
        assert_eq!(w.step(2, &up("3.1.0"), false), Verdict::Wait);
        assert_eq!(w.misses, 0);
    }

    #[test]
    fn exits_are_judged_by_whether_it_had_come_up() {
        let mut w = Watch::new("3.1.0", 150, 60, None);
        assert_eq!(w.step(1, &Probe::Exited { clean: true }, false), Verdict::Bad(Why::NeverAnswered));
        let mut w = Watch::new("3.1.0", 150, 60, None);
        w.step(0, &up("3.1.0"), false);
        assert_eq!(w.step(30, &Probe::Exited { clean: true }, false), Verdict::Healthy, "stopped on purpose");
        let mut w = Watch::new("3.1.0", 150, 60, None);
        w.step(0, &up("3.1.0"), false);
        assert_eq!(w.step(30, &Probe::Exited { clean: false }, false), Verdict::Bad(Why::Crashed));
    }

    #[test]
    fn a_window_that_never_opens_is_bad_even_with_a_good_engine() {
        let mut w = Watch::new("3.1.0", 150, 60, Some(180));
        assert_eq!(w.step(0, &up("3.1.0"), false), Verdict::Wait);
        assert_eq!(w.step(100, &up("3.1.0"), false), Verdict::Wait, "the engine is fine but the window hasn't said so");
        assert_eq!(w.step(180, &up("3.1.0"), false), Verdict::Bad(Why::NoWindow));
        let mut w = Watch::new("3.1.0", 150, 60, Some(180));
        w.step(0, &up("3.1.0"), true);
        assert_eq!(w.step(60, &up("3.1.0"), true), Verdict::Healthy);
    }

    #[test]
    fn the_bad_list_adds_once_and_clears() {
        let l = add_bad(&Value::Null, json!({"version": "3.1.0", "why": "x"}));
        let l = add_bad(&l, json!({"version": "3.1.0", "why": "y"}));
        let l = add_bad(&l, json!({"version": "3.2.0"}));
        assert_eq!(l.as_array().unwrap().len(), 2);
        assert!(is_bad(&l, "3.1.0") && is_bad(&l, "3.2.0") && !is_bad(&l, "3.3.0"));
        assert!(!is_bad(&Value::Null, "3.1.0"));
        let one = remove_bad(&l, Some("3.1.0"));
        assert!(!is_bad(&one, "3.1.0") && is_bad(&one, "3.2.0"));
        assert_eq!(remove_bad(&l, None), json!([]));
    }

    #[test]
    fn prune_keeps_the_newest_and_what_runs() {
        let names: Vec<String> = ["3.0.0", "3.0.1", "3.1.0", ".stage-x"].iter().map(|s| s.to_string()).collect();
        assert_eq!(to_prune(&names, "3.1.0", "3.0.1"), vec!["3.0.0".to_string()]);
        assert_eq!(to_prune(&names, "3.1.0", "3.1.0"), vec!["3.0.0".to_string(), "3.0.1".to_string()]);
    }

    #[test]
    fn the_previous_binary_sits_beside_the_current_one() {
        assert_eq!(previous_path(Path::new("/home/a/bin/forge")), PathBuf::from("/home/a/bin/forge.previous"));
    }

    #[test]
    fn only_engine_commands_are_stopped() {
        assert!(is_engine_cmdline(b"/x/forge\0daemon\0--port\x007420\0"));
        assert!(is_engine_cmdline(b"/x/forge\0__restart-after\x00123\0"));
        assert!(!is_engine_cmdline(b"/x/forge\0"), "a window");
        assert!(!is_engine_cmdline(b"/x/forge\0mcp\0"));
    }

    /// A real line from this machine (an AppImage's mount), plus look-alikes that must not match.
    #[test]
    fn an_appimage_mount_is_found_by_its_file_name() {
        let info = "1131 85 0:99 / /tmp/.mount_Forge.CNggbb ro,nosuid,nodev,relatime - fuse.Forge.AppImage Forge.AppImage ro,user_id=1000,group_id=1000\n\
                    1140 85 0:101 / /tmp/.mount_My\\040ForgeX ro,nosuid - fuse.My\\040Forge.AppImage My\\040Forge.AppImage ro\n\
                    1150 85 0:102 / /tmp/.mount_EditorQ ro,nosuid - fuse.Editor.AppImage Editor.AppImage ro\n\
                    25 1 8:32 / / rw,relatime - ext4 /dev/sdc rw";
        assert_eq!(appimage_mounts(info, "Forge.AppImage"), vec![PathBuf::from("/tmp/.mount_Forge.CNggbb")]);
        assert_eq!(appimage_mounts(info, "My Forge.AppImage"), vec![PathBuf::from("/tmp/.mount_My ForgeX")]);
        assert!(appimage_mounts(info, "Forge.AppImage.previous").is_empty(), "the kept copy is another file");
        assert!(appimage_mounts(info, "").is_empty());
        assert!(appimage_mounts(info, "/dev/sdc").is_empty(), "only FUSE mounts");
    }

    #[test]
    fn the_watch_arguments_are_read_back() {
        let p = parse(&["--port", "7421", "--want", "3.1.0", "--from", "3.0.1", "--mark", "/m", "--exe", "/e", "--previous", "/p", "--old-pid", "9", "--", "daemon", "--port", "7421"]);
        assert_eq!((p.port, p.want.as_str(), p.from.as_str(), p.old_pid), (7421, "3.1.0", "3.0.1", Some(9)));
        assert_eq!(p.exe.as_deref(), Some(Path::new("/e")));
        assert_eq!(p.bundle, None);
        assert_eq!(p.daemon_args, ["daemon", "--port", "7421"]);
        assert_eq!((p.first_answer, p.stable), (FIRST_ANSWER_SECS, STABLE_SECS));
        let p = parse(&["--port", "1", "--want", "3.1.0", "--exe", "/A/Forge.app/Contents/MacOS/forge", "--previous", "/A/Forge.previous.app", "--bundle", "/A/Forge.app", "--", "daemon"]);
        assert_eq!(p.bundle.as_deref(), Some(Path::new("/A/Forge.app")));
    }

    fn script(window: bool, previous: Option<&str>, wsl: Option<WslRestore<'static>>) -> String {
        watched_script(&Scripted { setup: "C:\\u\\100%\\new.exe", forge: "C:\\F\\forge.exe", window, wait_secs: 30, watch: "C:\\u\\forge-watch.exe", port: 7420, want: "3.1.0", from: "3.0.1", mark: "C:\\u\\rb.json", window_mark: "C:\\u\\w.txt", previous_setup: previous, wsl })
    }

    #[test]
    fn the_script_installs_watches_and_goes_back_only_on_a_bad_verdict() {
        let s = script(true, Some("C:\\u\\old.exe"), None);
        let l: Vec<&str> = s.trim_end().split("\r\n").collect();
        assert_eq!(l[1], "\"C:\\u\\100%%\\new.exe\" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /NOCANCEL");
        assert_eq!(l[2], "ping -n 31 127.0.0.1 >nul");
        assert_eq!(l[3], "\"C:\\F\\forge.exe\" background");
        assert_eq!(l[4], "set \"FORGE_UPDATE_WINDOW_MARK=C:\\u\\w.txt\"");
        assert_eq!(l[5], "start \"\" \"C:\\F\\forge.exe\"");
        assert_eq!(l[6], "set \"FORGE_UPDATE_WINDOW_MARK=\"");
        assert_eq!(l[7], "\"C:\\u\\forge-watch.exe\" __update-watch --port 7420 --want 3.1.0 --from 3.0.1 --mark \"C:\\u\\rb.json\" --window-mark \"C:\\u\\w.txt\"");
        assert_eq!(l[8], "if not \"%errorlevel%\"==\"20\" goto done");
        assert_eq!(l[9], "taskkill /F /IM forge.exe >nul 2>&1");
        assert_eq!(l[10], "\"C:\\u\\old.exe\" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /NOCANCEL");
        assert_eq!(l[11], "ping -n 31 127.0.0.1 >nul");
        assert_eq!(l[12], "\"C:\\F\\forge.exe\" background");
        assert_eq!(l[13], "start \"\" \"C:\\F\\forge.exe\"");
        assert_eq!(l[14], ":done");
    }

    #[test]
    fn the_script_without_a_window_asks_for_none() {
        let s = script(false, Some("C:\\old.exe"), None);
        assert!(!s.contains("--window-mark") && !s.contains("start \"\"") && !s.contains("FORGE_UPDATE_WINDOW_MARK"));
    }

    #[test]
    fn the_wsl_script_restores_the_engine_before_reinstalling() {
        let w = WslRestore { distro: "Ubuntu 24", previous: "/h/forge.previous", exe: "/h/forge", mark: "/h/d/.rollback.json", mark_from: "/mnt/c/u/rb.json" };
        let s = script(false, None, Some(w));
        assert!(s.contains("wsl.exe -d \"Ubuntu 24\" --exec \"/h/forge.previous\" __update-restore --exe \"/h/forge\" --previous \"/h/forge.previous\" --mark \"/h/d/.rollback.json\" --mark-from \"/mnt/c/u/rb.json\""));
        // No earlier installer: the engine goes back, nothing tries to run one.
        assert_eq!(s.matches("/VERYSILENT").count(), 1);
    }

    #[cfg(target_os = "linux")]
    mod sandbox {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn dir() -> PathBuf {
            let d = std::env::temp_dir().join(format!("forge-rollback-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
            std::fs::create_dir_all(&d).unwrap();
            d
        }

        fn script_at(p: &Path, body: &str) {
            std::fs::write(p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn params(d: &Path, exe: &Path, prev: &Path) -> Params {
            Params { port: 1, want: "3.1.0".into(), from: "3.0.1".into(), mark: d.join(MARK_NAME), exe: Some(exe.into()), previous: Some(prev.into()), daemon_args: vec!["daemon".into()], first_answer: 1, stable: 0, ..Default::default() }
        }

        fn wait_for(p: &Path) -> bool {
            let end = Instant::now() + Duration::from_secs(5);
            while Instant::now() < end && !p.is_file() {
                std::thread::sleep(Duration::from_millis(20));
            }
            p.is_file()
        }

        /// The whole Linux path with real programs: the new one exits at once, the old one is renamed back and started.
        #[test]
        fn a_new_binary_that_dies_is_replaced_by_the_old_one_and_the_old_one_runs() {
            let d = dir();
            let (exe, prev, ran) = (d.join("forge"), d.join("forge.previous"), d.join("old-ran"));
            script_at(&exe, "exit 3");
            script_at(&prev, &format!("echo \"$1\" > '{}'", ran.display()));
            let code = run_watch(&params(&d, &exe, &prev), &mut || Probe::Down, Duration::from_millis(20));
            assert_eq!(code, EXIT_BAD);
            assert!(!prev.exists(), "the old binary moved back into place");
            assert!(std::fs::read_to_string(&exe).unwrap().contains("old-ran"));
            assert!(wait_for(&ran), "the old version was started again");
            assert_eq!(std::fs::read_to_string(&ran).unwrap().trim(), "daemon");
            let note: Value = serde_json::from_slice(&std::fs::read(d.join(MARK_NAME)).unwrap()).unwrap();
            assert_eq!((note["version"].as_str(), note["from"].as_str()), (Some("3.1.0"), Some("3.0.1")));
            assert_eq!(note["why"], "didn't start");
            let _ = std::fs::remove_dir_all(d);
        }

        #[test]
        fn a_new_binary_that_answers_stays_and_nothing_is_touched() {
            let d = dir();
            let (exe, prev) = (d.join("forge"), d.join("forge.previous"));
            script_at(&exe, "sleep 2");
            script_at(&prev, "exit 0");
            let code = run_watch(&params(&d, &exe, &prev), &mut || Probe::Up("3.1.0".into()), Duration::from_millis(20));
            assert_eq!(code, EXIT_HEALTHY);
            assert!(prev.exists() && !d.join(MARK_NAME).exists());
            assert!(std::fs::read_to_string(&exe).unwrap().contains("sleep 2"));
            let _ = std::fs::remove_dir_all(d);
        }

        /// A descriptor this process holds without close-on-exec (as the AppImage runtime leaves them) doesn't reach
        /// the engine the watcher starts.
        #[test]
        fn the_started_engine_inherits_no_stray_descriptors() {
            let d = dir();
            let (exe, seen) = (d.join("forge"), d.join("fds"));
            // By what each descriptor points at, not by its number: the shell opens descriptors of its own (its script
            // sits on 10), and a number says nothing about whether it is ours.
            script_at(&exe, &format!("ls -l /proc/$$/fd > '{}'", seen.display()));
            let mut fds = [0i32; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            let ours = std::fs::read_link(format!("/proc/self/fd/{}", fds[0])).unwrap().to_string_lossy().into_owned();
            assert!(ours.starts_with("pipe:["), "{ours}");
            let mut child = spawn_daemon(&exe, &[]).unwrap();
            child.wait().unwrap();
            let listed = std::fs::read_to_string(&seen).unwrap();
            unsafe {
                libc::close(fds[0]);
                libc::close(fds[1]);
            }
            assert!(!listed.is_empty() && !listed.contains(&ours), "the engine holds {ours}:\n{listed}");
            let _ = std::fs::remove_dir_all(d);
        }

        /// macOS's path on a fake `/Applications`: the new bundle dies, the whole old bundle comes back and starts.
        #[test]
        fn a_new_bundle_that_dies_is_replaced_by_the_whole_old_bundle() {
            use crate::update::bundle;
            let d = dir();
            let (app, kept, ran) = (d.join("Forge.app"), d.join("Forge.previous.app"), d.join("old-ran"));
            for b in [&app, &kept] {
                std::fs::create_dir_all(b.join("Contents/MacOS")).unwrap();
            }
            std::fs::write(app.join("Contents/Info.plist"), "new").unwrap();
            std::fs::write(kept.join("Contents/Info.plist"), "old").unwrap();
            script_at(&bundle::binary(&app), "exit 3");
            script_at(&bundle::binary(&kept), &format!("echo \"$1\" > '{}'", ran.display()));
            let mut p = params(&d, &bundle::binary(&app), &kept);
            p.bundle = Some(app.clone());
            assert_eq!(run_watch(&p, &mut || Probe::Down, Duration::from_millis(20)), EXIT_BAD);
            assert_eq!(std::fs::read_to_string(app.join("Contents/Info.plist")).unwrap(), "old", "the whole bundle went back");
            assert!(!kept.exists() && !d.join("Forge.failed.app").exists());
            assert!(wait_for(&ran), "the old version was started again");
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn a_note_keeps_only_what_a_note_may_say() {
        let ok = clean_note(br#"{"version":"3.3.0","from":"3.2.4","why":"didn't start","at":9,"extra":"x"}"#, Some("3.3.0")).unwrap();
        assert_eq!((ok["version"].as_str(), ok["from"].as_str(), ok.get("extra")), (Some("3.3.0"), Some("3.2.4"), None));
        for bad in [r#"{"version":"../../x"}"#, r#"{"version":"/etc"}"#, r#"{"version":"3.3.0/.."}"#, r#"{"version":""}"#, r#"{"version":3}"#, "not json"] {
            assert!(clean_note(bad.as_bytes(), None).is_none(), "{bad}");
        }
        assert!(clean_note(br#"{"version":"3.3.0"}"#, Some("3.4.0")).is_none(), "not the version that was tried");
        let n = clean_note(format!(r#"{{"version":"3.3.0","from":"../x","why":"{}"}}"#, "y".repeat(500)).as_bytes(), None).unwrap();
        assert_eq!((n["from"].as_str(), n["why"].as_str().unwrap().len()), (Some("the earlier version"), 120));
    }

    #[test]
    fn the_note_crossing_from_windows_is_checked_and_rewritten_owner_only() {
        let d = std::env::temp_dir().join(format!("forge-rb-mark-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        std::fs::create_dir_all(&d).unwrap();
        let (from, to) = (d.join("from.json"), d.join("data/.rollback.json"));
        let (exe, prev) = (d.join("forge"), d.join("forge.previous"));
        std::fs::write(&exe, "new").unwrap();
        std::fs::write(&prev, "old").unwrap();
        let args = |f: &Path| vec!["--exe".to_string(), exe.display().to_string(), "--previous".into(), prev.display().to_string(), "--mark".into(), to.display().to_string(), "--mark-from".into(), f.display().to_string()];
        std::fs::write(&from, r#"{"version":"../../etc","from":"3.2.4"}"#).unwrap();
        let a = args(&from);
        assert_eq!(cli_restore(&a.iter().map(String::as_str).collect::<Vec<_>>()), 0);
        assert!(!to.exists(), "a planted note doesn't cross");
        std::fs::write(&exe, "new").unwrap();
        std::fs::write(&prev, "old").unwrap();
        std::fs::write(&from, r#"{"version":"3.3.0","from":"3.2.4","why":"didn't start"}"#).unwrap();
        assert_eq!(cli_restore(&a.iter().map(String::as_str).collect::<Vec<_>>()), 0);
        let note: Value = serde_json::from_slice(&std::fs::read(&to).unwrap()).unwrap();
        assert_eq!(note["version"], "3.3.0");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&to).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(d);
    }
}
