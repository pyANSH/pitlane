//! Built-in process supervisor: replaces process-compose. One thread per running service reads its output into the
//! log store; a watcher marks it ready when its port answers, and restarts it (with backoff) when it crashes and
//! `restart` says so. Every child is a process tree (see platform::Tree), so Stop really stops `npm -> node -> vite`.

use crate::command::{self, Launch};
use crate::logs::Logs;
use crate::platform::{self, Tree};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct Spec {
    pub project: String,
    pub service: String,
    pub cmd: String,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    pub port: Option<u16>,
    pub restart_on_crash: bool,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Stopped,
    Starting,
    Running,
    Crashed,
    Stopping,
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub project: String,
    pub service: String,
    pub state: State,
    pub pid: Option<u32>,
    pub port: Option<u16>,
    pub started_at: Option<u64>,
    pub exit_code: Option<i32>,
    pub restarts: u32,
    /// It crashed `health::LOOP_RESTARTS` times within `health::LOOP_WINDOW`: no more restarts until it is started again.
    pub crash_loop: bool,
}

struct Proc {
    spec: Spec,
    tree: Option<Tree>,
    status: Status,
    want_up: bool,
    generation: u64,
    /// When it crashed lately (crash-loop detection; cleared by a stop).
    crashes: Vec<Instant>,
}

type Key = (String, String);

#[derive(Clone)]
pub struct Supervisor {
    procs: Arc<Mutex<HashMap<Key, Proc>>>,
    logs: Logs,
    on_change: Arc<dyn Fn(&Status) + Send + Sync>,
}

impl Supervisor {
    pub fn new(logs: Logs, on_change: Arc<dyn Fn(&Status) + Send + Sync>) -> Self {
        Supervisor { procs: Arc::new(Mutex::new(HashMap::new())), logs, on_change }
    }

    pub fn status(&self, project: &str, service: &str) -> Option<Status> {
        self.procs.lock().unwrap().get(&(project.into(), service.into())).map(|p| p.status.clone())
    }

    pub fn all(&self) -> Vec<Status> {
        let mut v: Vec<Status> = self.procs.lock().unwrap().values().map(|p| p.status.clone()).collect();
        v.sort_by(|a, b| (&a.project, &a.service).cmp(&(&b.project, &b.service)));
        v
    }

    pub fn running_count(&self) -> usize {
        self.procs.lock().unwrap().values().filter(|p| p.want_up).count()
    }

    pub fn start(&self, spec: Spec) -> Result<Status, String> {
        let key = (spec.project.clone(), spec.service.clone());
        {
            let g = self.procs.lock().unwrap();
            if let Some(p) = g.get(&key)
                && p.want_up
                && p.tree.is_some()
            {
                return Ok(p.status.clone());
            }
        }
        if let Some(port) = spec.port
            && !platform::port_free(port)
        {
            return Err(format!("port {port} is already in use"));
        }
        let restarts = self.status(&spec.project, &spec.service).map(|s| s.restarts).unwrap_or(0);
        self.spawn(spec, restarts)
    }

    fn spawn(&self, spec: Spec, restarts: u32) -> Result<Status, String> {
        let key = (spec.project.clone(), spec.service.clone());
        // Linux and macOS: `$SHELL -lc` as typed. Windows: cmd.exe, with `NAME=value` pairs moved into the
        // environment, or Git Bash when the command needs a Unix shell (see command.rs).
        let mut posix: Option<PathBuf> = None;
        let plan = command::launch(&spec.cmd, cfg!(windows), &|p| spec.cwd.join(p).is_file(), &mut || {
            posix = platform::find_posix_shell();
            posix.is_some()
        });
        let mut note = None;
        // A setup file's app or job: Forge's built-in shell (`forge sh -c`) or bash for a `.sh` script.
        let own = crate::setupfile::launch(&spec.project, &spec.service, &spec.cmd, &spec.cwd);
        let (mut cmd, vars) = match plan {
            _ if own.is_some() => {
                let builtin = own.as_ref().is_some_and(|c| c.get_args().next().is_some_and(|a| a == "sh"));
                note = Some(format!("[forge] from forge.toml: {}", if builtin { "Forge's built-in shell runs it (the same on every system)" } else { "bash runs this script" }));
                (own.unwrap_or_else(|| platform::shell(&spec.cmd)), vec![])
            }
            Launch::Shell { line, vars } => (platform::shell(&line), vars),
            Launch::Posix { line, why } => {
                let sh = posix.clone().unwrap_or_default();
                note = Some(format!("[forge] running it with {} ({why})", sh.display()));
                (platform::posix_shell(&sh, &line), vec![])
            }
            Launch::Fail(why) => return Err(why),
        };
        cmd.current_dir(&spec.cwd);
        cmd.envs(&spec.env);
        if let Some(p) = spec.port {
            cmd.env("PORT", p.to_string());
        }
        // Colour off and line-buffered where tools honour it: keeps logs readable and live.
        cmd.env("FORCE_COLOR", "0").env("PYTHONUNBUFFERED", "1").env("NO_COLOR", "1");
        // Windows: programs that version managers keep off PATH (mise shims, Volta, nvm-windows...).
        let path = spec.env.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")).map(|(_, v)| v.as_str());
        if let Some(p) = platform::path_with_tool_dirs(path) {
            cmd.env("PATH", p);
        }
        self.logs.started(&spec.project, &spec.service);
        self.logs.push(&spec.project, &spec.service, &format!("[forge] $ {}", spec.cmd), false);
        if let Some(n) = note {
            self.logs.push(&spec.project, &spec.service, &n, false);
        }
        if cfg!(windows) {
            self.npm_script_shell(&spec, &mut cmd);
        }
        // Last, like a shell's own `NAME=value cmd`: they win over everything above.
        cmd.envs(vars);
        let mut tree = platform::spawn_tree(cmd).map_err(|e| {
            self.logs.stopped(&spec.project, &spec.service);
            format!("could not start `{}`: {e}", spec.cmd)
        })?;
        let out = tree.child.stdout.take();
        let err = tree.child.stderr.take();
        let pid = tree.pid();
        let generation = {
            let mut g = self.procs.lock().unwrap();
            let gen_ = g.get(&key).map(|p| p.generation + 1).unwrap_or(1);
            let crashes = g.get(&key).map(|p| p.crashes.clone()).unwrap_or_default();
            let status = Status {
                project: spec.project.clone(),
                service: spec.service.clone(),
                state: State::Starting,
                pid: Some(pid),
                port: spec.port,
                started_at: Some(crate::logs::now_ms()),
                exit_code: None,
                restarts,
                crash_loop: false,
            };
            (self.on_change)(&status);
            g.insert(key.clone(), Proc { spec: spec.clone(), tree: Some(tree), status, want_up: true, generation: gen_, crashes });
            gen_
        };
        if let Some(o) = out {
            self.pump(o, &spec, false);
        }
        if let Some(e) = err {
            self.pump(e, &spec, true);
        }
        let me = self.clone();
        std::thread::spawn(move || me.watch(key, generation));
        Ok(self.status(&spec.project, &spec.service).unwrap())
    }

    /// Windows: `npm run dev` (pnpm, yarn) runs the package.json script through cmd.exe, so a script written for a
    /// Unix shell (`PORT=3000 next dev`, `bash x.sh`) fails there. Such a script runs through Git Bash instead
    /// (`npm_config_script_shell`); without one, a log line says what to do.
    fn npm_script_shell(&self, spec: &Spec, cmd: &mut std::process::Command) {
        let Some((dir, script)) = command::package_script(&spec.cmd) else { return };
        let folder = if dir.is_empty() { spec.cwd.clone() } else { spec.cwd.join(&dir) };
        let scripts: std::collections::BTreeMap<String, String> = std::fs::read_to_string(folder.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
            .and_then(|v| v["scripts"].as_object().map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|b| (k.clone(), b.to_string()))).collect()))
            .unwrap_or_default();
        let (p, s) = (&spec.project, &spec.service);
        match command::script_shell(&scripts, &script) {
            command::ScriptShell::NotNeeded => {}
            command::ScriptShell::Mixed { script: n, why, cmd_script } => self.logs.push(
                p,
                s,
                &format!("[forge] the \"{n}\" script in package.json is written for a Unix shell ({why}) but \"{cmd_script}\" is written for cmd.exe, so npm keeps cmd.exe for both: make them match"),
                true,
            ),
            command::ScriptShell::Needed { script: n, why } => match platform::find_posix_shell() {
                Some(sh) => {
                    self.logs.push(p, s, &format!("[forge] the \"{n}\" script in package.json is written for a Unix shell ({why}): npm runs it with {}", sh.display()), false);
                    cmd.env("npm_config_script_shell", &sh).env("CHERE_INVOKING", "1");
                }
                None => self.logs.push(p, s, &format!("[forge] the \"{n}\" script in package.json: {}", command::no_shell_sentence(&why)), true),
            },
        }
    }

    fn pump(&self, r: impl Read + Send + 'static, spec: &Spec, stderr: bool) {
        let logs = self.logs.clone();
        let (p, s) = (spec.project.clone(), spec.service.clone());
        let me = self.clone();
        std::thread::spawn(move || {
            let mut r = BufReader::new(r);
            let mut line = Vec::new();
            while let Ok(true) = read_line_capped(&mut r, &mut line, LINE_READ_MAX) {
                let text = String::from_utf8_lossy(&line);
                logs.push(&p, &s, &text, stderr);
                if crash_waiting(&text) {
                    me.mark_crashed_alive(&(p.clone(), s.clone()));
                }
            }
        });
    }

    /// A watcher (node --watch, nodemon, tsx watch) caught a crash and now waits for an edit: the process lives on, the
    /// app doesn't. Show it as crashed; the readiness check turns it back to running when the port answers again.
    fn mark_crashed_alive(&self, key: &Key) {
        let mut g = self.procs.lock().unwrap();
        if let Some(p) = g.get_mut(key)
            && p.want_up
            && matches!(p.status.state, State::Running | State::Starting)
        {
            p.status.state = State::Crashed;
            (self.on_change)(&p.status);
        }
    }

    /// Readiness (port answers or 2 s alive without a port) and exit handling with crash backoff.
    fn watch(&self, key: Key, generation: u64) {
        let started = Instant::now();
        let mut ready = false;
        let mut warned = false;
        loop {
            // Once it answers, an exit is noticed within a second: half the wake-ups under the shared lock.
            std::thread::sleep(Duration::from_millis(if ready { 1000 } else { 150 }));
            let mut g = self.procs.lock().unwrap();
            let Some(p) = g.get_mut(&key) else { return };
            if p.generation != generation {
                return;
            }
            let Some(tree) = p.tree.as_mut() else { return };
            match tree.child.try_wait() {
                Ok(None) => {
                    if ready && p.status.state == State::Crashed {
                        ready = false; // a watcher crash (see mark_crashed_alive): wait for the port again
                    }
                    if !ready {
                        let up = match p.spec.port {
                            Some(port) => platform::port_open(port),
                            None => started.elapsed() > Duration::from_secs(2),
                        };
                        if up {
                            ready = true;
                            p.status.state = State::Running;
                            (self.on_change)(&p.status);
                        } else if !warned && started.elapsed() > Duration::from_secs(45) && !p.spec.cmd.contains(" install && ") {
                            warned = true;
                            let port = p.spec.port.unwrap_or(0);
                            self.logs.push(&key.0, &key.1, &format!("[forge] still nothing answers on port {port} after 45 s: it may be stuck on an error above, or listen on another port"), true);
                        }
                    }
                }
                res => {
                    let code = res.ok().flatten().and_then(|c| c.code());
                    p.tree = None;
                    p.status.pid = None;
                    p.status.exit_code = code;
                    let crashed = p.want_up;
                    // Exponential back-off; a crash loop (too many crashes lately) is not restarted any more.
                    if crashed {
                        p.crashes.retain(|t| t.elapsed() < crate::health::LOOP_WINDOW);
                        p.crashes.push(Instant::now());
                    }
                    let n = p.crashes.len();
                    let looping = crashed && n >= crate::health::LOOP_RESTARTS;
                    p.status.crash_loop = looping && p.spec.restart_on_crash;
                    p.status.state = if crashed { State::Crashed } else { State::Stopped };
                    (self.on_change)(&p.status);
                    let (spec, restarts) = (p.spec.clone(), p.status.restarts);
                    let again = crashed && spec.restart_on_crash && !looping;
                    drop(g);
                    self.logs.push(
                        &key.0,
                        &key.1,
                        &format!("[forge] exited with code {}", code.map(|c| c.to_string()).unwrap_or("?".into())),
                        crashed,
                    );
                    self.logs.stopped(&key.0, &key.1);
                    if again {
                        std::thread::sleep(crate::health::backoff(n.saturating_sub(1) as u32));
                        let still = self.procs.lock().unwrap().get(&key).map(|p| p.want_up && p.generation == generation);
                        if still == Some(true) {
                            let _ = self.spawn(spec, restarts + 1);
                        }
                    }
                    return;
                }
            }
        }
    }

    pub fn stop(&self, project: &str, service: &str) {
        let key = (project.to_string(), service.to_string());
        let tree = {
            let mut g = self.procs.lock().unwrap();
            let Some(p) = g.get_mut(&key) else { return };
            p.want_up = false;
            p.generation += 1;
            p.status.state = State::Stopping;
            (self.on_change)(&p.status);
            p.tree.take()
        };
        if let Some(mut t) = tree {
            t.stop(Duration::from_secs(5));
        }
        let mut g = self.procs.lock().unwrap();
        if let Some(p) = g.get_mut(&key) {
            p.status.state = State::Stopped;
            p.status.pid = None;
            p.status.restarts = 0;
            p.status.crash_loop = false;
            p.crashes.clear();
            (self.on_change)(&p.status);
        }
        self.logs.push(project, service, "[forge] stopped", false);
        self.logs.stopped(project, service);
    }

    /// Stops a running service and starts it again with the same spec (one more restart): the health check's
    /// restart of a service that stopped answering. Err when it isn't wanted up.
    pub fn respawn(&self, project: &str, service: &str) -> Result<Status, String> {
        let key = (project.to_string(), service.to_string());
        let (spec, restarts, tree) = {
            let mut g = self.procs.lock().unwrap();
            let p = g.get_mut(&key).ok_or_else(|| format!("{service} is not running"))?;
            if !p.want_up {
                return Err(format!("{service} was stopped"));
            }
            p.generation += 1;
            p.status.state = State::Stopping;
            (self.on_change)(&p.status);
            (p.spec.clone(), p.status.restarts, p.tree.take())
        };
        if let Some(mut t) = tree {
            t.stop(Duration::from_secs(5));
        }
        self.logs.stopped(project, service);
        self.spawn(spec, restarts + 1)
    }

    pub fn stop_project(&self, project: &str) {
        let names: Vec<String> =
            self.procs.lock().unwrap().keys().filter(|(p, _)| p == project).map(|(_, s)| s.clone()).collect();
        let handles: Vec<_> = names
            .into_iter()
            .map(|s| {
                let me = self.clone();
                let p = project.to_string();
                std::thread::spawn(move || me.stop(&p, &s))
            })
            .collect();
        for h in handles {
            let _ = h.join();
        }
    }

    pub fn stop_all(&self) {
        let projects: Vec<String> = self.procs.lock().unwrap().keys().map(|(p, _)| p.clone()).collect();
        for p in projects {
            self.stop_project(&p);
        }
    }
}

/// Windows: the sentence a start of `cmd` in `cwd` fails with because it needs a Unix shell and this computer has
/// none (for `Engine::diagnose` hints). `None` elsewhere and when it can run.
pub fn shell_hint(cmd: &str, cwd: &std::path::Path) -> Option<String> {
    command::shell_hint(cmd, cfg!(windows), &|p| cwd.join(p).is_file(), &mut || platform::find_posix_shell().is_some())
}

/// How much of one printed line is read into memory: a little over what the log store keeps (`logs::LINE_MAX`), so
/// the store marks it as cut. The rest of the line is read and thrown away.
const LINE_READ_MAX: usize = crate::logs::LINE_MAX + 8;

/// The next line of `r` (without its `\n`) into `line`, at most `cap` bytes of it; a longer line is read to its end
/// and the rest dropped, so a program printing megabytes without a newline can't grow the engine. `false`: the end.
fn read_line_capped(r: &mut impl BufRead, line: &mut Vec<u8>, cap: usize) -> std::io::Result<bool> {
    line.clear();
    let mut any = false;
    loop {
        let buf = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(any);
        }
        any = true;
        let (chunk, done) = match buf.iter().position(|b| *b == b'\n') {
            Some(i) => (&buf[..i], Some(i + 1)),
            None => (buf, None),
        };
        let room = cap.saturating_sub(line.len());
        line.extend_from_slice(&chunk[..chunk.len().min(room)]);
        let used = done.unwrap_or(buf.len());
        r.consume(used);
        if done.is_some() {
            return Ok(true);
        }
    }
}

/// Reads a process's lines without the supervisor (one-shot commands: git, docker, installers).
/// The lines file watchers print when the app died and they wait for a change.
pub fn crash_waiting(line: &str) -> bool {
    let l = line.to_ascii_lowercase();
    l.contains("waiting for file changes before restarting") // node --watch
        || l.contains("app crashed - waiting for file changes") // nodemon
        || (l.contains("waiting for file changes") && (l.contains("failed") || l.contains("crash") || l.contains("error"))) // tsx, others
}

pub fn run_capture(cmd: &mut std::process::Command, timeout: Duration) -> Result<(i32, String), String> {
    use std::process::Stdio;
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    // Each stream read as it comes into its own buffer, so what was read is there even if a reader never ends (a
    // grandchild that keeps the pipe open).
    let read_into = |r: Option<Box<dyn Read + Send>>| {
        let buf = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let b = buf.clone();
        let h = std::thread::spawn(move || {
            let Some(mut r) = r else { return };
            let mut chunk = [0u8; 8192];
            while let Ok(n) = r.read(&mut chunk) {
                if n == 0 {
                    break;
                }
                b.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]);
            }
        });
        (buf, h)
    };
    let (out, t1) = read_into(child.stdout.take().map(|x| Box::new(x) as Box<dyn Read + Send>));
    let (err, t2) = read_into(child.stderr.take().map(|x| Box::new(x) as Box<dyn Read + Send>));
    let end = Instant::now() + timeout;
    let code = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st.code().unwrap_or(-1);
        }
        if Instant::now() > end {
            let _ = child.kill();
            // Reaped: no zombie left behind.
            let _ = child.wait();
            return Err("timed out".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // The rest of the output: the readers end with the pipes; a grandchild holding them open isn't waited for
    // (at most what is left of the deadline, between 0.5 and 5 s).
    let until = Instant::now() + end.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(500), Duration::from_secs(5));
    while !(t1.is_finished() && t2.is_finished()) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut s = std::mem::take(&mut *out.lock().unwrap_or_else(|e| e.into_inner()));
    s.extend(std::mem::take(&mut *err.lock().unwrap_or_else(|e| e.into_inner())));
    Ok((code, String::from_utf8_lossy(&s).into_owned()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn watcher_crash_lines() {
        assert!(super::crash_waiting("Failed running 'index.js'. Waiting for file changes before restarting..."));
        assert!(super::crash_waiting("[nodemon] app crashed - waiting for file changes before starting..."));
        assert!(!super::crash_waiting("[nodemon] watching path(s): *.*"));
        assert!(!super::crash_waiting("Restarting 'index.js'"));
    }

    use super::*;

    #[test]
    fn a_long_line_is_read_to_its_end_but_kept_short() {
        let text = format!("short\n{}\n\nlast", "x".repeat(100_000));
        let mut r = BufReader::with_capacity(64, text.as_bytes());
        let mut line = Vec::new();
        let mut got = vec![];
        while let Ok(true) = read_line_capped(&mut r, &mut line, 100) {
            got.push(String::from_utf8_lossy(&line).into_owned());
        }
        assert_eq!(got.len(), 4);
        assert_eq!(got[0], "short");
        assert_eq!(got[1], "x".repeat(100));
        assert_eq!(got[2], "");
        assert_eq!(got[3], "last");
    }

    #[test]
    fn start_capture_stop() {
        let dir = std::env::temp_dir().join(format!("forge-sup-{}", crate::logs::now_ms()));
        let logs = Logs::new(dir.join("logs"));
        let sup = Supervisor::new(logs.clone(), Arc::new(|_| {}));
        let cmd = if cfg!(windows) { "echo hello& ping -n 30 127.0.0.1 >NUL" } else { "echo hello; sleep 30" };
        sup.start(Spec {
            project: "t".into(),
            service: "s".into(),
            cmd: cmd.into(),
            cwd: std::env::temp_dir(),
            env: BTreeMap::new(),
            port: None,
            restart_on_crash: false,
        })
        .unwrap();
        std::thread::sleep(Duration::from_millis(2500));
        assert_eq!(sup.status("t", "s").unwrap().state, State::Running);
        assert!(logs.tail("t", Some("s"), 10).iter().any(|l| l.text.contains("hello")));
        let t0 = Instant::now();
        sup.stop("t", "s");
        assert!(t0.elapsed() < Duration::from_secs(4), "tree stop was not prompt");
        assert_eq!(sup.status("t", "s").unwrap().state, State::Stopped);
    }

    /// Windows: a leading `NAME=value` reaches the program through cmd.exe, and a command that needs a Unix shell runs
    /// in Git Bash when there is one (else the start fails with the sentence that says what to do).
    #[cfg(windows)]
    #[test]
    fn windows_runner() {
        let dir = std::env::temp_dir().join(format!("forge-sup-win-{}", crate::logs::now_ms()));
        let logs = Logs::new(dir.join("logs"));
        let sup = Supervisor::new(logs.clone(), Arc::new(|_| {}));
        let spec = |svc: &str, cmd: &str| Spec { project: "w".into(), service: svc.into(), cmd: cmd.into(), cwd: std::env::temp_dir(), env: BTreeMap::new(), port: None, restart_on_crash: false };
        sup.start(spec("prefix", "FORGE_P2=from-prefix echo %FORGE_P2%")).unwrap();
        let bash = platform::find_posix_shell();
        let posix = sup.start(spec("posix", "X=1 && echo \"posix-$X\" ; echo $((2+3))"));
        std::thread::sleep(Duration::from_millis(1500));
        let text = |s: &str| logs.tail("w", Some(s), 20).iter().map(|l| l.text.clone()).collect::<Vec<_>>().join("\n");
        assert!(text("prefix").contains("from-prefix"), "{}", text("prefix"));
        match bash {
            Some(b) => {
                assert!(!b.to_string_lossy().to_ascii_lowercase().contains("system32"));
                posix.unwrap();
                let t = text("posix");
                assert!(t.contains("posix-1") && t.contains("\n5") && t.contains("running it with"), "{t}");
            }
            None => assert!(posix.unwrap_err().contains("install Git for Windows")),
        }
        sup.stop_project("w");
        let _ = std::fs::remove_dir_all(dir);
    }
}
