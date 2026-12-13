//! The signed self-updater. A release lands on this computer with `forge update add <dist>` (what
//! `scripts/package.sh` wrote); Forge checks it and installs it.
//!
//! - Trust comes from the signature: a release is accepted only if its `forge-update.json` verifies against the key
//!   compiled into this build and it is newer than what runs here. A build without a key never updates.
//! - Installing waits while a project runs, unless the person presses the button.

pub(crate) mod bundle;
pub mod kind;
pub mod manifest;
pub mod rollback;

use manifest::{self as mf, FileEntry, MANIFEST_NAME, Manifest, SIG_NAME};
pub use kind::InstallKind;
use crate::engine::Engine;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use tiny_http::Method;

const SETTING_AUTO: &str = "update.auto";
const SETTING_TRIED: &str = "update.tried";
/// Versions that didn't come up here: `[{version, why, from, at}]`. Never installed, never offered to another computer.
const SETTING_BAD: &str = "update.bad";
/// The last time this computer went back by itself, until the person dismisses it or a later update works.
const SETTING_ROLLED: &str = "update.rolledBack";
/// First look after the engine starts, then how often the stored releases are looked at.
const FIRST: Duration = Duration::from_secs(90);
const EVERY: Duration = Duration::from_secs(5 * 60);
/// An install that didn't take is tried again after this long.
const RETRY: Duration = Duration::from_secs(3600);
/// The window asked for state this recently: it is open, and comes back after the update.
const WINDOW_RECENT_MS: i64 = 90_000;
/// A full disk once took this user's WSL down: never fill it for an update.
const DISK_MARGIN: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    /// disabled | off | idle | checking | downloading | waiting | installing | manual | error
    state: String,
    target: Option<String>,
    /// What it waits for: "projects".
    waiting: Option<String>,
    error: Option<String>,
    checked_at: Option<i64>,
}

#[derive(Default)]
pub struct State {
    status: Mutex<Status>,
    kick: (Mutex<Option<bool>>, Condvar),
    failed: Mutex<HashMap<String, Instant>>,
    window_seen: AtomicI64,
    /// The version this computer already said it can't install by itself: said once, not every round.
    told: Mutex<Option<String>>,
    #[cfg(test)]
    pub(crate) test_kind: Mutex<Option<InstallKind>>,
    #[cfg(test)]
    pub(crate) test_key: Mutex<Option<Vec<u8>>>,
    #[cfg(test)]
    pub(crate) test_own: Mutex<Option<String>>,
    #[cfg(test)]
    pub(crate) applied: Mutex<Vec<String>>,
}

fn st(e: &Engine) -> &State {
    &e.update
}

fn ev(e: &Engine, summary: &str) {
    e.store.add_event("update", None, None, summary);
    e.bump();
}

fn key(e: &Engine) -> Option<Vec<u8>> {
    #[cfg(test)]
    if let Some(k) = st(e).test_key.lock().unwrap().clone() {
        return Some(k);
    }
    let _ = e;
    compiled_keys(option_env!("FORGE_UPDATE_KEY"), option_env!("FORGE_UPDATE_KEY_NEXT"))
}

/// The release keys compiled into this build (the package registry checks bundles with them, as updates do).
pub(crate) fn release_keys() -> Option<Vec<u8>> {
    compiled_keys(option_env!("FORGE_UPDATE_KEY"), option_env!("FORGE_UPDATE_KEY_NEXT"))
}

/// The public keys this build trusts, joined (32 bytes each; `mf::verify` accepts a release signed by any of them).
/// `FORGE_UPDATE_KEY` signs today's releases; `FORGE_UPDATE_KEY_NEXT` is the key held in reserve, so a leaked signing
/// key can be replaced by an update signed with the next one. A build with no current key trusts nothing.
fn compiled_keys(current: Option<&str>, next: Option<&str>) -> Option<Vec<u8>> {
    let one = |k: Option<&str>| k.and_then(mf::unhex).filter(|k| k.len() == 32);
    let mut keys = one(current)?;
    if let Some(n) = one(next).filter(|n| *n != keys) {
        keys.extend(n);
    }
    Some(keys)
}

fn own(e: &Engine) -> String {
    #[cfg(test)]
    if let Some(v) = st(e).test_own.lock().unwrap().clone() {
        return v;
    }
    let _ = e;
    env!("CARGO_PKG_VERSION").to_string()
}

pub fn auto_on(e: &Engine) -> bool {
    e.store.setting(SETTING_AUTO).and_then(|v| v.as_bool()).unwrap_or(true)
}

fn set(e: &Engine, f: impl FnOnce(&mut Status)) {
    f(&mut st(e).status.lock().unwrap());
    e.bump();
}

// the store -----------------------------------------------------------------------------------------------------------

/// A complete, verified release: `<data>/updates/<version>/`.
pub(crate) struct Set {
    dir: PathBuf,
    manifest: Manifest,
}

fn root(e: &Engine) -> PathBuf {
    e.data.join("updates")
}

fn load_set(dir: &Path, key: &[u8]) -> Option<Set> {
    let bytes = std::fs::read(dir.join(MANIFEST_NAME)).ok()?;
    let sig = mf::unhex(std::fs::read_to_string(dir.join(SIG_NAME)).ok()?.trim())?;
    if !mf::verify(key, &bytes, &sig) {
        return None;
    }
    let manifest = mf::parse(&bytes).ok()?;
    if dir.file_name()?.to_str()? != manifest.version {
        return None;
    }
    let whole = manifest.files.iter().all(|f| std::fs::metadata(dir.join(&f.name)).is_ok_and(|m| m.len() == f.size));
    whole.then(|| Set { dir: dir.to_path_buf(), manifest })
}

fn bad_list(e: &Engine) -> Value {
    e.store.setting(SETTING_BAD).unwrap_or(Value::Null)
}

/// The newest release held here that didn't already fail on this computer.
pub(crate) fn current(e: &Engine, key: &[u8]) -> Option<Set> {
    let rd = std::fs::read_dir(root(e)).ok()?;
    let bad = bad_list(e);
    rd.flatten()
        .filter(|x| !x.file_name().to_string_lossy().starts_with('.'))
        .filter(|x| !rollback::is_bad(&bad, &x.file_name().to_string_lossy()))
        .filter_map(|x| load_set(&x.path(), key))
        .reduce(|a, b| if mf::newer(&b.manifest.version, &a.manifest.version) { b } else { a })
}

/// The newest version known here: what runs, or a newer one stored.
fn best_known(e: &Engine, key: &[u8]) -> String {
    let running = own(e);
    match current(e, key) {
        Some(s) if mf::newer(&s.manifest.version, &running) => s.manifest.version,
        _ => running,
    }
}

/// The newest release stays, and the one running here: its installer is how Windows goes back.
fn prune(e: &Engine, newest: &str) {
    let Ok(rd) = std::fs::read_dir(root(e)) else { return };
    let names: Vec<String> = rd.flatten().filter(|x| x.path().is_dir()).map(|x| x.file_name().to_string_lossy().into_owned()).collect();
    for name in rollback::to_prune(&names, newest, &own(e)) {
        let _ = std::fs::remove_dir_all(root(e).join(name));
    }
}

/// The installer of the version running here, if this computer still has it. The way back on Windows.
fn previous_setup(e: &Engine, key: &[u8]) -> Option<PathBuf> {
    previous_setup_entry(e, key).map(|x| x.0)
}

/// `previous_setup` with the signed entry it was checked against, for checking a copy of it again.
fn previous_setup_entry(e: &Engine, key: &[u8]) -> Option<(PathBuf, FileEntry)> {
    let set = load_set(&root(e).join(own(e)), key)?;
    let f = entry(&set, "windows", "setup")?;
    check_file(&set.dir.join(&f.name), &f).ok()?;
    Some((set.dir.join(&f.name), f))
}

/// Can this computer return to what it runs now if the next version fails? Linux and WSL always can: the running binary
/// is kept at install time. Windows needs the installer it came from.
fn can_go_back(e: &Engine, key: &[u8]) -> bool {
    !cfg!(windows) || previous_setup(e, key).is_some()
}

struct Stage(PathBuf, bool);

impl Stage {
    fn new(e: &Engine) -> Result<Stage, String> {
        let dir = root(e).join(format!(".stage-{}", crate::vault::hex(&crate::vault::random_bytes::<8>())));
        std::fs::create_dir_all(&dir).map_err(|x| x.to_string())?;
        Ok(Stage(dir, false))
    }

    /// Everything checked out: the folder takes its final name, so a release folder never holds unverified files.
    fn commit(mut self, e: &Engine, inc: &Incoming) -> Result<(), String> {
        std::fs::write(self.0.join(MANIFEST_NAME), &inc.bytes).map_err(|x| x.to_string())?;
        std::fs::write(self.0.join(SIG_NAME), mf::hex(&inc.sig)).map_err(|x| x.to_string())?;
        let to = root(e).join(&inc.manifest.version);
        let _ = std::fs::remove_dir_all(&to);
        std::fs::rename(&self.0, &to).map_err(|x| x.to_string())?;
        self.1 = true;
        prune(e, &inc.manifest.version);
        Ok(())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.1 {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn check_file(path: &Path, f: &FileEntry) -> Result<(), String> {
    let file = std::fs::File::open(path).map_err(|x| format!("{}: {x}", f.name))?;
    let (hash, size) = mf::sha256_of(file).map_err(|x| format!("{}: {x}", f.name))?;
    if size != f.size || !hash.eq_ignore_ascii_case(&f.sha256) {
        return Err(format!("{} doesn't match its signed checksum", f.name));
    }
    Ok(())
}

fn room_for(e: &Engine, m: &Manifest) -> Result<(), String> {
    let need = m.files.iter().map(|f| f.size).sum::<u64>() * 2 + DISK_MARGIN;
    let drives = crate::disk::drives(&e.data, &[]);
    match drives.iter().filter(|d| d.1).map(|d| d.0.free).min() {
        Some(free) if free < need => Err(format!("Not enough disk space for the update ({} MB needed, {} MB free)", need >> 20, free >> 20)),
        _ => Ok(()),
    }
}

/// A release to store, signature checked, newer than anything here.
struct Incoming {
    bytes: Vec<u8>,
    sig: Vec<u8>,
    manifest: Manifest,
}

// the round -----------------------------------------------------------------------------------------------------------

pub fn kick(e: &Engine, manual: bool) {
    let (m, c) = &st(e).kick;
    let mut g = m.lock().unwrap();
    *g = Some(g.unwrap_or(false) || manual);
    c.notify_all();
}

fn wait_kick(e: &Engine, d: Duration) -> bool {
    let (m, c) = &st(e).kick;
    let g = m.lock().unwrap();
    let (mut g, _) = c.wait_timeout_while(g, d, |x| x.is_none()).unwrap();
    g.take().unwrap_or(false)
}

pub(crate) fn round(e: &Engine, manual: bool) {
    if key(e).is_none() {
        return set(e, |x| x.state = "disabled".into());
    }
    if !auto_on(e) && !manual {
        return set(e, |x| {
            x.state = "off".into();
            x.waiting = None;
        });
    }
    set(e, |x| {
        x.checked_at = Some(crate::store::now());
        x.error = None;
        if x.state == "checking" {
            x.state = "idle".into();
            x.target = None;
        }
    });
    let _ = install(e, manual, false);
}

/// Why the update should wait (running work would be stopped by the restart).
fn busy(e: &Engine) -> Option<&'static str> {
    use crate::supervisor::State as S;
    e.store.services(None).into_iter().any(|s| matches!(e.service_view(s).state, S::Running | S::Starting)).then_some("projects")
}

/// Installs the stored release when it is newer than what runs and nothing is in the way. `force`: the person said to,
/// knowing running projects stop.
pub(crate) fn install(e: &Engine, manual: bool, force: bool) -> Result<(), String> {
    let Some(pk) = key(e) else { return Err("This build of Forge can't update itself.".into()) };
    let Some(set_now) = current(e, &pk).filter(|s| mf::newer(&s.manifest.version, &own(e))) else {
        set(e, |x| {
            if x.state != "installing" {
                x.state = if x.error.is_some() { "error".into() } else { "idle".into() };
                x.target = None;
                x.waiting = None;
            }
        });
        return Ok(());
    };
    let v = set_now.manifest.version.clone();
    if !auto_on(e) && !manual {
        return Ok(());
    }
    if !manual && st(e).failed.lock().unwrap().get(&v).is_some_and(|t| t.elapsed() < RETRY) {
        return Ok(());
    }
    if !force && let Some(why) = busy(e) {
        set(e, |x| {
            x.state = "waiting".into();
            x.target = Some(v.clone());
            x.waiting = Some(why.into());
        });
        return Ok(());
    }
    let plan = match plan(e, &set_now) {
        Ok(p) => p,
        Err(m) => {
            if st(e).told.lock().unwrap().replace(v.clone()).as_deref() != Some(v.as_str()) {
                ev(e, &m);
            }
            set(e, |x| {
                x.state = "manual".into();
                x.target = Some(v.clone());
                x.error = Some(m.clone());
            });
            return Err(m);
        }
    };
    set(e, |x| {
        x.state = "installing".into();
        x.target = Some(v.clone());
        x.waiting = None;
        x.error = None;
    });
    let _ = e.store.set_setting(SETTING_TRIED, &json!({"version": v, "at": crate::store::now(), "canGoBack": can_go_back(e, &pk)}));
    ev(e, &format!("Updating Forge to {v}"));
    if let Err(m) = apply(e, &set_now, plan) {
        st(e).failed.lock().unwrap().insert(v.clone(), Instant::now());
        let _ = e.store.set_setting(SETTING_TRIED, &Value::Null);
        set(e, |x| {
            x.state = "error".into();
            x.error = Some(format!("The update to {v} couldn't start: {m}"));
        });
        return Err(m);
    }
    Ok(())
}

// applying ------------------------------------------------------------------------------------------------------------

#[cfg_attr(test, allow(dead_code))]
enum Plan {
    /// Forge runs on Windows: the installer replaces it.
    WindowsSetup { setup: FileEntry, exe: PathBuf },
    /// The engine runs in WSL for a Forge installed on Windows: replace the engine here, and run the installer there.
    WslAndWindows { setup: FileEntry, own: FileEntry, windows_exe: PathBuf },
    /// Linux: one file is the whole app. `target` is this binary, or the .AppImage it runs from.
    Binary { own: FileEntry, target: PathBuf },
    /// macOS: the whole Forge.app is replaced.
    MacApp { zip: FileEntry, bundle: PathBuf },
}

fn entry(s: &Set, os: &str, role: &str) -> Option<FileEntry> {
    s.manifest.files.iter().find(|f| f.os == os && f.role == role && f.arch == std::env::consts::ARCH).cloned()
}

/// Did the Forge on Windows choose this very binary as its engine? Its `client.json` names the distro and the file.
/// Any other copy inside WSL (a build, a Linux install) must leave the Windows install alone.
fn windows_chose_me(client_json: &[u8], distro: &str, me: &Path) -> bool {
    let Ok(v) = serde_json::from_slice::<Value>(client_json) else { return false };
    let (Some(d), Some(f)) = (v["wsl"]["distro"].as_str(), v["wsl"]["forge"].as_str()) else { return false };
    let named = if f.contains('/') { Some(PathBuf::from(f)) } else { crate::platform::which(f) };
    d == distro && named.and_then(|p| std::fs::canonicalize(p).ok()).is_some_and(|p| p == me)
}

/// The per-user Windows install whose engine is this process, seen from inside WSL.
fn windows_install() -> Option<PathBuf> {
    let me = own_exe().and_then(std::fs::canonicalize).ok()?;
    let distro = std::env::var("WSL_DISTRO_NAME").ok()?;
    crate::runtime::windows_homes_from_wsl()
        .into_iter()
        .filter(|h| std::fs::read(h.join("AppData/Roaming/Forge/client.json")).is_ok_and(|b| windows_chose_me(&b, &distro, &me)))
        .map(|h| h.join("AppData/Local/Programs/Forge/forge.exe"))
        .find(|p| kind::installed_by_setup(p, &|f| f.is_file()))
}

/// How this computer is installed (tests set it).
fn kind_here(e: &Engine) -> InstallKind {
    #[cfg(test)]
    if let Some(k) = st(e).test_kind.lock().unwrap().clone() {
        return k;
    }
    let _ = e;
    kind::this_install()
}

fn plan(e: &Engine, s: &Set) -> Result<Plan, String> {
    let k = kind_here(e);
    match kind::choose(&k, &s.manifest, std::env::consts::ARCH, false)? {
        kind::Pick::Setup(setup) => Ok(Plan::WindowsSetup { setup, exe: own_exe().map_err(|x| x.to_string())? }),
        kind::Pick::Binary(own) => {
            if crate::platform::in_wsl()
                && let Some(windows_exe) = windows_install()
            {
                let setup = entry(s, "windows", "setup").ok_or_else(|| format!("Release {} has no build for this computer.", s.manifest.version))?;
                return Ok(Plan::WslAndWindows { setup, own, windows_exe });
            }
            Ok(Plan::Binary { own, target: own_exe().map_err(|x| x.to_string())? })
        }
        kind::Pick::AppImage { new, file } => Ok(Plan::Binary { own: new, target: file }),
        kind::Pick::MacApp { zip, bundle } => Ok(Plan::MacApp { zip, bundle }),
    }
}

/// The engine port the Windows window will start the WSL engine on: `port` in `%APPDATA%\Forge\client.json` of the
/// Windows user `windows_exe` lives under (7420 when the file names none), else `fallback`.
#[cfg_attr(test, allow(dead_code))]
fn window_port(homes: &[PathBuf], windows_exe: &Path, fallback: u16) -> u16 {
    let home = homes.iter().find(|h| windows_exe.starts_with(h)).or(if homes.len() == 1 { homes.first() } else { None });
    let Some(bytes) = home.and_then(|h| std::fs::read(h.join("AppData/Roaming/Forge/client.json")).ok()) else { return fallback };
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    v["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).unwrap_or(crate::api::PORT)
}

/// `/mnt/c/Users/A B/x` as Windows writes it.
fn windows_path(p: &Path) -> Option<String> {
    let t = p.to_str()?.strip_prefix("/mnt/")?;
    let (drive, rest) = t.split_once('/')?;
    (drive.len() == 1).then(|| format!("{}:\\{}", drive.to_ascii_uppercase(), rest.replace('/', "\\")))
}

/// The script that outlives the engine: run the installer, then bring Forge back whether it worked or not.
fn windows_script(setup: &str, forge: &str, window: bool, wait_secs: u32) -> String {
    let q = |p: &str| format!("\"{}\"", p.replace('%', "%%"));
    let mut lines = vec!["@echo off".to_string(), format!("{} /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /NOCANCEL", q(setup))];
    if wait_secs > 0 {
        lines.push(format!("ping -n {} 127.0.0.1 >nul", wait_secs + 1));
    }
    lines.push(format!("{} background", q(forge)));
    if window {
        lines.push(format!("start \"\" {}", q(forge)));
    }
    lines.join("\r\n") + "\r\n"
}

fn window_open(e: &Engine) -> bool {
    crate::store::now() - st(e).window_seen.load(Ordering::Relaxed) < WINDOW_RECENT_MS
}

/// `view` for the window's state read, which also says the window is open.
pub fn view_from_window(e: &Engine) -> Value {
    saw_window(e);
    view(e)
}

fn saw_window(e: &Engine) {
    st(e).window_seen.store(crate::store::now(), Ordering::Relaxed);
}

fn apply(e: &Engine, s: &Set, plan: Plan) -> Result<(), String> {
    let window = window_open(e);
    #[cfg(test)]
    {
        let _ = (plan, window);
        st(e).applied.lock().unwrap().push(s.manifest.version.clone());
        Ok(())
    }
    #[cfg(not(test))]
    {
        let running = own(e);
        match plan {
            Plan::WindowsSetup { setup, exe } => {
                let path = s.dir.join(&setup.name);
                check_file(&path, &setup)?;
                let script = root(e).join("forge-update.cmd");
                let text = match key(e).and_then(|k| previous_setup(e, &k)) {
                    Some(previous) => {
                        let watch = root(e).join("forge-watch.exe");
                        std::fs::copy(&exe, &watch).map_err(|x| x.to_string())?;
                        let (mark, window_mark) = (root(e).join(rollback::MARK_NAME), root(e).join("forge-window-up.txt"));
                        let _ = std::fs::remove_file(&window_mark);
                        let (setup, forge, watch, mark, window_mark, previous) = (path.to_string_lossy(), exe.to_string_lossy(), watch.to_string_lossy(), mark.to_string_lossy(), window_mark.to_string_lossy(), previous.to_string_lossy());
                        rollback::watched_script(&rollback::Scripted { setup: &setup, forge: &forge, window, wait_secs: 2, watch: &watch, port: e.api_port.load(Ordering::Relaxed), want: &s.manifest.version, from: &running, mark: &mark, window_mark: &window_mark, previous_setup: Some(&previous), wsl: None })
                    }
                    None => windows_script(&path.to_string_lossy(), &exe.to_string_lossy(), window, 2),
                };
                std::fs::write(&script, text).map_err(|x| x.to_string())?;
                // Right before it runs: the folder is user-writable and minutes have passed since the check.
                check_file(&path, &setup)?;
                run_windows_script(&script.to_string_lossy())?;
            }
            Plan::WslAndWindows { setup, own, windows_exe } => {
                let (setup_src, own_src) = (s.dir.join(&setup.name), s.dir.join(&own.name));
                check_file(&setup_src, &setup)?;
                check_file(&own_src, &own)?;
                let dir = windows_exe.parent().and_then(Path::parent).and_then(Path::parent).ok_or("no Windows folder")?.join("Forge/updates");
                std::fs::create_dir_all(&dir).map_err(|x| x.to_string())?;
                // Installers from earlier updates: C: is the disk that must not fill up.
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for x in rd.flatten().filter(|x| x.file_name().to_string_lossy().ends_with("-setup.exe")) {
                        let _ = std::fs::remove_file(x.path());
                    }
                }
                let setup_to = dir.join(&setup.name);
                std::fs::copy(&setup_src, &setup_to).map_err(|x| x.to_string())?;
                check_file(&setup_to, &setup)?;
                let previous_to = match key(e).and_then(|k| previous_setup_entry(e, &k)) {
                    Some((from, f)) => {
                        let to = dir.join("forge-previous-install.exe");
                        std::fs::copy(from, &to).map_err(|x| x.to_string())?;
                        // The copy is what the script runs on the way back: it must still be the signed installer.
                        check_file(&to, &f)?;
                        Some(to)
                    }
                    None => None,
                };
                let watch = dir.join("forge-watch.exe");
                std::fs::copy(&windows_exe, &watch).map_err(|x| x.to_string())?;
                let (mark_win, window_mark) = (dir.join(rollback::MARK_NAME), dir.join("forge-window-up.txt"));
                let _ = std::fs::remove_file(&window_mark);
                let exe = own_exe().map_err(|x| x.to_string())?;
                let previous = keep_copy(&exe)?;
                let script = dir.join("forge-update.cmd");
                let win = |p: &Path| windows_path(p).ok_or_else(|| format!("{} isn't on a Windows drive", p.display()));
                let distro = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
                let previous_win = previous_to.as_deref().map(win).transpose()?;
                let text = rollback::watched_script(&rollback::Scripted {
                    setup: &win(&setup_to)?,
                    forge: &win(&windows_exe)?,
                    window,
                    // WSL's port forwarding holds the port for ~25 s after the engine inside exits.
                    wait_secs: 30,
                    watch: &win(&watch)?,
                    // The window brings the engine back on ITS port (client.json), not on the one this engine has.
                    port: window_port(&crate::runtime::windows_homes_from_wsl(), &windows_exe, e.api_port.load(Ordering::Relaxed)),
                    want: &s.manifest.version,
                    from: &running,
                    mark: &win(&mark_win)?,
                    window_mark: &win(&window_mark)?,
                    previous_setup: previous_win.as_deref(),
                    wsl: Some(rollback::WslRestore {
                        distro: &distro,
                        previous: &previous.to_string_lossy(),
                        exe: &exe.to_string_lossy(),
                        mark: &root(e).join(rollback::MARK_NAME).to_string_lossy(),
                        mark_from: &mark_win.to_string_lossy(),
                    }),
                });
                std::fs::write(&script, text).map_err(|x| x.to_string())?;
                swap_in(&own_src, &exe, Some(&own))?;
                // Right before the script runs the installer: it sits in a user-writable folder.
                if let Err(x) = check_file(&setup_to, &setup) {
                    let _ = swap_in(&previous, &exe, None);
                    return Err(x);
                }
                // The script restarts this engine; if it can't run, put the old binary back so the file on disk and
                // the running engine stay the same version (else the next start silently becomes a second engine).
                if let Err(x) = win(&script).and_then(|s| run_windows_script(&s)) {
                    let _ = swap_in(&previous, &exe, None);
                    return Err(x);
                }
            }
            Plan::Binary { own, target } => {
                let src = s.dir.join(&own.name);
                check_file(&src, &own)?;
                let previous = keep_copy(&target)?;
                swap_in(&src, &target, Some(&own))?;
                let w = Watcher { runner: &previous, exe: &target, previous: &previous, bundle: None };
                if let Err(x) = watch_and_restart(e, &w, &s.manifest.version) {
                    // Nothing will start the new one: the file on disk stays the version that runs.
                    let _ = rollback::restore(&target, &previous);
                    return Err(x);
                }
            }
            Plan::MacApp { zip, bundle: app } => {
                let src = s.dir.join(&zip.name);
                check_file(&src, &zip)?;
                let (tmp, new) = bundle::unpack(&src, &app, &s.manifest.version)?;
                let swapped = bundle::swap(&new, &app);
                let _ = std::fs::remove_dir_all(&tmp);
                let previous = swapped?;
                bundle::unquarantine(&app);
                let (exe, runner) = (bundle::binary(&app), bundle::binary(&previous));
                let w = Watcher { runner: &runner, exe: &exe, previous: &previous, bundle: Some(&app) };
                if let Err(x) = watch_and_restart(e, &w, &s.manifest.version) {
                    let _ = bundle::restore(&app, &previous);
                    return Err(x);
                }
            }
        }
        let e2 = e.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            e2.shutdown();
            std::process::exit(0);
        });
        Ok(())
    }
}

/// This binary's path. After it was replaced on disk, Linux reports `<path> (deleted)`: the path is still the one to
/// write to.
fn own_exe() -> std::io::Result<PathBuf> {
    let p = std::env::current_exe()?;
    Ok(match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => PathBuf::from(s),
        None => p,
    })
}

/// Puts a new file where `target` is (this binary, or the .AppImage). Linux lets a running file be replaced by renaming
/// over it.
#[cfg(unix)]
fn swap_in(src: &Path, target: &Path, want: Option<&FileEntry>) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let dir = target.parent().ok_or("no folder")?;
    let tmp = dir.join(format!(".forge-new-{}", std::process::id()));
    let why = |x: std::io::Error| format!("can't write to {} ({x})", dir.display());
    std::fs::copy(src, &tmp).map_err(why)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(why)?;
    // The copy about to be renamed into place is the one that was signed (the folder it came from is user-writable).
    if let Some(f) = want
        && let Err(m) = check_file(&tmp, f)
    {
        let _ = std::fs::remove_file(&tmp);
        return Err(m);
    }
    std::fs::rename(&tmp, target).map_err(|x| {
        let _ = std::fs::remove_file(&tmp);
        why(x)
    })
}

#[cfg(all(not(unix), not(test)))]
fn swap_in(_: &Path, _: &Path, _: Option<&FileEntry>) -> Result<(), String> {
    Err("not on this system".into())
}

/// Copies `target` to `<target>.previous` beside it, the way back if the new one doesn't start. Returns the copy.
#[cfg(unix)]
fn keep_copy(target: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let previous = rollback::previous_path(target);
    let tmp = previous.with_extension(format!("tmp-{}", std::process::id()));
    let why = |x: std::io::Error| format!("can't keep a copy of this version in {} ({x})", previous.display());
    std::fs::copy(target, &tmp).map_err(why)?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(why)?;
    std::fs::rename(&tmp, &previous).map_err(|x| {
        let _ = std::fs::remove_file(&tmp);
        why(x)
    })?;
    Ok(previous)
}

#[cfg(all(not(unix), not(test)))]
fn keep_copy(_: &Path) -> Result<PathBuf, String> {
    Err("not on this system".into())
}

/// Who watches the new version and what it puts back.
#[cfg_attr(any(test, not(unix)), allow(dead_code))]
struct Watcher<'a> {
    /// The OLD program that runs the watch: `forge.previous`, `Forge.AppImage.previous`, or the binary inside
    /// `Forge.previous.app`.
    runner: &'a Path,
    /// What starts the new version: the binary, the .AppImage, or the binary inside the new `Forge.app`.
    exe: &'a Path,
    /// What goes back: a file renamed over `exe`, or (with `bundle`) the whole kept bundle.
    previous: &'a Path,
    bundle: Option<&'a Path>,
}

/// The arguments the watcher is started with (see `rollback::parse`).
#[cfg_attr(any(test, not(unix)), allow(dead_code))]
fn watch_args(w: &Watcher, port: &str, want: &str, from: &str, mark: &Path, old_pid: u32, daemon: &[String]) -> Vec<std::ffi::OsString> {
    let mut a: Vec<std::ffi::OsString> = ["__update-watch", "--port", port, "--want", want, "--from", from].iter().map(Into::into).collect();
    a.extend(["--mark".into(), mark.into(), "--exe".into(), w.exe.into(), "--previous".into(), w.previous.into()]);
    if let Some(b) = w.bundle {
        a.extend(["--bundle".into(), b.into()]);
    }
    a.extend(["--old-pid".into(), old_pid.to_string().into(), "--".into()]);
    a.extend(daemon.iter().map(Into::into));
    a
}

/// The OLD version, from its kept copy, waits for this engine to go, starts the new one and judges it. Nothing about
/// this can depend on the new version working.
#[cfg(all(unix, not(test)))]
fn watch_and_restart(e: &Engine, w: &Watcher, want: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let port = e.api_port.load(Ordering::Relaxed).to_string();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args = if args.first().is_some_and(|a| a == "daemon") { args } else { vec!["daemon".into(), "--port".into(), port.clone()] };
    let mut c = Command::new(w.runner);
    c.args(watch_args(w, &port, want, &own(e), &root(e).join(rollback::MARK_NAME), std::process::id(), &args));
    c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            rollback::close_inherited();
            Ok(())
        });
    }
    c.spawn().map(|_| ()).map_err(|x| x.to_string())
}

#[cfg(all(not(unix), not(test)))]
fn watch_and_restart(_: &Engine, _: &Watcher, _: &str) -> Result<(), String> {
    Err("not on this system".into())
}

#[cfg(all(windows, not(test)))]
fn run_windows_script(script: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let base = CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW;
    let mut last = String::new();
    for flags in [base | CREATE_BREAKAWAY_FROM_JOB, base] {
        let mut c = Command::new("cmd.exe");
        c.args(["/c", script]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(flags);
        match c.spawn() {
            Ok(_) => return Ok(()),
            Err(x) => last = x.to_string(),
        }
    }
    Err(last)
}

/// From inside WSL: its own session, so it outlives the engine.
#[cfg(all(unix, not(test)))]
fn run_windows_script(script: &str) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mut c = Command::new("/mnt/c/Windows/System32/cmd.exe");
    c.args(["/c", script]).current_dir("/mnt/c").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    c.spawn().map(|_| ()).map_err(|x| x.to_string())
}

/// `forge __restart-after <pid>`: waits for the engine that started it to exit (at most 30 s).
pub fn wait_for_exit(pid: &str) {
    let Ok(_pid) = pid.parse::<i32>() else { return };
    #[cfg(unix)]
    {
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end && unsafe { libc::kill(_pid, 0) } == 0 {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

// lifecycle, routes, command line ---------------------------------------------------------------------------------------

/// What the last start tried: tells whether the install took.
pub(crate) fn after_start(e: &Engine) {
    if let Ok(rd) = std::fs::read_dir(root(e)) {
        for x in rd.flatten().filter(|x| x.file_name().to_string_lossy().starts_with(".stage-")) {
            let _ = std::fs::remove_dir_all(x.path());
        }
    }
    let tried = e.store.setting(SETTING_TRIED).and_then(|t| t["version"].as_str().map(String::from));
    let went_back = take_rollback_note(e, tried.as_deref());
    let Some(v) = tried else { return };
    let _ = e.store.set_setting(SETTING_TRIED, &Value::Null);
    if went_back.as_deref() == Some(v.as_str()) {
        return;
    }
    if v == own(e) {
        let _ = e.store.delete_setting(SETTING_ROLLED);
        ev(e, &format!("Forge updated to {v}"));
    } else if mf::newer(&v, &own(e)) {
        st(e).failed.lock().unwrap().insert(v.clone(), Instant::now());
        let m = format!("The update to {v} didn't finish. Forge will try again in an hour.");
        ev(e, &m);
        set(e, |x| {
            x.state = "error".into();
            x.error = Some(m);
        });
    }
}

/// The watcher left a note: this version failed and the old one is back. Remember it, drop its files, say so.
/// Only a note for the version this engine itself recorded as tried is believed (`tried`), and only a version number
/// is ever joined onto the updates folder, so a planted note can't point `remove_dir_all` anywhere else.
fn take_rollback_note(e: &Engine, tried: Option<&str>) -> Option<String> {
    let path = root(e).join(rollback::MARK_NAME);
    let bytes = rollback::read_mark(&path);
    let _ = std::fs::remove_file(&path);
    let note = rollback::clean_note(&bytes?, Some(tried?))?;
    let v = note["version"].as_str()?.to_string();
    let _ = e.store.set_setting(SETTING_BAD, &rollback::add_bad(&bad_list(e), note.clone()));
    let _ = e.store.set_setting(SETTING_ROLLED, &note);
    if v != own(e) {
        remove_release_dir(e, &v);
    }
    let from = note["from"].as_str().unwrap_or("the earlier version");
    let why = note["why"].as_str().unwrap_or("didn't start");
    ev(e, &format!("Forge {v} {why}, so this computer went back to {from}"));
    Some(v)
}

/// Deletes `<updates>/<version>` when `version` is a version number and the folder is a real direct child (a symlink
/// is unlinked, never followed).
fn remove_release_dir(e: &Engine, version: &str) {
    if mf::parse_version(version).is_none() || !mf::safe_name(version) {
        return;
    }
    let dir = root(e).join(version);
    if dir.parent() != Some(root(e).as_path()) {
        return;
    }
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.file_type().is_symlink() => {
            let _ = std::fs::remove_file(&dir);
        }
        Ok(m) if m.is_dir() => {
            let _ = std::fs::remove_dir_all(&dir);
        }
        _ => {}
    }
}

/// The person allows a failed version again, or just dismisses the notice.
fn clear_bad(e: &Engine, version: Option<&str>, keep_list: bool) -> Result<(), String> {
    if !keep_list {
        e.store.set_setting(SETTING_BAD, &rollback::remove_bad(&bad_list(e), version)).map_err(|x| x.to_string())?;
    }
    e.store.delete_setting(SETTING_ROLLED).map_err(|x| x.to_string())?;
    if !keep_list {
        kick(e, false);
    }
    e.bump();
    Ok(())
}

pub fn background(e: &Engine) {
    let e = e.clone();
    let _ = std::thread::Builder::new().name("update".into()).spawn(move || {
        after_start(&e);
        if key(&e).is_none() {
            return set(&e, |x| x.state = "disabled".into());
        }
        let mut manual = wait_kick(&e, FIRST);
        loop {
            round(&e, manual);
            manual = wait_kick(&e, EVERY);
        }
    });
}

pub fn view(e: &Engine) -> Value {
    let status = st(e).status.lock().unwrap().clone();
    let stored = key(e).and_then(|k| current(e, &k)).map(|s| s.manifest.version);
    // Only worth a disk read while something is about to install.
    let can_go_back = status.target.is_none() || key(e).is_some_and(|k| can_go_back(e, &k));
    json!({
        "version": own(e), "auto": auto_on(e), "enabled": key(e).is_some(),
        "newVersion": stored.as_ref().filter(|v| mf::newer(v, &own(e))), "stored": stored,
        "state": if status.state.is_empty() { "idle" } else { status.state.as_str() },
        "target": status.target, "waiting": status.waiting, "error": status.error, "checkedAt": status.checked_at,
        "bad": bad_list(e), "rolledBack": e.store.setting(SETTING_ROLLED).unwrap_or(Value::Null), "canGoBack": can_go_back,
    })
}

/// A release from a folder on this computer (what `scripts/package.sh` wrote), checked against the signature.
fn add(e: &Engine, dir: &str) -> Result<Value, String> {
    let pk = key(e).ok_or("This build of Forge can't take updates (it has no update key).")?;
    let dir = PathBuf::from(dir);
    let bytes = std::fs::read(dir.join(MANIFEST_NAME)).map_err(|x| format!("no {MANIFEST_NAME} in {} ({x})", dir.display()))?;
    let sig = std::fs::read_to_string(dir.join(SIG_NAME)).map_err(|x| format!("no {SIG_NAME} in {} ({x})", dir.display()))?;
    let sig = mf::unhex(sig.trim()).ok_or("the signature file isn't valid")?;
    if !mf::verify(&pk, &bytes, &sig) {
        return Err("That release's signature doesn't match this Forge's update key.".into());
    }
    let manifest = mf::parse(&bytes)?;
    if rollback::is_bad(&bad_list(e), &manifest.version) {
        return Err(format!("Forge {} failed to start on this computer before, so it won't be installed. Allow it again on the Computers page first.", manifest.version));
    }
    if !mf::newer(&manifest.version, &best_known(e, &pk)) {
        return Err(format!("{} isn't newer than {}: raise the version in Cargo.toml and package again.", manifest.version, best_known(e, &pk)));
    }
    room_for(e, &manifest)?;
    let stage = Stage::new(e)?;
    for f in &manifest.files {
        let to = stage.0.join(&f.name);
        std::fs::copy(dir.join(&f.name), &to).map_err(|x| format!("{}: {x}", f.name))?;
        check_file(&to, f)?;
    }
    let version = manifest.version.clone();
    stage.commit(e, &Incoming { bytes, sig, manifest })?;
    ev(e, &format!("Forge {version} is ready to install"));
    kick(e, true);
    Ok(json!({"ok": true, "version": version}))
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], b: &Value) -> Option<Result<Value, (u16, String)>> {
    use Method::*;
    let bad = |x: String| (400u16, x);
    match (m, seg) {
        (Get, ["api", "update"]) => Some(Ok(view(e))),
        (Post, ["api", "update", "check"]) => {
            kick(e, true);
            Some(Ok(view(e)))
        }
        (Post, ["api", "update", "add"]) => Some(match b["dir"].as_str() {
            Some(d) => add(e, d).map_err(bad),
            None => Err(bad("give the release's folder".into())),
        }),
        (Post, ["api", "update", "auto"]) => Some(
            e.store
                .set_setting(SETTING_AUTO, &json!(b["on"] == true))
                .map_err(|x| bad(x.to_string()))
                .map(|_| {
                    kick(e, false);
                    view(e)
                }),
        ),
        // Window only: it decides that a version that broke this computer may be installed again.
        (Post, ["api", "update", "allow-again"]) => Some(clear_bad(e, b["version"].as_str(), false).map(|_| view(e)).map_err(bad)),
        (Post, ["api", "update", "dismiss"]) => Some(clear_bad(e, None, true).map(|_| view(e)).map_err(bad)),
        (Post, ["api", "update", "install"]) => {
            let (e2, force) = (e.clone(), b["force"] == true);
            std::thread::spawn(move || {
                let _ = install(&e2, true, force);
            });
            Some(Ok(view(e)))
        }
        _ => None,
    }
}

/// `forge update`, `forge update now`, `forge update add <folder>`.
pub fn cli(port: u16, rest: &[&str]) -> i32 {
    let c = crate::client::Client::new(port);
    if let Err(m) = c.ensure(port) {
        eprintln!("forge: {m}");
        return 1;
    }
    let r = match rest {
        [] | ["status"] => c.get("/api/update"),
        ["now"] => c.send("POST", "/api/update/check", &json!({})),
        ["add", dir] => match std::fs::canonicalize(dir) {
            Ok(p) => c.send("POST", "/api/update/add", &json!({"dir": p.to_string_lossy()})),
            Err(x) => Err(format!("{dir}: {x}")),
        },
        _ => {
            eprintln!("usage: forge update [status | now | add <folder>]");
            return 2;
        }
    };
    match r {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(m) => {
            eprintln!("forge: {m}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        assert!(mf::newer("3.10.0", "3.9.1"));
        assert!(mf::newer("3.0.1", "3.0"));
        assert!(!mf::newer("3.0.0", "3.0"));
        assert!(!mf::newer("3.0.0", "3.0.1"));
        assert!(!mf::newer("3.0.x", "1.0.0"));
        assert!(mf::parse_version("").is_none() && mf::parse_version("1..2").is_none());
    }

    #[test]
    fn a_manifest_cant_name_a_path() {
        let file = |name: &str| json!({"v": 1, "version": "3.1.0", "files": [{"name": name, "os": "linux", "arch": "x86_64", "role": "engine", "size": 1, "sha256": "a".repeat(64)}]});
        assert!(mf::parse(file("forge").to_string().as_bytes()).is_ok());
        for bad in ["../forge", "a/b", "..\\x", ".hidden", "", MANIFEST_NAME, SIG_NAME, "C:x"] {
            assert!(mf::parse(file(bad).to_string().as_bytes()).is_err(), "{bad}");
        }
        assert!(mf::parse(json!({"v": 1, "version": "3.1.0", "files": []}).to_string().as_bytes()).is_err());
        assert!(mf::parse(json!({"v": 2, "version": "3.1.0", "files": []}).to_string().as_bytes()).is_err());
    }

    #[test]
    fn the_windows_script_quotes_and_always_brings_forge_back() {
        let s = windows_script("C:\\Users\\A B\\100%\\setup.exe", "C:\\Forge\\forge.exe", true, 30);
        let lines: Vec<&str> = s.trim_end().split("\r\n").collect();
        assert_eq!(lines[1], "\"C:\\Users\\A B\\100%%\\setup.exe\" /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /NOCANCEL");
        assert_eq!(lines[2], "ping -n 31 127.0.0.1 >nul");
        assert_eq!(lines[3], "\"C:\\Forge\\forge.exe\" background");
        assert_eq!(lines[4], "start \"\" \"C:\\Forge\\forge.exe\"");
        assert!(!windows_script("a", "b", false, 0).contains("start") && !windows_script("a", "b", false, 0).contains("ping"));
    }

    #[test]
    fn only_the_engine_windows_chose_touches_the_windows_install() {
        let dir = std::env::temp_dir().join(format!("forge-upd-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        std::fs::create_dir_all(&dir).unwrap();
        let me = dir.join("forge");
        std::fs::write(&me, "x").unwrap();
        let me = std::fs::canonicalize(&me).unwrap();
        let cfg = |distro: &str, forge: &str| json!({"wsl": {"distro": distro, "forge": forge}}).to_string().into_bytes();
        assert!(windows_chose_me(&cfg("Ubuntu", me.to_str().unwrap()), "Ubuntu", &me));
        assert!(!windows_chose_me(&cfg("Debian", me.to_str().unwrap()), "Ubuntu", &me), "another distro");
        assert!(!windows_chose_me(&cfg("Ubuntu", "/home/a/.local/share/forge/bin/forge"), "Ubuntu", &me), "another copy");
        assert!(!windows_chose_me(b"{}", "Ubuntu", &me), "Windows runs its own engine");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The full list a release now carries, as `forge-release` describes it.
    fn new_release_list() -> Manifest {
        let names = [
            "forge-3.3.0-android.apk",
            "forge-3.3.0-linux-aarch64.AppImage",
            "forge-3.3.0-linux-x86_64.AppImage",
            "forge-3.3.0-macos-aarch64-app.zip",
            "forge-3.3.0-macos-aarch64.dmg",
            "forge-3.3.0-macos-x86_64-app.zip",
            "forge-3.3.0-macos-x86_64.dmg",
            "forge-3.3.0-windows-x86_64-setup.exe",
            "forge-linux-aarch64",
            "forge-linux-aarch64-window",
            "forge-linux-x86_64",
            "forge-linux-x86_64-window",
            "forge_3.3.0_amd64.deb",
            "forge_3.3.0_arm64.deb",
        ];
        let files = names
            .iter()
            .map(|n| {
                let (os, arch, role) = mf::describe(n, "3.3.0").unwrap_or_else(|| panic!("{n}"));
                FileEntry { name: n.to_string(), os: os.into(), arch: arch.into(), role: role.into(), size: 1000 + n.len() as u64, sha256: "b".repeat(64) }
            })
            .collect();
        // Sorted by name, as forge-release writes it.
        Manifest { v: 1, version: "3.3.0".into(), files }
    }

    #[test]
    fn every_release_file_is_described_and_nothing_else() {
        let m = new_release_list();
        let by = |os: &str, arch: &str, role: &str| m.files.iter().filter(|f| f.os == os && f.arch == arch && f.role == role).count();
        for (os, arch, role) in [("windows", "x86_64", "setup"), ("linux", "x86_64", "window"), ("linux", "x86_64", "engine"), ("linux", "aarch64", "window"), ("linux", "aarch64", "engine"), ("linux", "x86_64", "appimage"), ("linux", "aarch64", "appimage"), ("linux", "x86_64", "deb"), ("linux", "aarch64", "deb"), ("macos", "aarch64", "app"), ("macos", "x86_64", "app"), ("macos", "aarch64", "dmg"), ("macos", "x86_64", "dmg"), ("android", "any", "phone")] {
            assert_eq!(by(os, arch, role), 1, "{os} {arch} {role}");
        }
        for not in ["forge-3.3.0-linux-x86_64.tar.gz", "forge-3.3.0-windows-x86_64.zip", "SHA256SUMS", "forge-3.2.0-macos-aarch64.dmg", "forge-linux-riscv64", "forge_3.3.0_i386.deb", "forge-3.3.0-linux-armv7.AppImage"] {
            assert_eq!(mf::describe(not, "3.3.0"), None, "{not}");
        }
    }

    /// Forge 3.2.x reads the list with `update_manifest::parse` as it is at git HEAD (unchanged: serde without
    /// `deny_unknown_fields`, v 1, safe names, sizes) and picks its file with the `entry` below, copied from HEAD. The
    /// new list must parse and give every 3.2.x computer exactly the file it took before.
    #[test]
    fn a_3_2_reader_takes_the_new_list_and_picks_what_it_did_before() {
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct OldEntry {
            name: String,
            os: String,
            arch: String,
            role: String,
            size: u64,
            sha256: String,
        }
        #[derive(serde::Deserialize)]
        #[allow(dead_code)]
        struct OldList {
            v: u32,
            version: String,
            files: Vec<OldEntry>,
        }
        let bytes = serde_json::to_vec_pretty(&new_release_list()).unwrap();
        let old: OldList = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(old.v, 1);
        let m = mf::parse(&bytes).expect("the 3.2.x rules accept it");
        let old_entry = |os: &str, role: &str, arch: &str| m.files.iter().find(|f| f.os == os && f.role == role && f.arch == arch).map(|f| f.name.clone());
        assert_eq!(old_entry("windows", "setup", "x86_64").as_deref(), Some("forge-3.3.0-windows-x86_64-setup.exe"));
        assert_eq!(old_entry("linux", "window", "x86_64").as_deref(), Some("forge-linux-x86_64-window"), "not the AppImage, though it sorts first");
        assert_eq!(old_entry("linux", "engine", "x86_64").as_deref(), Some("forge-linux-x86_64"));
        let phone = m.files.iter().find(|f| f.os == "android" && f.role == "phone").map(|f| f.name.as_str());
        assert_eq!(phone, Some("forge-3.3.0-android.apk"));
        // The release workflow's own check still finds what it greps for.
        let text = String::from_utf8(bytes).unwrap();
        for want in ["windows-x86_64-setup.exe", "\"role\": \"window\"", "\"role\": \"engine\""] {
            assert!(text.contains(want), "{want}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_appimage_is_kept_and_replaced_by_renames_beside_it() {
        let dir = std::env::temp_dir().join(format!("forge-upd-ai-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        std::fs::create_dir_all(&dir).unwrap();
        let (target, new) = (dir.join("Forge-3.2.4-x86_64.AppImage"), dir.join("new.AppImage"));
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&new, "new").unwrap();
        let previous = keep_copy(&target).unwrap();
        assert_eq!(previous, dir.join("Forge-3.2.4-x86_64.AppImage.previous"));
        swap_in(&new, &target, None).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        assert_eq!(std::fs::read_to_string(&previous).unwrap(), "old");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o755);
        rollback::restore(&target, &previous).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|x| x.file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left.len(), 2, "no temporary files left: {left:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_watcher_is_told_what_to_put_back() {
        let daemon = vec!["daemon".to_string(), "--port".to_string(), "7420".to_string()];
        let (exe, prev, app) = (Path::new("/A/Forge.app/Contents/MacOS/forge"), Path::new("/A/Forge.previous.app"), Path::new("/A/Forge.app"));
        let w = Watcher { runner: Path::new("/A/Forge.previous.app/Contents/MacOS/forge"), exe, previous: prev, bundle: Some(app) };
        let a = watch_args(&w, "7420", "3.3.0", "3.2.4", Path::new("/d/updates/.rollback.json"), 42, &daemon);
        assert_eq!(a[0], "__update-watch");
        let a: Vec<String> = a[1..].iter().map(|x| x.to_string_lossy().into_owned()).collect();
        let p = rollback::parse(&a.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!((p.port, p.want.as_str(), p.from.as_str(), p.old_pid), (7420, "3.3.0", "3.2.4", Some(42)));
        assert_eq!((p.exe.as_deref(), p.previous.as_deref(), p.bundle.as_deref()), (Some(exe), Some(prev), Some(app)));
        assert_eq!(p.daemon_args, daemon);
        let w = Watcher { runner: Path::new("/h/F.AppImage.previous"), exe: Path::new("/h/F.AppImage"), previous: Path::new("/h/F.AppImage.previous"), bundle: None };
        let a = watch_args(&w, "7420", "3.3.0", "3.2.4", Path::new("/m"), 1, &daemon);
        assert!(!a.iter().any(|x| x == "--bundle"));
    }

    fn signed_engine(kind: InstallKind) -> (Engine, PathBuf) {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        let tmp = std::env::temp_dir().join(format!("forge-upd-kind-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        let e = Engine::open(tmp.join("data")).unwrap();
        let doc = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let k = Ed25519KeyPair::from_pkcs8(doc.as_ref()).unwrap();
        *st(&e).test_key.lock().unwrap() = Some(k.public_key().as_ref().to_vec());
        *st(&e).test_own.lock().unwrap() = Some("3.2.4".into());
        *st(&e).test_kind.lock().unwrap() = Some(kind);
        let mut m = new_release_list();
        let dir = root(&e).join("3.3.0");
        std::fs::create_dir_all(&dir).unwrap();
        for f in m.files.iter_mut() {
            let body = vec![1u8; f.size as usize];
            std::fs::write(dir.join(&f.name), &body).unwrap();
            f.sha256 = mf::sha256_of(&body[..]).unwrap().0;
        }
        let bytes = serde_json::to_vec(&m).unwrap();
        std::fs::write(dir.join(MANIFEST_NAME), &bytes).unwrap();
        std::fs::write(dir.join(SIG_NAME), mf::hex(k.sign(&bytes).as_ref())).unwrap();
        (e, tmp)
    }

    #[test]
    fn a_package_install_says_so_once_and_never_tries() {
        let (e, tmp) = signed_engine(InstallKind::LinuxPackage);
        for _ in 0..3 {
            assert!(install(&e, false, false).is_err());
        }
        let v = view(&e);
        assert_eq!(v["state"], "manual");
        assert_eq!(v["newVersion"], "3.3.0");
        assert_eq!(v["error"], "Forge 3.3.0 is out. This Forge was installed as a system package, so it can't replace itself: install the new .deb.");
        assert!(st(&e).applied.lock().unwrap().is_empty());
        assert!(e.store.setting(SETTING_TRIED).is_none_or(|x| x.is_null()), "nothing was tried");
        let said = e.store.events(None, 50).into_iter().filter(|x| x.summary.contains("install the new .deb")).count();
        assert_eq!(said, 1, "said once, not every round");
        drop(e);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn an_appimage_and_a_mac_app_install_their_own_file() {
        let (e, tmp) = signed_engine(InstallKind::AppImage { file: "/h/Forge.AppImage".into(), writable: true });
        install(&e, false, false).unwrap();
        assert_eq!(*st(&e).applied.lock().unwrap(), vec!["3.3.0".to_string()]);
        let set = current(&e, &key(&e).unwrap()).unwrap();
        match plan(&e, &set).unwrap() {
            Plan::Binary { own, target } => {
                assert_eq!(own.name, format!("forge-3.3.0-linux-{}.AppImage", std::env::consts::ARCH));
                assert_eq!(target, PathBuf::from("/h/Forge.AppImage"));
            }
            _ => panic!("not the AppImage plan"),
        }
        *st(&e).test_kind.lock().unwrap() = Some(InstallKind::MacApp { bundle: "/Applications/Forge.app".into(), writable: true });
        match plan(&e, &set).unwrap() {
            Plan::MacApp { zip, bundle } => {
                assert_eq!(zip.name, format!("forge-3.3.0-macos-{}-app.zip", std::env::consts::ARCH));
                assert_eq!(bundle, PathBuf::from("/Applications/Forge.app"));
            }
            _ => panic!("not the macOS plan"),
        }
        *st(&e).test_kind.lock().unwrap() = Some(InstallKind::MacApp { bundle: "/Volumes/Forge 3.2.4/Forge.app".into(), writable: false });
        assert_eq!(plan(&e, &set).err().unwrap(), format!("Forge 3.3.0 is out. {}", kind::MOVE_FIRST));
        drop(e);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_windows_watcher_uses_the_port_the_window_will_start_the_engine_on() {
        let home = std::env::temp_dir().join(format!("forge-winport-{}", std::process::id()));
        let cfg = home.join("AppData/Roaming/Forge");
        std::fs::create_dir_all(&cfg).unwrap();
        let exe = home.join("AppData/Local/Programs/Forge/forge.exe");
        let homes = vec![home.clone()];
        assert_eq!(window_port(&homes, &exe, 7421), 7421, "no client.json: the engine's own port");
        std::fs::write(cfg.join("client.json"), r#"{"port":7422}"#).unwrap();
        assert_eq!(window_port(&homes, &exe, 7421), 7422);
        std::fs::write(cfg.join("client.json"), "{}").unwrap();
        assert_eq!(window_port(&homes, &exe, 7421), crate::api::PORT);
        assert_eq!(window_port(&[], &exe, 7421), 7421);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn two_compiled_keys_are_both_trusted_and_a_missing_current_key_trusts_nothing() {
        let (a, b) = ("11".repeat(32), "22".repeat(32));
        assert_eq!(compiled_keys(Some(&a), None).unwrap().len(), 32);
        assert_eq!(compiled_keys(Some(&a), Some(&b)).unwrap().len(), 64);
        assert_eq!(compiled_keys(Some(&a), Some(&a)).unwrap().len(), 32, "the same key twice is one key");
        assert_eq!(compiled_keys(Some(&a), Some("zz")).unwrap().len(), 32, "a bad next key is ignored");
        assert!(compiled_keys(None, Some(&b)).is_none() && compiled_keys(Some("12"), None).is_none());
    }

    fn note_engine() -> (Engine, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-upd-note-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        let e = Engine::open(tmp.join("data")).unwrap();
        *st(&e).test_own.lock().unwrap() = Some("3.2.4".into());
        std::fs::create_dir_all(root(&e)).unwrap();
        (e, tmp)
    }

    #[test]
    fn a_rollback_note_deletes_only_the_release_folder_it_names() {
        let (e, tmp) = note_engine();
        let canary = tmp.join("data/keep-me");
        std::fs::create_dir_all(&canary).unwrap();
        std::fs::write(canary.join("f"), "x").unwrap();
        let outside = tmp.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("f"), "x").unwrap();
        let mark = root(&e).join(rollback::MARK_NAME);
        // Planted notes: traversal, an absolute path, a note for a version that was never tried, junk.
        for (note, tried) in [
            (json!({"version": "../../keep-me", "from": "3.2.4"}), Some("../../keep-me")),
            (json!({"version": canary.to_string_lossy(), "from": "3.2.4"}), Some(canary.to_str().unwrap())),
            (json!({"version": "../outside"}), Some("3.3.0")),
            (json!({"version": "3.3.0"}), Some("3.9.9")),
            (json!({"version": "3.3.0"}), None),
            (json!({"version": 7}), Some("3.3.0")),
        ] {
            std::fs::write(&mark, note.to_string()).unwrap();
            assert_eq!(take_rollback_note(&e, tried), None, "{note}");
            assert!(canary.join("f").exists() && outside.join("f").exists(), "{note}");
            assert!(!mark.exists(), "the planted note is consumed");
        }
        // A real note for the version this engine tried removes that folder, and nothing else.
        let rel = root(&e).join("3.3.0");
        std::fs::create_dir_all(&rel).unwrap();
        std::fs::write(rel.join("f"), "x").unwrap();
        std::fs::write(&mark, json!({"version": "3.3.0", "from": "3.2.4", "why": "didn't start", "at": 5}).to_string()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&mark, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert_eq!(take_rollback_note(&e, Some("3.3.0")).as_deref(), Some("3.3.0"));
        assert!(!rel.exists() && canary.join("f").exists());
        drop(e);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[cfg(unix)]
    #[test]
    fn a_rollback_note_that_others_could_write_or_that_is_a_link_is_not_believed() {
        use std::os::unix::fs::PermissionsExt;
        let (e, tmp) = note_engine();
        let mark = root(&e).join(rollback::MARK_NAME);
        let good = json!({"version": "3.3.0", "from": "3.2.4"}).to_string();
        std::fs::write(&mark, &good).unwrap();
        std::fs::set_permissions(&mark, std::fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(take_rollback_note(&e, Some("3.3.0")), None, "world-writable");
        let real = tmp.join("real.json");
        std::fs::write(&real, &good).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&real, &mark).unwrap();
        assert_eq!(take_rollback_note(&e, Some("3.3.0")), None, "a link");
        // A release folder that is a link is unlinked, not followed.
        let target = tmp.join("elsewhere");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("f"), "x").unwrap();
        std::os::unix::fs::symlink(&target, root(&e).join("3.3.0")).unwrap();
        remove_release_dir(&e, "3.3.0");
        assert!(target.join("f").exists() && !root(&e).join("3.3.0").exists());
        drop(e);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_swapped_installer_is_caught_by_the_check_right_before_it_runs() {
        let tmp = std::env::temp_dir().join(format!("forge-upd-swap-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        std::fs::create_dir_all(&tmp).unwrap();
        let (good, evil) = (tmp.join("setup.exe"), b"evil".to_vec());
        std::fs::write(&good, b"good").unwrap();
        let f = FileEntry { name: "setup.exe".into(), os: "windows".into(), arch: "x86_64".into(), role: "setup".into(), size: 4, sha256: mf::sha256_of(&b"good"[..]).unwrap().0 };
        assert!(check_file(&good, &f).is_ok());
        std::fs::write(&good, evil).unwrap();
        assert!(check_file(&good, &f).unwrap_err().contains("checksum"));
        #[cfg(unix)]
        {
            let (src, target) = (tmp.join("src"), tmp.join("target"));
            std::fs::write(&target, "old").unwrap();
            std::fs::write(&src, "evil").unwrap();
            assert!(swap_in(&src, &target, Some(&f)).is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "old", "nothing was put in place");
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn wsl_paths_become_windows_paths() {
        assert_eq!(windows_path(Path::new("/mnt/c/Users/A B/x.cmd")).as_deref(), Some("C:\\Users\\A B\\x.cmd"));
        assert_eq!(windows_path(Path::new("/home/a/x")), None);
    }
}
