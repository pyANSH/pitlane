//! The built-in shell: `run` lines that behave the same on Windows, macOS and Linux.
//!
//! Lines go through `deno_task_shell`. Forge has no async runtime, so each command runs on its own
//! thread with a small current-thread tokio runtime and a `LocalSet`; nothing async leaks out.
//! Scripts (`.sh`, `.bash`) run in bash: native on macOS and Linux, Git Bash or WSL on Windows.

use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use deno_task_shell::{
    ExecuteCommandArgsContext, ExecuteResult, KillSignal, ShellCommand, ShellCommandContext, ShellPipeReader, ShellState, SignalKind,
};

/// What kind of `run` value a line is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunKind {
    /// A line the built-in shell runs the same everywhere.
    Builtin,
    /// A bash script: `path` as written (relative to the app's `dir`), then its arguments.
    Script { path: String, args: Vec<String> },
    /// The line uses something only bash has. The text says what, in plain words.
    NeedsBash(String),
}

const BASH_WORDS: &[&str] =
    &["if", "then", "elif", "else", "fi", "for", "while", "until", "do", "done", "case", "esac", "function", "select"];

/// Sort a `run` value into built-in line, script, or "needs bash".
pub fn classify(run: &str) -> RunKind {
    let line = run.trim();
    let toks = tokenize(line);
    let words: Vec<&str> = toks.iter().filter_map(|t| if let Tok::Word(w) = t { Some(w.as_str()) } else { None }).collect();
    // A script: `x.sh args` or `bash x.sh args`.
    let only_words = toks.iter().all(|t| matches!(t, Tok::Word(_)));
    if only_words && !words.is_empty() {
        let (first, rest) = (words[0], &words[1..]);
        if is_script(first) {
            return RunKind::Script { path: first.to_string(), args: rest.iter().map(|s| s.to_string()).collect() };
        }
        if (first == "bash" || first == "sh") && rest.first().is_some_and(|w| is_script(w)) {
            return RunKind::Script { path: rest[0].to_string(), args: rest[1..].iter().map(|s| s.to_string()).collect() };
        }
    }
    // Words in command position.
    let mut at_cmd = true;
    let mut redirects = 0;
    for t in &toks {
        match t {
            Tok::Word(w) => {
                if at_cmd && BASH_WORDS.contains(&w.as_str()) {
                    return RunKind::NeedsBash(format!("`{w}` needs bash"));
                }
                if w.ends_with("()") || w == "[[" {
                    return RunKind::NeedsBash(if w == "[[" {
                        "`[[ ]]` needs bash (use `[ ]` or `test`)".to_string()
                    } else {
                        "functions need bash".to_string()
                    });
                }
                if !w.contains('=') || w.starts_with('=') {
                    at_cmd = false;
                }
            }
            Tok::Op(op) => match op.as_str() {
                "&&" | "||" | ";" | "|" | "&" | "(" | ")" | "{" | "}" => {
                    at_cmd = true;
                    redirects = 0;
                }
                "<<" | "<<<" => return RunKind::NeedsBash("a here-document (`<<`) needs bash".to_string()),
                _ => {
                    redirects += 1;
                    if redirects > 1 {
                        return RunKind::NeedsBash("two redirects on one command need bash".to_string());
                    }
                }
            },
        }
    }
    if line.is_empty() {
        return RunKind::Builtin;
    }
    match deno_task_shell::parser::parse(line) {
        Ok(_) => RunKind::Builtin,
        Err(e) => {
            let msg = e.to_string();
            let first = msg.lines().next().unwrap_or("").trim().trim_end_matches('.');
            RunKind::NeedsBash(format!("the built-in shell can't read it ({first})"))
        }
    }
}

fn is_script(w: &str) -> bool {
    w.ends_with(".sh") || w.ends_with(".bash")
}

#[derive(Debug, PartialEq)]
enum Tok {
    Word(String),
    Op(String),
}

/// A small quote-aware splitter, only for spotting bash-only syntax.
fn tokenize(s: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = s.chars().peekable();
    let flush = |cur: &mut String, out: &mut Vec<Tok>| {
        if !cur.is_empty() {
            out.push(Tok::Word(std::mem::take(cur)));
        }
    };
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                cur.push(c);
                for d in chars.by_ref() {
                    cur.push(d);
                    if d == '\'' {
                        break;
                    }
                }
            }
            '"' => {
                cur.push(c);
                while let Some(d) = chars.next() {
                    cur.push(d);
                    if d == '\\' {
                        if let Some(e) = chars.next() {
                            cur.push(e);
                        }
                    } else if d == '"' {
                        break;
                    }
                }
            }
            '\\' => {
                cur.push(c);
                if let Some(d) = chars.next() {
                    cur.push(d);
                }
            }
            '$' if chars.peek() == Some(&'(') => {
                // $( ... ) stays inside the word.
                cur.push(c);
                let mut depth = 0;
                for d in chars.by_ref() {
                    cur.push(d);
                    if d == '(' {
                        depth += 1;
                    } else if d == ')' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
            }
            ' ' | '\t' | '\n' | '\r' => flush(&mut cur, &mut out),
            ';' | '|' | '&' | '(' | ')' | '<' | '>' | '{' | '}' => {
                // `2>` and `2>&1`: a digit right before a redirect belongs to it.
                let fd_prefix = (c == '>' || c == '<') && cur.chars().all(|x| x.is_ascii_digit()) && !cur.is_empty();
                if (c == '{' || c == '}') && !cur.is_empty() {
                    cur.push(c);
                    continue;
                }
                if c == '(' && chars.peek() == Some(&')') {
                    chars.next();
                    cur.push_str("()");
                    continue;
                }
                let mut op = if fd_prefix { std::mem::take(&mut cur) } else { String::new() };
                flush(&mut cur, &mut out);
                op.push(c);
                while let Some(&d) = chars.peek() {
                    let joins = matches!((c, d), ('&', '&') | ('|', '|') | ('>', '>') | ('<', '<') | ('>', '&') | ('&', '>'))
                        || (op.ends_with(">&") && d.is_ascii_digit())
                        || (op == "<<" && d == '<');
                    if joins {
                        op.push(d);
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push(Tok::Op(op));
            }
            _ => cur.push(c),
        }
    }
    flush(&mut cur, &mut out);
    out
}

/// The longest line handed to `on_output`, in bytes. Longer output without a line ending (a
/// progress bar, a binary dump) arrives in pieces of at most this size, so memory stays bounded.
pub const MAX_LINE: usize = 64 * 1024;

/// Which output stream a line came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// A `run` value ready to start. Builder style:
/// `Command::new("npm run dev").cwd(dir).env("PORT", "3000").spawn(|stream, line| ...)`.
#[derive(Debug, Clone)]
pub struct Command {
    line: String,
    cwd: Option<PathBuf>,
    env: Vec<(String, String)>,
    inherit_env: bool,
}

impl Command {
    pub fn new(line: impl Into<String>) -> Self {
        Command { line: line.into(), cwd: None, env: Vec::new(), inherit_env: true }
    }
    /// Working folder (made absolute against the current folder). Default: the current folder.
    pub fn cwd(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cwd = Some(dir.into());
        self
    }
    pub fn env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((name.into(), value.into()));
        self
    }
    pub fn envs<I, K, V>(mut self, vars: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.env.extend(vars.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }
    /// Start from Forge's own environment (default `true`). `false` = only the names given.
    pub fn inherit_env(mut self, yes: bool) -> Self {
        self.inherit_env = yes;
        self
    }

    /// Start it. `on_output` gets every output line (without the line ending) as it arrives, from
    /// a reader thread. Errors are one plain sentence (line needs bash, no bash found, bad folder).
    pub fn spawn<F>(self, on_output: F) -> Result<Handle, String>
    where
        F: FnMut(Stream, &str) + Send + 'static,
    {
        let line = match classify(&self.line) {
            RunKind::Builtin => self.line.clone(),
            RunKind::NeedsBash(why) => {
                return Err(format!("This line can't run in Forge's built-in shell: {why}. Move it to a .sh script."));
            }
            RunKind::Script { .. } => script_line(&self.line, &find_bash()?),
        };
        let list = deno_task_shell::parser::parse(&line)
            .map_err(|e| format!("Forge can't read this line: {}.", e.to_string().lines().next().unwrap_or("")))?;
        let cwd = match self.cwd {
            Some(c) if c.is_absolute() => c,
            Some(c) => std::env::current_dir().map_err(|e| e.to_string())?.join(c),
            None => std::env::current_dir().map_err(|e| e.to_string())?,
        };
        if !cwd.is_dir() {
            return Err(format!("The folder {} does not exist.", cwd.display()));
        }
        let mut env: HashMap<OsString, OsString> =
            if self.inherit_env { std::env::vars_os().collect() } else { HashMap::new() };
        for (k, v) in self.env {
            env.insert(k.into(), v.into());
        }

        let (out_r, out_w) = deno_task_shell::pipe();
        let (err_r, err_w) = deno_task_shell::pipe();
        // Every program this line starts (grandchildren too) writes into these two pipes, so
        // stop/kill can find them; deno_task_shell only signals the program it started itself.
        let pipes = [pipe_id(&out_r), pipe_id(&err_r)].into_iter().flatten().collect();
        let sink = Arc::new(Mutex::new(on_output));
        let readers = vec![reader(out_r, Stream::Stdout, sink.clone()), reader(err_r, Stream::Stderr, sink)];
        let (kill_tx, mut kill_rx) = tokio::sync::mpsc::unbounded_channel::<SignalKind>();
        let code = Arc::new(Mutex::new(None));
        let code2 = code.clone();
        let thread = std::thread::Builder::new()
            .name("forge-shell".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(_) => return 1,
                };
                let local = tokio::task::LocalSet::new();
                let c = local.block_on(&rt, async move {
                    let kill = KillSignal::default();
                    let k2 = kill.clone();
                    tokio::task::spawn_local(async move {
                        while let Some(sig) = kill_rx.recv().await {
                            k2.send(sig);
                        }
                    });
                    let state = ShellState::new(env, cwd, custom_commands(), kill);
                    // Empty stdin: a pipe whose writer is already closed.
                    let (stdin, stdin_w) = deno_task_shell::pipe();
                    drop(stdin_w);
                    deno_task_shell::execute_with_pipes(list, state, stdin, out_w, err_w).await
                });
                *code2.lock().unwrap_or_else(|p| p.into_inner()) = Some(c);
                c
            })
            .map_err(|e| format!("Forge could not start a thread for this command: {e}."))?;
        Ok(Handle { thread: Some(thread), readers, kill_tx, code, pipes })
    }

    /// Run to the end and collect all output. Handy for jobs and checks.
    pub fn output(self) -> Result<Output, String> {
        let buf = Arc::new(Mutex::new((String::new(), String::new())));
        let b2 = buf.clone();
        let h = self.spawn(move |s, l| {
            let mut g = b2.lock().unwrap_or_else(|p| p.into_inner());
            let t = if s == Stream::Stdout { &mut g.0 } else { &mut g.1 };
            t.push_str(l);
            t.push('\n');
        })?;
        let code = h.wait();
        let (stdout, stderr) = std::mem::take(&mut *buf.lock().unwrap_or_else(|p| p.into_inner()));
        Ok(Output { code, stdout, stderr })
    }
}

/// Everything a finished command printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// A running command. Dropping it leaves the command running; call [`Handle::kill`] to stop it.
pub struct Handle {
    thread: Option<JoinHandle<i32>>,
    readers: Vec<JoinHandle<()>>,
    kill_tx: tokio::sync::mpsc::UnboundedSender<SignalKind>,
    code: Arc<Mutex<Option<i32>>>,
    /// The output pipes as the system names them (`pipe:[123]` on Linux).
    pipes: Vec<String>,
}

impl Handle {
    /// Wait for the end. Returns the exit code (128 + signal when stopped). All output has been
    /// delivered when this returns.
    pub fn wait(mut self) -> i32 {
        let code = self.thread.take().map(|t| t.join().unwrap_or(1)).unwrap_or(1);
        for r in self.readers.drain(..) {
            let _ = r.join();
        }
        code
    }
    /// The exit code if it has finished, without waiting.
    pub fn try_wait(&self) -> Option<i32> {
        *self.code.lock().unwrap_or_else(|p| p.into_inner())
    }
    pub fn is_running(&self) -> bool {
        self.try_wait().is_none()
    }
    /// Ask it to stop (SIGTERM; on Windows the programs it started are ended).
    pub fn stop(&self) {
        let _ = self.kill_tx.send(SignalKind::SIGTERM);
        signal_tree(&self.pipes, "TERM");
    }
    /// Stop it now (SIGKILL), with every program it started (grandchildren included).
    pub fn kill(&self) {
        let _ = self.kill_tx.send(SignalKind::SIGKILL);
        // Twice: a program may start another one between the look and the kill.
        signal_tree(&self.pipes, "KILL");
        signal_tree(&self.pipes, "KILL");
    }
}

#[cfg(target_os = "linux")]
fn pipe_id(r: &ShellPipeReader) -> Option<String> {
    use std::os::fd::AsRawFd;
    let fd = match r {
        ShellPipeReader::OsPipe(p) => p.as_raw_fd(),
        ShellPipeReader::StdFile(f) => f.as_raw_fd(),
    };
    let link = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()?;
    let link = link.to_string_lossy().into_owned();
    link.starts_with("pipe:").then_some(link)
}

#[cfg(not(target_os = "linux"))]
fn pipe_id(_r: &ShellPipeReader) -> Option<String> {
    None
}

/// Send `sig` (`TERM` or `KILL`) to every other process that holds one of `pipes` open, and to all
/// their descendants. Linux only (reads `/proc`); on Windows deno_task_shell's job object ends the
/// tree; on macOS only the program the line started is signalled.
fn signal_tree(pipes: &[String], sig: &str) {
    let pids = tree_pids(pipes);
    if !pids.is_empty() {
        let _ = std::process::Command::new("kill")
            .arg("-s")
            .arg(sig)
            .args(pids.iter().map(|p| p.to_string()))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

#[cfg(target_os = "linux")]
fn tree_pids(pipes: &[String]) -> Vec<u32> {
    if pipes.is_empty() {
        return Vec::new();
    }
    let me = std::process::id();
    let Ok(rd) = std::fs::read_dir("/proc") else { return Vec::new() };
    let all: Vec<u32> = rd.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok()).filter(|p| *p != me).collect();
    let holds = |pid: u32| {
        std::fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
            fds.filter_map(|e| e.ok()).any(|e| std::fs::read_link(e.path()).is_ok_and(|l| pipes.iter().any(|p| l.as_os_str() == p.as_str())))
        })
    };
    let parent = |pid: u32| -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (name) state ppid ...`; the name may hold spaces and parentheses.
        stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
    };
    let parents: Vec<(u32, Option<u32>)> = all.iter().map(|p| (*p, parent(*p))).collect();
    let mut found: Vec<u32> = all.iter().copied().filter(|p| holds(*p)).collect();
    // Add descendants (programs that moved their output elsewhere) until nothing new turns up.
    loop {
        let more: Vec<u32> =
            parents.iter().filter(|(p, pp)| !found.contains(p) && pp.is_some_and(|pp| found.contains(&pp))).map(|(p, _)| *p).collect();
        if more.is_empty() {
            break;
        }
        found.extend(more);
    }
    found
}

#[cfg(not(target_os = "linux"))]
fn tree_pids(_pipes: &[String]) -> Vec<u32> {
    Vec::new()
}

impl Handle {
}

fn reader<F>(mut r: ShellPipeReader, stream: Stream, sink: Arc<Mutex<F>>) -> JoinHandle<()>
where
    F: FnMut(Stream, &str) + Send + 'static,
{
    std::thread::spawn(move || {
        let mut pending: Vec<u8> = Vec::new();
        let mut buf = [0u8; 8192];
        let emit = |bytes: &[u8]| {
            let mut s = String::from_utf8_lossy(bytes).into_owned();
            if s.ends_with('\r') {
                s.pop();
            }
            let mut f = sink.lock().unwrap_or_else(|p| p.into_inner());
            (*f)(stream, &s);
        };
        loop {
            let n = match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            pending.extend_from_slice(&buf[..n]);
            while let Some(i) = pending.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = pending.drain(..=i).collect();
                emit(&line[..line.len() - 1]);
            }
            // No line ending in sight: hand it over in pieces instead of growing without end.
            while pending.len() > MAX_LINE {
                let mut cut = MAX_LINE;
                // Don't split a UTF-8 character (continuation bytes are 10xxxxxx).
                while cut > MAX_LINE - 3 && pending[cut] & 0xC0 == 0x80 {
                    cut -= 1;
                }
                let piece: Vec<u8> = pending.drain(..cut).collect();
                emit(&piece);
            }
        }
        if !pending.is_empty() {
            emit(&pending);
        }
    })
}

type LocalFut = Pin<Box<dyn Future<Output = ExecuteResult> + 'static>>;

/// `[ ... ]`: the same as `test ...` with a closing `]`, so it behaves the same on every system.
struct Bracket;

impl ShellCommand for Bracket {
    fn execute(&self, mut ctx: ShellCommandContext) -> LocalFut {
        if ctx.args.last().map(|a| a == "]").unwrap_or(false) {
            ctx.args.pop();
            let mut args = vec![OsString::from("test")];
            args.append(&mut ctx.args);
            (ctx.execute_command_args)(ExecuteCommandArgsContext {
                args,
                state: ctx.state,
                stdin: ctx.stdin,
                stdout: ctx.stdout,
                stderr: ctx.stderr,
            })
        } else {
            let _ = ctx.stderr.write_line("[: missing `]`");
            Box::pin(std::future::ready(ExecuteResult::from_exit_code(2)))
        }
    }
}

fn custom_commands() -> HashMap<String, Rc<dyn ShellCommand>> {
    let mut m: HashMap<String, Rc<dyn ShellCommand>> = HashMap::new();
    m.insert("[".to_string(), Rc::new(Bracket));
    m
}

/// Where bash lives on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bash {
    /// A bash program (Linux, macOS, Git Bash on Windows).
    Native(PathBuf),
    /// `wsl.exe` on Windows: scripts run as `wsl.exe bash <script>`.
    Wsl(PathBuf),
}

const NO_BASH: &str = "Forge found no bash on this computer, and this app's command is a .sh script. \
Install Git for Windows (it brings Git Bash) or WSL, then start it again.";

/// Find bash. macOS/Linux: `bash` on the PATH. Windows: Git Bash in the usual places, then `wsl.exe`.
pub fn find_bash() -> Result<Bash, String> {
    find_bash_with(&|k| std::env::var_os(k))
}

/// [`find_bash`] with a custom environment lookup (for tests).
pub fn find_bash_with(var: &dyn Fn(&str) -> Option<OsString>) -> Result<Bash, String> {
    if cfg!(windows) {
        let mut cands: Vec<PathBuf> = Vec::new();
        for k in ["ProgramW6432", "ProgramFiles", "ProgramFiles(x86)"] {
            if let Some(p) = var(k) {
                cands.push(Path::new(&p).join("Git").join("bin").join("bash.exe"));
            }
        }
        if let Some(p) = var("LOCALAPPDATA") {
            cands.push(Path::new(&p).join("Programs").join("Git").join("bin").join("bash.exe"));
        }
        if let Some(p) = var("USERPROFILE") {
            cands.push(Path::new(&p).join("scoop").join("apps").join("git").join("current").join("bin").join("bash.exe"));
        }
        // git.exe on the PATH lives in <git>\cmd or <git>\bin; bash is in <git>\bin.
        if let Some(git) = which_in(var("PATH"), "git.exe")
            && let Some(root) = git.parent().and_then(|p| p.parent()) {
                cands.push(root.join("bin").join("bash.exe"));
            }
        if let Some(b) = cands.into_iter().find(|p| p.is_file()) {
            return Ok(Bash::Native(b));
        }
        let sysroot = var("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        let wsl = sysroot.join("System32").join("wsl.exe");
        if wsl.is_file() {
            return Ok(Bash::Wsl(wsl));
        }
        Err(NO_BASH.to_string())
    } else {
        if let Some(b) = which_in(var("PATH"), "bash") {
            return Ok(Bash::Native(b));
        }
        for p in ["/bin/bash", "/usr/bin/bash", "/usr/local/bin/bash", "/opt/homebrew/bin/bash"] {
            if Path::new(p).is_file() {
                return Ok(Bash::Native(PathBuf::from(p)));
            }
        }
        Err(NO_BASH.replace("Install Git for Windows (it brings Git Bash) or WSL", "Install bash"))
    }
}

fn which_in(path: Option<OsString>, exe: &str) -> Option<PathBuf> {
    std::env::split_paths(&path?).map(|d| d.join(exe)).find(|p| p.is_file())
}

/// The built-in-shell line that runs a script line (`x.sh a b` or `bash x.sh a b`) in `bash`.
pub fn script_line(run: &str, bash: &Bash) -> String {
    let run = run.trim();
    let rest = match run.split_once(char::is_whitespace) {
        Some((first, rest)) if first == "bash" || first == "sh" => rest.trim_start(),
        _ => run,
    };
    match bash {
        Bash::Native(p) => format!("{} {rest}", quote(&p.to_string_lossy())),
        Bash::Wsl(p) => format!("{} bash {}", quote(&p.to_string_lossy()), rest.replace('\\', "/")),
    }
}

/// Single-quote a word for the built-in shell.
pub fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r#"'"'"'"#))
}
