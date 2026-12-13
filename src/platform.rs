//! Everything that differs between Windows, macOS and Linux lives here, so the rest of Forge never asks which OS it
//! is on. Each OS gets its own native calls. The one bridge: an engine running inside WSL (the Windows window can put
//! it there) opens URLs, folders and terminals on the Windows desktop, where the user is.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Where Forge keeps its database, logs and settings.
/// Windows `%APPDATA%\Forge`, macOS `~/Library/Application Support/Forge`, Linux `$XDG_DATA_HOME/forge`.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("FORGE_HOME") {
        return PathBuf::from(dir);
    }
    let base = dirs::data_dir().unwrap_or_else(|| home().join(".forge"));
    base.join(if cfg!(target_os = "linux") { "forge" } else { "Forge" })
}

pub fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

/// Default project roots: `~/projects/personal` and `~/projects/work` on every OS.
pub fn default_roots() -> Vec<(String, PathBuf)> {
    let p = home().join("projects");
    vec![("personal".into(), p.join("personal")), ("work".into(), p.join("work"))]
}

/// The usual places people keep code, relative to home, on this OS (each is only used when it exists).
/// macOS never gets `~/Documents`, `~/Desktop` or `~/Downloads` here: touching them asks for a permission.
pub fn common_code_dirs() -> Vec<&'static str> {
    let mut v = vec!["projects", "code", "Code", "dev", "src", "repos", "git", "work", "workspace", "workspaces", "sites", "IdeaProjects", "PycharmProjects", "WebstormProjects", "GolandProjects"];
    if cfg!(target_os = "macos") {
        v.extend(["Developer", "Sites"]);
    }
    if cfg!(windows) {
        v.extend(["source/repos", "Documents/GitHub"]);
    }
    v
}

/// Folders synced by OneDrive, iCloud, Dropbox or Google Drive: reading them can download every file.
pub fn is_cloud_synced(path: &Path) -> bool {
    path.components().any(|c| {
        let n = c.as_os_str().to_string_lossy();
        n.starts_with("OneDrive") || n == "iCloud Drive" || n == "Mobile Documents" || n == "Dropbox" || n.starts_with("Google Drive") || n == "CloudStorage"
    })
}

pub const OS: &str = if cfg!(windows) {
    "windows"
} else if cfg!(target_os = "macos") {
    "macos"
} else {
    "linux"
};

/// A command line run through the user's shell, so `npm run dev`, `&&` and env expansion work as typed.
/// Unix uses a login shell (`$SHELL -lc`) so PATH from mise, nvm, asdf, Homebrew is present even when Forge was
/// launched from a desktop icon. Windows uses `cmd /C`.
pub fn shell(cmdline: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new(std::env::var_os("COMSPEC").unwrap_or_else(|| "cmd.exe".into()));
        // raw_arg: cmd.exe does its own quote parsing, Rust's escaping would break `"a b" && c`.
        c.arg("/D").arg("/S").arg("/C").raw_arg(format!("\"{cmdline}\""));
        c
    }
    #[cfg(unix)]
    {
        let sh = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let mut c = Command::new(sh);
        c.arg("-lc").arg(cmdline);
        c
    }
}

/// [`shell`] for a one-off run in `cwd` (an install, a check, a build, a deploy step), with the same Windows rules a
/// service gets (see `command.rs`): leading `NAME=value` pairs go into the process environment, a command written for
/// a Unix shell runs in Git Bash when there is one, and when it can't run at all the error says why and what to do.
/// Linux and macOS: exactly [`shell`]. `cwd` only decides which `./x.sh` files exist; the caller still sets the
/// working folder. The `NAME=value` pairs are set here, so variables the caller sets afterwards with the same name win.
pub fn shell_for(cmdline: &str, cwd: &Path) -> Result<Command, String> {
    shell_via(cmdline, cfg!(windows), cwd, &mut find_posix_shell)
}

fn shell_via(cmdline: &str, windows: bool, cwd: &Path, find: &mut dyn FnMut() -> Option<PathBuf>) -> Result<Command, String> {
    use crate::command::{self, Launch};
    let mut posix: Option<PathBuf> = None;
    let plan = command::launch(cmdline, windows, &|p| cwd.join(p).is_file(), &mut || {
        posix = find();
        posix.is_some()
    });
    let mut c = match plan {
        Launch::Shell { line, vars } => {
            let mut c = shell(&line);
            c.envs(vars);
            c
        }
        Launch::Posix { line, .. } => posix_shell(&posix.unwrap_or_default(), &line),
        Launch::Fail(why) => return Err(why),
    };
    if let Some(p) = path_with_tool_dirs(None) {
        c.env("PATH", p);
    }
    Ok(c)
}

/// A supervised child: its whole process tree can be stopped, not only the shell that started it.
/// Unix: own session (setsid), so `kill(-pgid)` reaches `npm`, `node`, `vite` and their children.
/// Windows: a Job Object with kill-on-close, so nothing outlives the job.
pub struct Tree {
    pub child: Child,
    #[cfg(windows)]
    job: isize,
}

/// Set (to anything) in a command's environment: the process ends when the engine does (Linux: the kernel's
/// parent-death signal, so a killed engine leaves no public link behind). Share processes carry it.
pub const DIE_WITH_PARENT: &str = "FORGE_DIE_WITH_PARENT";

/// Linux: a spawn on a thread that lives as long as the engine. The parent-death signal follows the thread that
/// forked, and a pool thread can end long before the engine does.
#[cfg(target_os = "linux")]
fn spawn_on_keeper(cmd: Command) -> std::io::Result<Child> {
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Mutex, OnceLock};
    type Job = (Command, Sender<std::io::Result<Child>>);
    static KEEPER: OnceLock<Mutex<Sender<Job>>> = OnceLock::new();
    let tx = KEEPER.get_or_init(|| {
        let (tx, rx) = channel::<Job>();
        let _ = std::thread::Builder::new().name("spawn-keeper".into()).spawn(move || {
            for (mut c, back) in rx {
                let _ = back.send(c.spawn());
            }
        });
        Mutex::new(tx)
    });
    let (back, got) = channel();
    tx.lock().unwrap_or_else(|e| e.into_inner()).send((cmd, back)).map_err(|_| std::io::Error::other("the spawn thread ended"))?;
    got.recv().map_err(|_| std::io::Error::other("the spawn thread ended"))?
}

pub fn spawn_tree(mut cmd: Command) -> std::io::Result<Tree> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg_attr(not(unix), allow(unused_variables))]
    let die_with_parent = cmd.get_envs().any(|(k, v)| k == DIE_WITH_PARENT && v.is_some());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        let parent = libc::getpid();
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            #[cfg(target_os = "linux")]
            if die_with_parent {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong);
                // The engine may have gone between the fork and here.
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
            }
            let _ = (die_with_parent, parent);
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    #[cfg(target_os = "linux")]
    let child = if die_with_parent { spawn_on_keeper(cmd)? } else { cmd.spawn()? };
    #[cfg(not(target_os = "linux"))]
    let child = cmd.spawn()?;
    #[cfg(windows)]
    let tree = Tree { job: win::job_for(&child), child };
    #[cfg(unix)]
    let tree = Tree { child };
    Ok(tree)
}

impl Tree {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Polite stop, then force after `grace`.
    pub fn stop(&mut self, grace: Duration) {
        #[cfg(unix)]
        unsafe {
            let pg = -(self.child.id() as i32);
            libc::kill(pg, libc::SIGTERM);
            let end = Instant::now() + grace;
            while Instant::now() < end {
                if matches!(self.child.try_wait(), Ok(Some(_))) && libc::kill(pg, 0) != 0 {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            libc::kill(pg, libc::SIGKILL);
        }
        #[cfg(windows)]
        {
            // Ctrl+Break to the group lets Node/Python flush; then the job kills whatever is left.
            // Not sent (Forge has its own console): nothing would ever arrive, so don't sit out the grace.
            let end = Instant::now() + if win::ctrl_break(self.child.id()) { grace } else { Duration::ZERO };
            while Instant::now() < end {
                if matches!(self.child.try_wait(), Ok(Some(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            win::kill_job(self.job);
        }
        let _ = self.child.wait();
    }
}

#[cfg(windows)]
impl Drop for Tree {
    fn drop(&mut self) {
        win::close(self.job);
    }
}

#[cfg(windows)]
mod win {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Console::{
        AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
        SetConsoleCtrlHandler, SetStdHandle,
    };
    use windows_sys::Win32::System::JobObjects::*;

    pub fn job_for(child: &std::process::Child) -> isize {
        job_for_handle(child.as_raw_handle() as HANDLE)
    }
    /// A kill-on-close Job Object holding that process (and everything it starts).
    pub fn job_for_handle(process: HANDLE) -> isize {
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return 0;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            AssignProcessToJobObject(job, process);
            job as isize
        }
    }
    /// One console at a time: attaching is process-wide.
    static CONSOLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// While Forge sits on a child's console, a stray Ctrl+Break must not end Forge.
    unsafe extern "system" fn swallow(_ctrl: u32) -> windows_sys::core::BOOL {
        1
    }

    /// Ctrl+Break to the child's process group, so Node, Python, Go... can shut down cleanly. The child has its own
    /// hidden console (`CREATE_NO_WINDOW`), and the event only reaches processes on the sender's console: Forge
    /// (which has none: the window and the background engine are detached) briefly attaches to the child's console,
    /// sends it, and lets go. When Forge has a console of its own (`forge daemon` typed in a terminal) attaching fails
    /// and this returns false: the caller stops the tree at once instead. True when the event was sent.
    pub fn ctrl_break(pid: u32) -> bool {
        let _one = CONSOLE.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            if AttachConsole(pid) == 0 {
                return false;
            }
            let std = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|k| (k, GetStdHandle(k)));
            SetConsoleCtrlHandler(Some(swallow), 1);
            let sent = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid) != 0;
            // The event is handled on a thread the console starts in each process; give ours a moment before
            // letting go of the console and the handler.
            std::thread::sleep(std::time::Duration::from_millis(50));
            FreeConsole();
            for (k, h) in std {
                SetStdHandle(k, h);
            }
            SetConsoleCtrlHandler(Some(swallow), 0);
            sent
        }
    }
    pub fn kill_job(job: isize) {
        if job != 0 {
            unsafe {
                TerminateJobObject(job as HANDLE, 1);
            }
        }
    }
    pub fn close(job: isize) {
        if job != 0 {
            unsafe {
                CloseHandle(job as HANDLE);
            }
        }
    }
}

/// Find an executable on PATH. Linux and macOS: exactly as before track P2 ([`which_unix`]). Windows: honours PATHEXT,
/// the folders of mise, Volta, nvm-windows, fnm, Scoop, pnpm, bun, cargo, go and uv count too (services get them on
/// their PATH, see [`path_with_tool_dirs`]), and a name with a folder in it (`.\bin\x`, `C:\x\y.exe`) is checked
/// as it is.
pub fn which(bin: &str) -> Option<PathBuf> {
    if cfg!(windows) { which_windows(bin) } else { which_unix(bin, std::env::var_os("PATH")) }
}

/// Every PATH entry joined with `bin` (an empty entry is the current folder, an absolute `bin` wins over the entry),
/// first file found. No PATH: nothing.
#[cfg_attr(windows, allow(dead_code))]
fn which_unix(bin: &str, path: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = path?;
    for dir in std::env::split_paths(&path) {
        let p = dir.join(bin);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

#[cfg_attr(not(windows), allow(dead_code))]
fn which_windows(bin: &str) -> Option<PathBuf> {
    if bin.is_empty() {
        return None;
    }
    let exts = pathext(std::env::var("PATHEXT").ok().as_deref());
    let with_ext = |p: PathBuf| exts.iter().map(|e| PathBuf::from(format!("{}{e}", p.display()))).find(|c| c.is_file());
    if bin.contains(['/', '\\']) {
        return with_ext(PathBuf::from(bin));
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    dirs.extend(tool_dirs(&|k| std::env::var(k).ok()).into_iter().map(PathBuf::from));
    dirs.into_iter().filter(|d| !d.as_os_str().is_empty()).find_map(|d| with_ext(d.join(bin)))
}

/// PATHEXT as lower-case extensions to try, then the bare name (a name that already has its extension).
fn pathext(v: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = v
        .unwrap_or(".COM;.EXE;.BAT;.CMD")
        .split(';')
        .map(|e| e.trim().to_ascii_lowercase())
        .filter(|e| e.starts_with('.') && e.len() > 1)
        .collect();
    if out.is_empty() {
        out = [".com", ".exe", ".bat", ".cmd"].map(String::from).to_vec();
    }
    out.push(String::new());
    out
}

/// `a` + `\\` + `b` for Windows paths held as text (pure, so the rules are tested on every OS).
fn win_join(a: &str, b: &str) -> String {
    format!("{}\\{b}", a.trim_end_matches(['\\', '/']))
}

/// The folder of a Windows path held as text.
fn win_parent(p: &str) -> Option<&str> {
    p.trim_end_matches(['\\', '/']).rsplit_once(['\\', '/']).map(|x| x.0)
}

/// Windows folders where version managers and installers put programs, often without adding them to PATH (mise
/// shims, Volta, nvm-windows' `NVM_SYMLINK`, fnm's default, Scoop shims, pnpm, bun, cargo, go, uv / pipx).
/// `var` reads an environment variable (pure).
pub fn tool_dirs(var: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let v = |k: &str| var(k).filter(|x| !x.trim().is_empty());
    let mut out = vec![];
    if let Some(l) = v("LOCALAPPDATA") {
        out.push(win_join(&l, "mise\\shims"));
        out.push(win_join(&l, "Volta\\bin"));
    }
    if let Some(d) = v("MISE_DATA_DIR") {
        out.push(win_join(&d, "shims"));
    }
    if let Some(d) = v("VOLTA_HOME") {
        out.push(win_join(&d, "bin"));
    }
    if let Some(d) = v("NVM_SYMLINK") {
        out.push(d);
    }
    if let Some(d) = v("FNM_DIR") {
        out.push(win_join(&d, "aliases\\default"));
    } else if let Some(a) = v("APPDATA") {
        out.push(win_join(&a, "fnm\\aliases\\default"));
    }
    if let Some(d) = v("PNPM_HOME") {
        out.push(d);
    } else if let Some(l) = v("LOCALAPPDATA") {
        out.push(win_join(&l, "pnpm"));
    }
    let scoop = v("SCOOP").or_else(|| v("USERPROFILE").map(|h| win_join(&h, "scoop")));
    if let Some(sc) = scoop {
        out.push(win_join(&sc, "shims"));
    }
    if let Some(h) = v("USERPROFILE") {
        for d in [".bun\\bin", ".cargo\\bin", "go\\bin", ".local\\bin"] {
            out.push(win_join(&h, d));
        }
    }
    if let Some(a) = v("APPDATA") {
        out.push(win_join(&a, "npm"));
    }
    out
}

/// The PATH a service gets on Windows: `current` plus the [`tool_dirs`] that exist and aren't on it yet (at the end,
/// so the person's own order wins). `None` when nothing is missing. Linux and macOS: always `None` (their login shell
/// sets PATH up).
pub fn path_with_tool_dirs(current: Option<&str>) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let cur = current.map(String::from).or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
    let norm = |p: &str| p.trim().trim_matches('"').trim_end_matches(['\\', '/']).to_ascii_lowercase();
    let have: Vec<String> = cur.split(';').map(norm).collect();
    let add: Vec<String> = tool_dirs(&|k| std::env::var(k).ok()).into_iter().filter(|d| !have.contains(&norm(d)) && Path::new(d).is_dir()).collect();
    if add.is_empty() {
        return None;
    }
    Some([cur.trim_end_matches(';').to_string(), add.join(";")].iter().filter(|x| !x.is_empty()).cloned().collect::<Vec<_>>().join(";"))
}

/// `bash.exe` in `System32` (or the Store alias in `WindowsApps`) is the WSL launcher: another filesystem and
/// another environment. Never used to run a Windows project's command.
pub fn is_wsl_launcher(p: &str) -> bool {
    let l = p.replace('/', "\\").to_ascii_lowercase();
    l.contains("\\windows\\system32\\") || l.contains("\\windows\\sysnative\\") || l.contains("\\windows\\syswow64\\") || l.contains("\\windowsapps\\")
}

/// Where a POSIX shell for Windows commands may be, best first (pure): `FORGE_BASH`, Git for Windows (Program Files,
/// per-user install, next to the `git.exe` found on PATH, Scoop, Chocolatey's portable git), then MSYS2, then any other
/// `bash.exe` on PATH (`path_bash`). WSL's launcher is never one of them.
pub fn posix_shell_candidates(var: &dyn Fn(&str) -> Option<String>, git: Option<&str>, path_bash: &[String]) -> Vec<String> {
    let v = |k: &str| var(k).filter(|x| !x.trim().is_empty());
    let mut out: Vec<String> = vec![];
    let git_root = |out: &mut Vec<String>, root: &str| {
        out.push(win_join(root, "bin\\bash.exe"));
        out.push(win_join(root, "usr\\bin\\bash.exe"));
    };
    if let Some(b) = v("FORGE_BASH") {
        out.push(b);
    }
    for k in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(pf) = v(k) {
            git_root(&mut out, &win_join(&pf, "Git"));
        }
    }
    if let Some(l) = v("LOCALAPPDATA") {
        git_root(&mut out, &win_join(&l, "Programs\\Git"));
    }
    if let Some(g) = git {
        let l = g.replace('/', "\\").to_ascii_lowercase();
        let up = |n: usize| (0..n).try_fold(g, |p, _| win_parent(p));
        if l.contains("\\scoop\\shims\\") {
            if let Some(sc) = up(2) {
                git_root(&mut out, &win_join(sc, "apps\\git\\current"));
            }
        } else if l.ends_with("\\mingw64\\bin\\git.exe") || l.ends_with("\\mingw32\\bin\\git.exe") {
            if let Some(r) = up(3) {
                git_root(&mut out, r);
            }
        } else if (l.ends_with("\\cmd\\git.exe") || l.ends_with("\\bin\\git.exe"))
            && let Some(r) = up(2)
        {
            git_root(&mut out, r);
        }
    }
    let scoop = v("SCOOP").or_else(|| v("USERPROFILE").map(|h| win_join(&h, "scoop")));
    let scoop_global = v("SCOOP_GLOBAL").or_else(|| v("ProgramData").map(|d| win_join(&d, "scoop")));
    for sc in scoop.iter().chain(scoop_global.iter()) {
        git_root(&mut out, &win_join(sc, "apps\\git\\current"));
    }
    let tools = v("ChocolateyToolsLocation").unwrap_or_else(|| "C:\\tools".into());
    git_root(&mut out, &win_join(&tools, "git"));
    // MSYS2.
    for root in ["C:\\msys64".to_string(), "C:\\msys32".into(), win_join(&tools, "msys64")] {
        out.push(win_join(&root, "usr\\bin\\bash.exe"));
    }
    for sc in scoop.iter() {
        out.push(win_join(sc, "apps\\msys2\\current\\usr\\bin\\bash.exe"));
    }
    out.extend(path_bash.iter().cloned());
    let mut seen = std::collections::HashSet::new();
    out.retain(|p| !is_wsl_launcher(p) && seen.insert(p.to_ascii_lowercase()));
    out
}

/// A POSIX shell to run Windows commands that need one (Git Bash first), or `None`. Always `None` off Windows, where
/// every command already runs in the login shell.
pub fn find_posix_shell() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let path: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
    let on_path = |name: &str| path.iter().map(|d| d.join(name)).filter(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>();
    let git = on_path("git.exe").into_iter().next();
    let bash = on_path("bash.exe");
    posix_shell_candidates(&|k| std::env::var(k).ok(), git.as_deref(), &bash).into_iter().map(PathBuf::from).find(|p| p.is_file())
}

/// One argument for a Windows program's command line, always quoted (MSVC rules; the MSYS runtime reads them the same
/// way, and a quoted argument is never glob-expanded by it).
pub fn msvc_quote(s: &str) -> String {
    let mut out = String::from("\"");
    let mut bs = 0;
    for c in s.chars() {
        match c {
            '\\' => bs += 1,
            '"' => {
                out.push_str(&"\\".repeat(bs * 2 + 1));
                out.push('"');
                bs = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(bs));
                out.push(c);
                bs = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(bs * 2));
    out.push('"');
    out
}

/// `<posix shell> -lc "<line>"`: a login shell, like `$SHELL -lc` on Linux and macOS. Its profile must not move to
/// the home folder (`CHERE_INVOKING`), and MSYS2 keeps the Windows PATH (`MSYS2_PATH_TYPE=inherit`; Git Bash does
/// already). Start it with [`spawn_tree`] like any other command.
pub fn posix_shell(shell: &Path, line: &str) -> Command {
    let mut c = Command::new(shell);
    c.arg("-lc");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.raw_arg(msvc_quote(line));
    }
    #[cfg(not(windows))]
    c.arg(line);
    c.env("CHERE_INVOKING", "1");
    if std::env::var_os("MSYS2_PATH_TYPE").is_none() {
        c.env("MSYS2_PATH_TYPE", "inherit");
    }
    c
}

/// True inside a WSL distro.
pub fn in_wsl() -> bool {
    cfg!(target_os = "linux") && std::env::var_os("WSL_DISTRO_NAME").is_some()
}

/// A Linux path as Windows sees it (`\\wsl.localhost\Ubuntu\home\...`), via `wslpath`.
pub fn windows_path(p: &str) -> Option<String> {
    let out = Command::new("wslpath").arg("-w").arg(p).stderr(Stdio::null()).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// Open a URL or file with whatever this OS uses by default.
pub fn open(target: &str) -> std::io::Result<()> {
    if in_wsl() && which("explorer.exe").is_some() {
        let t = if target.contains("://") { target.to_string() } else { windows_path(target).unwrap_or_else(|| target.to_string()) };
        return Command::new("explorer.exe").arg(t).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ());
    }
    let mut c = if cfg!(windows) {
        let mut c = Command::new("explorer.exe");
        c.arg(target);
        c
    } else if cfg!(target_os = "macos") {
        let mut c = Command::new("open");
        c.arg(target);
        c
    } else {
        let mut c = Command::new("xdg-open");
        c.arg(target);
        c
    };
    c.stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ())
}

/// The editor's program and the arguments before the path, when it can be found: the setting on `PATH` (`zed` also
/// as `zeditor`), or Zed's app on macOS.
fn editor_program(editor: &str) -> Option<(PathBuf, Vec<&'static str>)> {
    let bin = if editor.is_empty() { "zed" } else { editor };
    if let Some(p) = which(bin).or_else(|| if bin == "zed" { which("zeditor") } else { None }) {
        return Some((p, vec![]));
    }
    (cfg!(target_os = "macos") && bin == "zed").then(|| (PathBuf::from("open"), vec!["-a", "Zed"]))
}

/// Open a folder in Zed (or the editor the user set). No editor found is an error, never the OS opener
/// (REVIEW-4 V2). The folder must be a plain folder now (`plain_folder`).
pub fn open_in_editor(editor: &str, dir: &Path) -> std::io::Result<()> {
    let dir = plain_folder(dir)?;
    open_file_in_editor(editor, &dir)
}

/// macOS package types: a folder with one of these endings is a program or a document `open` runs.
const PACKAGE_ENDINGS: &[&str] = &[".app", ".bundle", ".command", ".workflow", ".action", ".framework", ".plugin", ".prefpane", ".saver", ".appex", ".kext", ".pkg", ".mpkg", ".scpt", ".scptd", ".terminal", ".tool"];

/// A component of `path` names a macOS package (`Tool.app`, `run.command`): the folder is itself something `open`
/// would run.
pub fn package_component(path: &Path) -> bool {
    path.components().any(|c| {
        let s = c.as_os_str().to_string_lossy().to_ascii_lowercase();
        PACKAGE_ENDINGS.iter().any(|x| s.ends_with(x))
    })
}

/// The project's stored path, checked now, before anything hands it to the desktop (REVIEW-4 V2): a real folder
/// (not a link, not a file put where the folder was), and on macOS not a package. Gives the canonical path.
pub fn plain_folder(path: &Path) -> std::io::Result<PathBuf> {
    let refuse = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{} {why}", path.display()));
    let meta = std::fs::symlink_metadata(path).map_err(|_| refuse("isn't there any more"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(refuse("isn't a plain folder any more, so Forge won't open it"));
    }
    let real = path.canonicalize().map_err(|_| refuse("isn't there any more"))?;
    if !std::fs::metadata(&real).map(|m| m.is_dir()).unwrap_or(false) {
        return Err(refuse("isn't a plain folder any more, so Forge won't open it"));
    }
    if cfg!(target_os = "macos") && package_component(&real) {
        return Err(refuse("is an app or package on macOS, so Forge won't open it"));
    }
    Ok(real)
}

/// Shows a project's folder in the file manager: only a plain folder (`plain_folder`), handed over with a trailing
/// separator so the opener can only take it as a folder.
pub fn open_folder(dir: &Path) -> std::io::Result<()> {
    let real = plain_folder(dir)?;
    let full = real.to_string_lossy().to_string();
    // Explorer doesn't take Windows' `\\?\` form of a canonical path.
    let mut s = match full.strip_prefix("\\\\?\\UNC\\") {
        Some(r) => format!("\\\\{r}"),
        None => full.strip_prefix("\\\\?\\").unwrap_or(&full).to_string(),
    };
    if in_wsl() && which("explorer.exe").is_some() {
        let mut w = windows_path(&s).ok_or_else(|| std::io::Error::other("Forge couldn't name the folder for Windows"))?;
        if !w.ends_with('\\') {
            w.push('\\');
        }
        return Command::new("explorer.exe").arg(w).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ());
    }
    let sep = std::path::MAIN_SEPARATOR;
    if !s.ends_with(sep) {
        s.push(sep);
    }
    open(&s)
}

/// Open one file in the person's editor. Never the OS opener: that runs a file's default action (a `.cmd`, `.lnk`,
/// `.command`) rather than editing it (REVIEW-3 T1). No editor found is an error.
pub fn open_file_in_editor(editor: &str, file: &Path) -> std::io::Result<()> {
    match editor_program(editor) {
        Some((p, pre)) => Command::new(p).args(pre).arg(file).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ()),
        None => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("Forge can't find your editor `{}`. Set it in Settings, or install it so its command is on the PATH.", if editor.is_empty() { "zed" } else { editor }),
        )),
    }
}

/// Open a terminal window in `dir`.
pub fn open_terminal(dir: &Path) -> std::io::Result<()> {
    if cfg!(windows) {
        if which("wt").is_some() {
            return Command::new("wt").arg("-d").arg(dir).spawn().map(|_| ());
        }
        return Command::new("cmd").args(["/C", "start", "cmd", "/K", "cd", "/d"]).arg(dir).spawn().map(|_| ());
    }
    if cfg!(target_os = "macos") {
        let (prog, args) = mac_open_dir_argv(pick_mac_terminal(std::env::var("FORGE_TERMINAL").ok().as_deref(), &mac_app_installed), &dir.to_string_lossy());
        return Command::new(prog).args(args).spawn().map(|_| ());
    }
    if in_wsl()
        && which("wt.exe").is_some()
        && let Ok(distro) = std::env::var("WSL_DISTRO_NAME")
    {
        return Command::new("wt.exe").args(["-w", "0", "nt", "wsl.exe", "-d", &distro, "--cd"]).arg(wt_arg(&dir.to_string_lossy())).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ());
    }
    for t in ["x-terminal-emulator", "gnome-terminal", "konsole", "kitty", "alacritty", "wezterm", "xterm"] {
        if which(t).is_some() {
            let mut c = Command::new(t);
            c.current_dir(dir);
            return c.spawn().map(|_| ());
        }
    }
    Err(std::io::Error::other("no terminal emulator found"))
}

/// Linux terminal emulators, best first, with what goes before the command they run.
pub const TERMINALS: &[(&str, &[&str])] = &[
    ("x-terminal-emulator", &["-e"]),
    ("gnome-terminal", &["--"]),
    ("konsole", &["-e"]),
    ("xfce4-terminal", &["-x"]),
    ("kitty", &[]),
    ("alacritty", &["-e"]),
    ("wezterm", &["start", "--"]),
    ("foot", &[]),
    ("xterm", &["-e"]),
];

/// Which kind of terminal window opens a script here.
#[derive(Clone, Copy, Debug)]
pub enum Term<'a> {
    /// `wt` (Windows Terminal) present or not.
    Windows { wt: bool },
    Mac(MacTerm),
    /// Inside WSL: a Windows Terminal tab into this distro.
    Wsl { distro: &'a str },
    Linux { term: &'a str, pre: &'a [&'a str] },
}

/// A Linux desktop to open windows on (an SSH or headless session has none: a terminal would die at once).
pub fn has_display() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|k| std::env::var_os(k).is_some_and(|v| !v.is_empty()))
}

/// Windows Terminal reads `;` as "next command": escape it in every argument it gets.
fn wt_arg(s: &str) -> String {
    s.replace(';', "\\;")
}

/// Program and arguments that open a window running `script` (pure). Windows: `.ps1` runs in PowerShell, anything
/// else in cmd. `title` must be a fixed text with a space (cmd's `start` takes a quoted first argument as the title,
/// and expands `%VAR%` in it). No starting folder is passed: the scripts change folder themselves.
pub fn terminal_script_argv(t: Term, _dir: &Path, title: &str, script: &Path) -> (String, Vec<String>) {
    let sc = script.to_string_lossy().into_owned();
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    match t {
        Term::Windows { wt } => {
            let run = if sc.to_ascii_lowercase().ends_with(".ps1") { v(&["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &sc]) } else { v(&["cmd", "/K", &sc]) };
            if wt {
                ("wt".into(), [v(&["-w", "0", "nt", "--title", title]), run].concat().iter().map(|a| wt_arg(a)).collect())
            } else {
                ("cmd".into(), [v(&["/C", "start", title]), run].concat())
            }
        }
        Term::Mac(m) => mac_terminal_argv(m, &sc),
        Term::Wsl { distro } => ("wt.exe".into(), v(&["-w", "0", "nt", "--title", title, "wsl.exe", "-d", distro, "--", "sh", &sc]).iter().map(|a| wt_arg(a)).collect()),
        Term::Linux { term, pre } => (term.into(), [v(pre), v(&["sh", &sc])].concat()),
    }
}

/// Opens a terminal window in `dir` that runs `script` (sh on Linux / macOS / WSL; .ps1 or .cmd on Windows). Inside
/// WSL the window opens on the Windows desktop through Windows Terminal, so no Linux terminal emulator is needed.
pub fn open_terminal_script(dir: &Path, title: &str, script: &Path) -> std::io::Result<()> {
    let distro = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
    let t = if cfg!(windows) {
        Term::Windows { wt: which("wt").is_some() }
    } else if cfg!(target_os = "macos") {
        Term::Mac(pick_mac_terminal(std::env::var("FORGE_TERMINAL").ok().as_deref(), &mac_app_installed))
    } else if in_wsl() && which("wt.exe").is_some() && !distro.is_empty() {
        Term::Wsl { distro: &distro }
    } else if !has_display() {
        return Err(std::io::Error::other("no desktop to open a window on"));
    } else {
        match TERMINALS.iter().find(|(t, _)| which(t).is_some()) {
            Some((term, pre)) => Term::Linux { term, pre },
            None => return Err(std::io::Error::other("no terminal emulator found")),
        }
    };
    // `cmd /C start` parses the line itself: a path with `&`, `^`, `%`... (a user name) would run as a command.
    if matches!(t, Term::Windows { wt: false }) && script.to_string_lossy().chars().any(|c| "&|<>^%!\"".contains(c)) {
        return Err(std::io::Error::other("this folder's name has characters the Windows console can't open safely; install Windows Terminal"));
    }
    let mac = if let Term::Mac(m) = t { Some(m.app()) } else { None };
    let (prog, args) = terminal_script_argv(t, dir, title, script);
    if let Some(app) = mac {
        // The first time, macOS asks "Forge wants to control Terminal" (iTerm): wait for the answer (or 90 s), so a
        // "Don't Allow" says what to do instead of nothing opening. `open` answers at once.
        let mut child = Command::new(prog).args(args).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn()?;
        let until = std::time::Instant::now() + Duration::from_secs(90);
        while std::time::Instant::now() < until {
            if let Some(st) = child.try_wait()? {
                let mut err = String::new();
                if let Some(mut e) = child.stderr.take() {
                    let _ = std::io::Read::read_to_string(&mut e, &mut err);
                }
                return if st.success() { Ok(()) } else { Err(std::io::Error::other(mac_terminal_error_for(app, &err))) };
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        return Ok(());
    }
    Command::new(prog).args(args).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ())
}

/// Program and arguments that open a window on Windows running `script` (a Linux path) with `/bin/sh -l` in a WSL
/// distro, starting in `cwd` (a Linux path). Windows Terminal when there (`;` escaped), else a plain console
/// (`conhost`, which doesn't parse the line like `cmd /C start` would). `wsl.exe --exec`: no Linux shell in between.
pub fn wsl_terminal_argv(wt: bool, title: &str, distro: &str, cwd: &str, script: &str) -> (String, Vec<String>) {
    let run: Vec<String> = ["wsl.exe", "-d", distro, "--cd", cwd, "--exec", "/bin/sh", "-l", script].iter().map(|s| s.to_string()).collect();
    if wt {
        let head = ["-w", "0", "nt", "--title", title].into_iter().map(|s| s.to_string());
        ("wt".into(), head.chain(run).map(|a| wt_arg(&a)).collect())
    } else {
        ("conhost.exe".into(), run)
    }
}

/// Opens a window on Windows that runs a sh script inside a WSL distro (Claude Code installed only in WSL).
pub fn open_wsl_terminal(dir: &Path, title: &str, distro: &str, cwd: &str, script: &str) -> std::io::Result<()> {
    if !cfg!(windows) {
        return Err(std::io::Error::other("WSL windows open only from Windows"));
    }
    let (prog, args) = wsl_terminal_argv(which("wt").is_some(), title, distro, cwd, script);
    Command::new(prog).args(args).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ())
}

/// What a failed `osascript ... <terminal>` means for the person (-1743: Automation permission denied); `app` as
/// [`MacTerm::app`].
pub fn mac_terminal_error_for(app: &str, stderr: &str) -> String {
    if stderr.contains("-1743") || stderr.to_lowercase().contains("not authorized") {
        format!("Allow Forge to open {app}: System Settings > Privacy & Security > Automation, turn on {app} under Forge. Or copy the request instead")
    } else {
        format!("{app} didn't open ({})", stderr.trim().lines().last().unwrap_or("osascript failed"))
    }
}

/// The terminals Forge can open a script in on macOS. Warp is left out on purpose: it has no way to be told to run a
/// command from outside (only its own launch configurations), so it would open empty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacTerm {
    Terminal,
    ITerm,
    Ghostty,
    WezTerm,
    Kitty,
    Alacritty,
}

impl MacTerm {
    /// The app's name as `open -a` and `/Applications/<name>.app` know it.
    pub fn app(self) -> &'static str {
        match self {
            MacTerm::Terminal => "Terminal",
            MacTerm::ITerm => "iTerm",
            MacTerm::Ghostty => "Ghostty",
            MacTerm::WezTerm => "WezTerm",
            MacTerm::Kitty => "kitty",
            MacTerm::Alacritty => "Alacritty",
        }
    }

    fn named(s: &str) -> Option<MacTerm> {
        match s.trim().trim_end_matches(".app").to_ascii_lowercase().as_str() {
            "terminal" => Some(MacTerm::Terminal),
            "iterm" | "iterm2" => Some(MacTerm::ITerm),
            "ghostty" => Some(MacTerm::Ghostty),
            "wezterm" => Some(MacTerm::WezTerm),
            "kitty" => Some(MacTerm::Kitty),
            "alacritty" => Some(MacTerm::Alacritty),
            _ => None,
        }
    }
}

/// Is `/Applications/<app>.app` (or the per-user `~/Applications`) there?
fn mac_app_installed(app: &str) -> bool {
    Path::new("/Applications").join(format!("{app}.app")).is_dir() || home().join("Applications").join(format!("{app}.app")).is_dir()
}

/// Which terminal opens Forge's windows on macOS (pure; `installed(app)` says whether an app is there): the one the
/// person named (`preferred`) when it is installed, else iTerm, Ghostty, WezTerm, kitty, Alacritty, else Terminal.app.
pub fn pick_mac_terminal(preferred: Option<&str>, installed: &dyn Fn(&str) -> bool) -> MacTerm {
    if let Some(m) = preferred.and_then(MacTerm::named)
        && (m == MacTerm::Terminal || installed(m.app()))
    {
        return m;
    }
    [MacTerm::ITerm, MacTerm::Ghostty, MacTerm::WezTerm, MacTerm::Kitty, MacTerm::Alacritty].into_iter().find(|m| installed(m.app())).unwrap_or(MacTerm::Terminal)
}

/// Program and arguments that open a macOS terminal running `sh <script>` (pure). Terminal and iTerm are told through
/// AppleScript; the others start as a new instance with their own "run this command" flag.
pub fn mac_terminal_argv(m: MacTerm, script: &str) -> (String, Vec<String>) {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let applescript = |app: &str, verb: &str| {
        let q = format!("sh '{}'", script.replace('\'', "'\\''"));
        let esc = q.replace('\\', "\\\\").replace('"', "\\\"");
        ("osascript".to_string(), v(&["-e", &format!("tell application \"{app}\" to {verb} \"{esc}\""), "-e", &format!("tell application \"{app}\" to activate")]))
    };
    let open_new = |app: &str, before: &[&str]| ("open".to_string(), [v(&["-na", app, "--args"]), v(before), v(&["sh", script])].concat());
    match m {
        MacTerm::Terminal => applescript("Terminal", "do script"),
        MacTerm::ITerm => applescript("iTerm", "create window with default profile command"),
        MacTerm::Ghostty => open_new("Ghostty", &["-e"]),
        MacTerm::WezTerm => open_new("WezTerm", &["start", "--"]),
        MacTerm::Kitty => open_new("kitty", &[]),
        MacTerm::Alacritty => open_new("Alacritty", &["-e"]),
    }
}

/// Program and arguments that open a macOS terminal in `dir` (pure).
pub fn mac_open_dir_argv(m: MacTerm, dir: &str) -> (String, Vec<String>) {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let new = |app: &str, flags: Vec<String>| ("open".to_string(), [v(&["-na", app, "--args"]), flags].concat());
    match m {
        MacTerm::Terminal | MacTerm::ITerm => ("open".into(), v(&["-a", m.app(), dir])),
        MacTerm::Ghostty => new("Ghostty", vec![format!("--working-directory={dir}")]),
        MacTerm::WezTerm => new("WezTerm", v(&["start", "--cwd", dir])),
        MacTerm::Kitty => new("kitty", v(&["--directory", dir])),
        MacTerm::Alacritty => new("Alacritty", v(&["--working-directory", dir])),
    }
}

/// True when nothing listens on 127.0.0.1:port, nor on the IPv6 loopback (a dev server started on `localhost` often
/// listens on `::1` only, and a second one on the same port would look fine here and be unreachable in the browser).
pub fn port_free(port: u16) -> bool {
    // Connect first, bind second: a connect made after a probe's own socket exists could be answered by it.
    let v4: std::net::SocketAddr = ([127, 0, 0, 1], port).into();
    let v6: std::net::SocketAddr = (std::net::Ipv6Addr::LOCALHOST, port).into();
    std::net::TcpStream::connect_timeout(&v4, Duration::from_millis(80)).is_err()
        && std::net::TcpStream::connect_timeout(&v6, Duration::from_millis(80)).is_err()
        && bindable(port)
}

/// Whether 127.0.0.1:port can be bound right now. On Linux the probe binds without ever listening (address reuse
/// on): two probes of one port at the same instant don't refuse each other, and a copy of the probe's socket that a
/// program forked at that instant holds until its exec neither answers a connect nor blocks the next bind. A
/// listening probe did both, and a free port looked taken about once in a few hundred starts.
#[cfg(target_os = "linux")]
fn bindable(port: u16) -> bool {
    // SAFETY: plain socket calls on a descriptor this function creates and closes; `addr` outlives the call.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return false;
        }
        let on: libc::c_int = 1;
        libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, (&raw const on).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t);
        let mut addr: libc::sockaddr_in = std::mem::zeroed();
        addr.sin_family = libc::AF_INET as libc::sa_family_t;
        addr.sin_port = port.to_be();
        addr.sin_addr = libc::in_addr { s_addr: u32::from(std::net::Ipv4Addr::LOCALHOST).to_be() };
        let ok = libc::bind(fd, (&raw const addr).cast(), std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t) == 0;
        libc::close(fd);
        ok
    }
}

#[cfg(not(target_os = "linux"))]
fn bindable(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// True when something accepts TCP on 127.0.0.1:port.
pub fn port_open(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(150)).is_ok()
}

/// Paths in settings and the DB are stored with `/`; this gives the OS form back.
pub fn native_path(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        return home().join(rest);
    }
    PathBuf::from(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|(a, _)| *a == k).map(|(_, v)| v.to_string())
    }

    /// REVIEW-3 T1: a file goes to the editor or nowhere; no editor found never reaches the OS opener.
    #[test]
    fn a_file_never_falls_back_to_the_os_opener() {
        let err = open_file_in_editor("forge-no-such-editor-t1", Path::new("/tmp/run.cmd")).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(err.to_string().contains("forge-no-such-editor-t1"), "{err}");
    }

    #[test]
    fn a_port_is_free_until_something_listens_and_probes_dont_trip_each_other() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = l.local_addr().unwrap().port();
        assert!(!port_free(taken), "a listening port is not free");
        drop(l);
        assert!(port_free(taken), "free again once the listener is gone");
        // A listener on the IPv6 loopback only counts too (skipped where this machine has no IPv6 loopback).
        if let Ok(l6) = std::net::TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, 0)) {
            let p6 = l6.local_addr().unwrap().port();
            assert!(!port_free(p6), "a port something listens on at ::1 is not free");
        }
        // Many probes of the same free port at once all say free (Linux: the probe never listens).
        if cfg!(target_os = "linux") {
            let hs: Vec<_> = (0..16).map(|_| std::thread::spawn(move || (0..50).all(|_| port_free(taken)))).collect();
            assert!(hs.into_iter().all(|h| h.join().unwrap()), "probes refused each other");
        }
    }

    #[test]
    fn posix_shell_places() {
        let env = env_of(&[
            ("ProgramFiles", "C:\\Program Files"),
            ("LOCALAPPDATA", "C:\\Users\\me\\AppData\\Local"),
            ("USERPROFILE", "C:\\Users\\me"),
            ("ProgramData", "C:\\ProgramData"),
        ]);
        let c = posix_shell_candidates(&env, Some("D:\\apps\\Git\\cmd\\git.exe"), &["C:\\Windows\\System32\\bash.exe".into(), "C:\\cygwin64\\bin\\bash.exe".into()]);
        assert_eq!(c[0], "C:\\Program Files\\Git\\bin\\bash.exe");
        assert_eq!(c[1], "C:\\Program Files\\Git\\usr\\bin\\bash.exe");
        assert!(c.contains(&"C:\\Users\\me\\AppData\\Local\\Programs\\Git\\bin\\bash.exe".to_string()));
        assert!(c.contains(&"D:\\apps\\Git\\bin\\bash.exe".to_string()), "{c:?}");
        assert!(c.contains(&"C:\\Users\\me\\scoop\\apps\\git\\current\\bin\\bash.exe".to_string()));
        assert!(c.contains(&"C:\\ProgramData\\scoop\\apps\\git\\current\\bin\\bash.exe".to_string()));
        assert!(c.contains(&"C:\\tools\\git\\bin\\bash.exe".to_string()));
        assert!(c.contains(&"C:\\msys64\\usr\\bin\\bash.exe".to_string()));
        assert_eq!(c.last().unwrap(), "C:\\cygwin64\\bin\\bash.exe");
        // Git for Windows before MSYS2 before anything else on PATH; WSL's launcher never.
        let pos = |x: &str| c.iter().position(|p| p == x).unwrap();
        assert!(pos("D:\\apps\\Git\\bin\\bash.exe") < pos("C:\\msys64\\usr\\bin\\bash.exe"));
        assert!(!c.iter().any(|p| is_wsl_launcher(p)));
        assert!(is_wsl_launcher("C:\\WINDOWS\\system32\\bash.exe"));
        assert!(is_wsl_launcher("C:\\Users\\me\\AppData\\Local\\Microsoft\\WindowsApps\\bash.exe"));
        // git.exe from mingw64\bin, from a Scoop shim; FORGE_BASH first.
        let c = posix_shell_candidates(&env_of(&[("FORGE_BASH", "E:\\x\\bash.exe")]), Some("E:\\Git\\mingw64\\bin\\git.exe"), &[]);
        assert_eq!(c[0], "E:\\x\\bash.exe");
        assert!(c.contains(&"E:\\Git\\usr\\bin\\bash.exe".to_string()));
        let c = posix_shell_candidates(&env_of(&[]), Some("C:\\Users\\me\\scoop\\shims\\git.exe"), &[]);
        assert_eq!(c[0], "C:\\Users\\me\\scoop\\apps\\git\\current\\bin\\bash.exe");
        if !cfg!(windows) {
            assert_eq!(find_posix_shell(), None);
        }
    }

    #[test]
    fn tool_dirs_and_pathext() {
        let d = tool_dirs(&env_of(&[("LOCALAPPDATA", "C:\\L"), ("USERPROFILE", "C:\\U"), ("APPDATA", "C:\\R"), ("NVM_SYMLINK", "C:\\nvm4w\\nodejs")]));
        for want in ["C:\\L\\mise\\shims", "C:\\L\\Volta\\bin", "C:\\nvm4w\\nodejs", "C:\\R\\fnm\\aliases\\default", "C:\\L\\pnpm", "C:\\U\\scoop\\shims", "C:\\U\\.cargo\\bin", "C:\\R\\npm"] {
            assert!(d.contains(&want.to_string()), "{want} in {d:?}");
        }
        assert_eq!(pathext(Some(".COM;.EXE;;.Ps1")), vec![".com", ".exe", ".ps1", ""]);
        assert_eq!(pathext(None).last().unwrap(), "");
        assert_eq!(pathext(Some(";")), vec![".com", ".exe", ".bat", ".cmd", ""]);
        if !cfg!(windows) {
            assert_eq!(path_with_tool_dirs(Some("/usr/bin")), None);
            assert!(which("sh").is_some());
            assert!(which("no-such-program-forge").is_none());
        }
    }

    /// Linux and macOS keep the `which` they had before track P2, quirks included: an empty PATH entry is the current
    /// folder, a name with `/` is joined to every entry (an absolute one wins), no PATH finds nothing.
    #[cfg(unix)]
    #[test]
    fn which_on_unix_is_unchanged() {
        use std::ffi::OsString;
        let p = |s: &str| Some(OsString::from(s));
        // cargo runs tests in the crate folder: Cargo.toml and src/main.rs are there.
        assert_eq!(which_unix("Cargo.toml", p(":/nonexistent")), Some(PathBuf::from("Cargo.toml")));
        assert_eq!(which_unix("src/main.rs", p("/nonexistent:")), Some(PathBuf::from("src/main.rs")));
        assert_eq!(which_unix("Cargo.toml", p("/nonexistent")), None);
        assert_eq!(which_unix("/bin/sh", p("/nonexistent")), Some(PathBuf::from("/bin/sh")));
        assert_eq!(which_unix("/bin/sh", None), None);
        assert_eq!(which_unix("sh", p("/nonexistent:/bin")), Some(PathBuf::from("/bin/sh")));
        assert_eq!(which_unix("", p("/bin")), None);
        assert_eq!(which("sh"), which_unix("sh", std::env::var_os("PATH")));
    }

    #[test]
    fn msvc_quoting() {
        assert_eq!(msvc_quote("npm run dev"), "\"npm run dev\"");
        assert_eq!(msvc_quote(""), "\"\"");
        assert_eq!(msvc_quote("a \"b\""), "\"a \\\"b\\\"\"");
        assert_eq!(msvc_quote("C:\\x\\"), "\"C:\\x\\\\\"");
        assert_eq!(msvc_quote("a\\\"b"), "\"a\\\\\\\"b\"");
    }

    #[test]
    fn mac_terminal_denied_says_where_to_allow() {
        assert!(mac_terminal_error_for("Terminal", "execution error: Not authorized to send Apple events to Terminal. (-1743)").contains("Privacy & Security > Automation"));
        assert!(mac_terminal_error_for("Terminal", "boom").starts_with("Terminal didn't open"));
    }

    #[test]
    fn terminal_script_argv_per_os() {
        let (dir, sc) = (Path::new("/home/me/data/agent/desk"), Path::new("/home/me/data/agent/docker-1.sh"));
        let (p, a) = terminal_script_argv(Term::Wsl { distro: "Ubuntu" }, dir, "Forge: Install Docker", sc);
        assert_eq!(p, "wt.exe");
        assert_eq!(a, ["-w", "0", "nt", "--title", "Forge: Install Docker", "wsl.exe", "-d", "Ubuntu", "--", "sh", "/home/me/data/agent/docker-1.sh"]);
        let (_, a) = terminal_script_argv(Term::Wsl { distro: "Ubuntu" }, dir, "Forge setup", Path::new("/home/me/a;b/x.sh"));
        assert_eq!(a.last().unwrap(), "/home/me/a\\;b/x.sh");
        assert!(!a.iter().any(|x| x == "--cd"));
        let (p, a) = terminal_script_argv(Term::Windows { wt: false }, Path::new("C:\\d"), "Forge: Install Docker", Path::new("C:\\d\\x.ps1"));
        assert_eq!(p, "cmd");
        assert_eq!(a[..3], ["/C", "start", "Forge: Install Docker"]);
        assert!(a.contains(&"powershell".to_string()) && a.last().unwrap() == "C:\\d\\x.ps1");
        let (p, a) = terminal_script_argv(Term::Windows { wt: true }, Path::new("C:\\d"), "Forge: setup", Path::new("C:\\d\\x.cmd"));
        assert_eq!(p, "wt");
        assert!(a.ends_with(&["cmd".to_string(), "/K".into(), "C:\\d\\x.cmd".into()]));
        let (p, a) = terminal_script_argv(Term::Linux { term: "gnome-terminal", pre: &["--"] }, dir, "t", sc);
        assert_eq!((p.as_str(), a), ("gnome-terminal", vec!["--".to_string(), "sh".into(), "/home/me/data/agent/docker-1.sh".into()]));
        let (p, a) = terminal_script_argv(Term::Mac(MacTerm::Terminal), dir, "t", Path::new("/a/it's.sh"));
        assert_eq!(p, "osascript");
        assert!(a[1].contains("do script \"sh '/a/it'\\\\''s.sh'\""), "{}", a[1]);
    }

    #[test]
    fn mac_terminal_choice_and_argv() {
        let has = |apps: &'static [&'static str]| move |a: &str| apps.contains(&a);
        assert_eq!(pick_mac_terminal(None, &has(&[])), MacTerm::Terminal);
        assert_eq!(pick_mac_terminal(None, &has(&["Ghostty", "kitty", "iTerm"])), MacTerm::ITerm);
        assert_eq!(pick_mac_terminal(None, &has(&["Alacritty", "WezTerm"])), MacTerm::WezTerm);
        assert_eq!(pick_mac_terminal(None, &has(&["Alacritty", "Warp"])), MacTerm::Alacritty);
        // The named one wins when it is installed; otherwise the usual order. Terminal.app is always there.
        assert_eq!(pick_mac_terminal(Some("Kitty"), &has(&["iTerm", "kitty"])), MacTerm::Kitty);
        assert_eq!(pick_mac_terminal(Some("ghostty"), &has(&["iTerm"])), MacTerm::ITerm);
        assert_eq!(pick_mac_terminal(Some("terminal"), &has(&["iTerm"])), MacTerm::Terminal);
        assert_eq!(pick_mac_terminal(Some("iTerm2.app"), &has(&["iTerm"])), MacTerm::ITerm);
        assert_eq!(pick_mac_terminal(Some("nonsense"), &has(&[])), MacTerm::Terminal);
        let sh = "/Users/me/Library/Application Support/Forge/agent/x.sh";
        let (p, a) = mac_terminal_argv(MacTerm::Ghostty, sh);
        assert_eq!((p.as_str(), a), ("open", ["-na", "Ghostty", "--args", "-e", "sh", sh].map(String::from).to_vec()));
        let (_, a) = mac_terminal_argv(MacTerm::WezTerm, sh);
        assert_eq!(a, ["-na", "WezTerm", "--args", "start", "--", "sh", sh].map(String::from));
        let (_, a) = mac_terminal_argv(MacTerm::Kitty, sh);
        assert_eq!(a, ["-na", "kitty", "--args", "sh", sh].map(String::from));
        let (_, a) = mac_terminal_argv(MacTerm::Alacritty, sh);
        assert_eq!(a, ["-na", "Alacritty", "--args", "-e", "sh", sh].map(String::from));
        let (p, a) = mac_terminal_argv(MacTerm::ITerm, "/a/it's.sh");
        assert_eq!(p, "osascript");
        assert!(a[1].starts_with("tell application \"iTerm\" to create window with default profile command \"sh '/a/it'"), "{}", a[1]);
        assert_eq!(a[3], "tell application \"iTerm\" to activate");
        let (_, a) = mac_terminal_argv(MacTerm::Terminal, "/a/b.sh");
        assert!(a[1].contains("tell application \"Terminal\" to do script \"sh '/a/b.sh'\""));
        assert_eq!(mac_open_dir_argv(MacTerm::Terminal, "/p").1, ["-a", "Terminal", "/p"].map(String::from));
        assert_eq!(mac_open_dir_argv(MacTerm::Ghostty, "/p").1, ["-na", "Ghostty", "--args", "--working-directory=/p"].map(String::from));
        assert_eq!(mac_open_dir_argv(MacTerm::WezTerm, "/p").1, ["-na", "WezTerm", "--args", "start", "--cwd", "/p"].map(String::from));
        assert!(mac_terminal_error_for("iTerm", "... (-1743)").contains("turn on iTerm under Forge"));
        assert!(mac_terminal_error_for("Ghostty", "The application cannot be found").starts_with("Ghostty didn't open"));
    }

    #[test]
    fn one_off_commands_get_the_service_rules() {
        let cwd = Path::new(".");
        let args = |c: &Command| c.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>();
        // Linux and macOS: exactly `shell`.
        let (a, b) = (shell_via("PORT=1 npm test && echo $HOME", false, cwd, &mut || None).unwrap(), shell("PORT=1 npm test && echo $HOME"));
        assert_eq!((a.get_program(), args(&a), a.get_envs().count()), (b.get_program(), args(&b), 0));
        // Windows rules: leading pairs move into the environment.
        let c = shell_via("NODE_ENV=test npm test", true, cwd, &mut || None).unwrap();
        assert_eq!(c.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect::<Vec<_>>(), [("NODE_ENV".to_string(), Some("test".to_string()))]);
        assert!(args(&c).iter().any(|x| x.contains("npm test") && !x.contains("NODE_ENV")), "{:?}", args(&c));
        // A Unix-only command with no POSIX shell: the plain sentence; with one, that shell runs it.
        let err = shell_via("export A=1 && npm run build", true, cwd, &mut || None).err().unwrap();
        assert!(err.contains("Git for Windows") || err.contains("Git Bash") || err.contains("shell"), "{err}");
        let c = shell_via("export A=1 && npm run build", true, cwd, &mut || Some(PathBuf::from("/opt/gitbash/bash"))).unwrap();
        assert_eq!(c.get_program(), "/opt/gitbash/bash");
        assert_eq!(args(&c)[0], "-lc");
    }

}
