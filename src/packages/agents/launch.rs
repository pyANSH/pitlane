//! Starting an agent on a job: a T3 Code thread (`t3 thread start`) or a Claude Code session (`claude -p` in the
//! project folder). Behind the [`Launcher`] trait so tests (and other front ends later) swap it out.
//!
//! T3 Code on a computer (checked on a real install, 0.1.16-nightly): data under `$T3CODE_HOME` or `~/.t3`; its CLI on
//! PATH as `t3` or in `~/.t3/wsl-runtime/<hash>/t3` (the most recent one marked `.t3code-wsl-runtime-selected`). That
//! CLI is T3's own trusted local client: run as the same user on the same computer it reaches the running T3 server
//! (`userdata/server-runtime.json`) with T3's own local credentials, so Forge never reads a T3 token and nothing needs
//! pairing (`t3 pair` / `t3 auth pairing` are for other devices). The CLI:
//! `t3 thread start [--title T] [--provider P --model M --option effort=E] [--worktree BASE --branch B] --json
//! <project path> -` (message on stdin) prints the thread (`threadId`, `link`: `https://app.t3.codes/threads/..`);
//! `t3 thread show <id> --json --messages 0` its `status` (`running`, `completed`...), `waitingForInput` and
//! `settled`; `t3 project add <path>` adds a folder T3 doesn't know (`thread start` then says "No T3 Code project
//! matches '<path>'"); `t3 thread list --json --project <path>` is the reach test (starts nothing).
//!
//! Claude Code: `claude -p --output-format json [--model M] [--effort E] --permission-mode acceptEdits --allowedTools
//! mcp__forge,mcp__plugin_forge_forge [--mcp-config <forge>]` with the brief on stdin, in the project folder, under the
//! person's own Claude home ([`claude_run_home`]: `$CLAUDE_CONFIG_DIR`, the default one or a T3 provider's, the first
//! with Forge's tools); `--mcp-config` adds Forge's server only when that home doesn't have it. Forge's own tools gate
//! what needs the person (approvals in the window), so a headless run may call them without a prompt. Its result
//! (`session_id`, `is_error`) lands in `<data>/agents/runs/<job>.json`. `claude --version` is the reach test.

use crate::engine::Engine;
use crate::platform;
use crate::supervisor::run_capture;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The agent tool a job goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Tool {
    #[serde(rename = "t3")]
    T3,
    #[serde(rename = "claude-code")]
    Claude,
}

impl Tool {
    pub fn parse(s: &str) -> Option<Tool> {
        match s {
            "t3" => Some(Tool::T3),
            "claude-code" | "claude" => Some(Tool::Claude),
            _ => None,
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            Tool::T3 => "t3",
            Tool::Claude => "claude-code",
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Tool::T3 => "T3 Code",
            Tool::Claude => "Claude Code",
        }
    }
}

/// What to start.
#[derive(Clone, Debug, Default)]
pub struct LaunchReq {
    pub job: String,
    pub tool: Option<Tool>,
    pub dir: PathBuf,
    pub title: String,
    pub brief: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// T3's provider instance (`claudeAgent`, `codex`...): needed with a model.
    pub provider: Option<String>,
    /// Run in a new worktree from this base (T3 makes it), on `branch`.
    pub worktree: Option<String>,
    pub branch: Option<String>,
}

/// A started agent: its thread (T3 thread id or `claude:<job>`) and a link to open it.
#[derive(Clone, Debug, PartialEq)]
pub struct Launched {
    pub thread: String,
    pub link: Option<String>,
}

/// Where a thread is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Running,
    Waiting,
    Done,
    Failed,
}

impl RunState {
    pub fn word(self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Waiting => "waiting",
            RunState::Done => "done",
            RunState::Failed => "failed",
        }
    }
}

pub trait Launcher: Send + Sync {
    /// Whether `tool` can be started here, without starting anything: how Forge reaches it, or why it can't.
    fn available(&self, _e: &Engine, _tool: Tool) -> Result<String, String> {
        Err("not on this computer".into())
    }
    /// Settings > Agents > Test: proves Forge reaches the tool (T3's server answers, `claude` runs), starts nothing.
    fn probe(&self, e: &Engine, tool: Tool) -> Result<String, String> {
        self.available(e, tool)
    }
    fn launch(&self, e: &Engine, r: &LaunchReq) -> Result<Launched, String>;
    /// The thread's state now; None when it can't be told (keep what is recorded).
    fn status(&self, e: &Engine, tool: Tool, thread: &str) -> Option<RunState>;
    /// Stops a run Forge started (best effort).
    fn cancel(&self, _e: &Engine, _tool: Tool, _thread: &str) {}
}

// the registry: one launcher per engine (tests register a mock for their own engine) --------------------------------

type Reg = Mutex<Vec<(PathBuf, Arc<dyn Launcher>)>>;
static REG: Reg = Mutex::new(vec![]);

/// Uses `l` for this engine's jobs (tests).
#[allow(dead_code)]
pub fn set_launcher(e: &Engine, l: Arc<dyn Launcher>) {
    let mut g = REG.lock().unwrap();
    g.retain(|(d, _)| d != &e.data);
    g.push((e.data.clone(), l));
}

/// This engine's launcher: the registered one, else the real one (in tests: one that starts nothing).
pub fn launcher(e: &Engine) -> Arc<dyn Launcher> {
    if let Some((_, l)) = REG.lock().unwrap().iter().find(|(d, _)| d == &e.data) {
        return l.clone();
    }
    if cfg!(test) { Arc::new(Nothing) } else { Arc::new(Real) }
}

/// Tests' default: never starts a process.
struct Nothing;
impl Launcher for Nothing {
    fn launch(&self, _e: &Engine, _r: &LaunchReq) -> Result<Launched, String> {
        Err("no agent is started in tests".into())
    }
    fn status(&self, _e: &Engine, _tool: Tool, _thread: &str) -> Option<RunState> {
        None
    }
}

// T3 Code -----------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct T3 {
    pub cli: Option<String>,
    pub cli_from: Option<String>,
    /// T3's server (from `userdata/server-runtime.json`) and whether it answers.
    pub server: Option<String>,
    pub server_up: bool,
    /// Its data folder (`$T3CODE_HOME` or `~/.t3`).
    pub home: String,
    /// The running server's version (`serverVersion`).
    pub version: Option<String>,
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

/// T3's data folder.
pub fn t3_home(home: &Path) -> PathBuf {
    std::env::var_os("T3CODE_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".t3"))
}

/// T3's worktrees and the thread each belongs to (normalized folder -> thread id), from T3's own database
/// (`userdata/statev2.sqlite`, table `projection_threads`), opened read-only. Empty when it can't be read.
pub fn t3_worktree_threads(t3home: &Path) -> std::collections::BTreeMap<String, String> {
    let file = t3home.join("userdata").join("statev2.sqlite");
    let mut out = std::collections::BTreeMap::new();
    if !file.is_file() {
        return out;
    }
    let Ok(c) = rusqlite::Connection::open_with_flags(&file, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return out };
    let _ = c.busy_timeout(Duration::from_millis(500));
    let rows: rusqlite::Result<Vec<(String, String)>> = c
        .prepare("SELECT thread_id, worktree_path FROM projection_threads WHERE worktree_path IS NOT NULL AND worktree_path != '' AND deleted_at IS NULL")
        .and_then(|mut st| st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect());
    for (thread, path) in rows.unwrap_or_default() {
        out.insert(crate::instances::norm(Path::new(&path)), thread);
    }
    out
}

/// T3's own runtime folder: the selected runtime first, newest first.
pub fn runtime_cli(t3home: &Path) -> Option<PathBuf> {
    let base = t3home.join("wsl-runtime");
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&base).ok()?.flatten().map(|e| e.path()).filter(|p| p.join(exe("t3")).is_file()).collect();
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    dirs.sort_by_key(|d| {
        let mark = d.join(".t3code-wsl-runtime-selected");
        let when = mtime(&mark).max(mtime(&d.join(exe("t3"))));
        (!mark.exists(), std::cmp::Reverse(when))
    });
    dirs.first().map(|d| d.join(exe("t3")))
}

/// `server-runtime.json` -> its origin (loopback only) and port.
pub fn server_of(text: &str) -> Option<(String, u16)> {
    let v: Value = serde_json::from_str(text).ok()?;
    let port = v["port"].as_u64().and_then(|p| u16::try_from(p).ok())?;
    let origin = v["origin"].as_str().filter(|o| o.starts_with("http://127.0.0.1") || o.starts_with("http://localhost")).map(String::from).unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    Some((origin, port))
}

pub fn detect_t3(home: &Path) -> T3 {
    let t3home = t3_home(home);
    let (cli, from) = match platform::which("t3") {
        Some(p) => (Some(p), Some("PATH")),
        None => match runtime_cli(&t3home) {
            Some(p) => (Some(p), Some("T3 runtime")),
            None => (None, None),
        },
    };
    let runtime = std::fs::read_to_string(t3home.join("userdata").join("server-runtime.json")).ok();
    let server = runtime.as_deref().and_then(server_of);
    let version = runtime.and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| v["serverVersion"].as_str().map(String::from));
    T3 {
        version,
        cli: cli.map(|p| p.to_string_lossy().into_owned()),
        cli_from: from.map(String::from),
        server_up: server.as_ref().is_some_and(|(_, p)| platform::port_open(*p)),
        server: server.map(|s| s.0),
        home: t3home.to_string_lossy().into_owned(),
    }
}

/// `t3 thread start` arguments (the message comes on stdin: `-`).
pub fn t3_args(r: &LaunchReq) -> Vec<String> {
    let mut a: Vec<String> = vec!["thread".into(), "start".into(), "--json".into(), "--title".into(), r.title.clone()];
    if let (Some(p), Some(m)) = (&r.provider, &r.model) {
        a.extend(["--provider".into(), p.clone(), "--model".into(), m.clone()]);
        if let Some(x) = &r.effort {
            a.extend(["--option".into(), format!("effort={x}")]);
        }
    }
    if let Some(w) = &r.worktree {
        a.extend(["--worktree".into(), w.clone()]);
        if let Some(b) = &r.branch {
            a.extend(["--branch".into(), b.clone()]);
        }
    }
    a.push(platform::native_path(&r.dir.to_string_lossy()).to_string_lossy().into_owned());
    a.push("-".into());
    a
}

/// The thread `t3 thread start --json` printed (its JSON, or the bare id on the last line).
pub fn t3_started(out: &str) -> Option<Launched> {
    let start = out.find('{');
    if let Some(v) = start.and_then(|i| serde_json::from_str::<Value>(out[i..].trim()).ok()) {
        let id = v["threadId"].as_str().or(v["id"].as_str()).or(v["thread"]["threadId"].as_str())?;
        let link = v["link"].as_str().or(v["thread"]["link"].as_str()).map(String::from);
        return Some(Launched { thread: id.to_string(), link });
    }
    let last = out.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    (last.len() >= 8 && last.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).then(|| Launched { thread: last.to_string(), link: None })
}

/// `t3 thread show --json` -> a state.
pub fn t3_state(v: &Value) -> Option<RunState> {
    let t = if v["thread"].is_object() { &v["thread"] } else { v };
    if t["waitingForInput"] == true {
        return Some(RunState::Waiting);
    }
    let s = t["status"].as_str()?;
    Some(match s {
        "running" | "starting" | "queued" => RunState::Running,
        "error" | "failed" | "interrupted" | "stopped" => RunState::Failed,
        _ => RunState::Done,
    })
}

/// `t3`'s error in plain words.
pub fn t3_error(out: &str) -> String {
    if out.contains("DesktopAppUnreachable") || out.contains("ECONNREFUSED") {
        return "T3 Code isn't running. Start it, then try again.".into();
    }
    if let Some(i) = out.find("Error: ") {
        return out[i + 7..].lines().next().unwrap_or("").trim().to_string();
    }
    let t = out.trim();
    if t.is_empty() { "T3 Code didn't start the thread".into() } else { t.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect() }
}

fn run_with_stdin(mut c: Command, input: &str, timeout: Duration) -> Result<(i32, String), String> {
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|x| x.to_string())?;
    if let Some(mut si) = child.stdin.take() {
        let _ = si.write_all(input.as_bytes());
    }
    let start = std::time::Instant::now();
    loop {
        if let Some(st) = child.try_wait().map_err(|x| x.to_string())? {
            let out = child.wait_with_output().map_err(|x| x.to_string())?;
            let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            return Ok((st.code().unwrap_or(1), text));
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            return Err("timed out".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `t3 thread start` refused the folder because T3 has no project there (add it, then start again).
pub fn t3_needs_project(out: &str) -> bool {
    let l = out.to_lowercase();
    l.contains("project") && (l.contains("no t3 code project matches") || l.contains("not found") || l.contains("no project"))
}

/// `t3 thread list --project` as a reach test: a list, or "no project there", both mean T3's server answered.
pub fn t3_probe_answer(code: i32, out: &str) -> Result<(), String> {
    if code == 0 || out.contains("No T3 Code project matches") {
        return Ok(());
    }
    Err(t3_error(out))
}

/// T3 Code here and running: how Forge reaches it, or why it can't.
pub fn t3_reach(t: &T3) -> Result<String, String> {
    let Some(cli) = &t.cli else { return Err("T3 Code isn't on this computer (no `t3` on PATH or in its runtime folder).".into()) };
    if !t.server_up {
        return Err("T3 Code isn't running. Open it, then try again.".into());
    }
    let ver = t.version.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
    Ok(format!("T3 Code{ver} at {} through its own `t3` CLI ({}: {cli})", t.server.as_deref().unwrap_or("this computer"), t.cli_from.as_deref().unwrap_or("found")))
}

fn t3_probe(e: &Engine) -> Result<String, String> {
    let t = detect_t3(&platform::home());
    let how = t3_reach(&t)?;
    let dir = e.data.join("agents").join("workspace");
    let _ = std::fs::create_dir_all(&dir);
    let mut c = Command::new(t.cli.as_deref().unwrap_or("t3"));
    c.args(["thread", "list", "--json", "--project"]).arg(platform::native_path(&dir.to_string_lossy()));
    let (code, out) = run_capture(&mut c, Duration::from_secs(20))?;
    t3_probe_answer(code, &out).map(|_| format!("{how} answered."))
}

fn t3_start(r: &LaunchReq) -> Result<Launched, String> {
    let t = detect_t3(&platform::home());
    t3_reach(&t)?;
    let Some(cli) = t.cli else { return Err("T3 Code isn't on this computer.".into()) };
    let go = || {
        let mut c = Command::new(&cli);
        c.args(t3_args(r)).current_dir(&r.dir);
        run_with_stdin(c, &r.brief, Duration::from_secs(60))
    };
    let (mut code, mut out) = go()?;
    // A folder T3 doesn't know yet: add it as a project, once.
    if code != 0 && t3_needs_project(&out) {
        let mut add = Command::new(&cli);
        add.args(["project", "add"]).arg(platform::native_path(&r.dir.to_string_lossy()));
        let _ = run_capture(&mut add, Duration::from_secs(30));
        (code, out) = go()?;
    }
    if code != 0 {
        return Err(t3_error(&out));
    }
    t3_started(&out).ok_or_else(|| format!("T3 Code started something but Forge couldn't read its thread id: {}", t3_error(&out)))
}

fn t3_status(thread: &str) -> Option<RunState> {
    let cli = detect_t3(&platform::home()).cli?;
    let (code, out) = run_capture(Command::new(cli).args(["thread", "show", "--json", "--messages", "0", thread]), Duration::from_secs(20)).ok()?;
    if code != 0 {
        return None;
    }
    let v: Value = serde_json::from_str(out.get(out.find('{')?..)?.trim()).ok()?;
    t3_state(&v)
}

// Claude Code ---------------------------------------------------------------------------------------------------------------

/// Forge's tools, allowed in a headless run (`forge` from connect, `plugin_forge_forge` from the plugin).
pub const CLAUDE_FORGE_TOOLS: &str = "mcp__forge,mcp__plugin_forge_forge";

/// `claude -p` arguments (the brief comes on stdin). `mcp`: Forge's server as `--mcp-config` JSON, when the Claude home
/// the run uses doesn't have it.
pub fn claude_args(r: &LaunchReq, mcp: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec!["-p".into(), "--output-format".into(), "json".into(), "--permission-mode".into(), "acceptEdits".into(), "--allowedTools".into(), CLAUDE_FORGE_TOOLS.into()];
    if let Some(m) = mcp {
        a.extend(["--mcp-config".into(), m.to_string()]);
    }
    if let Some(m) = &r.model {
        a.extend(["--model".into(), m.clone()]);
    }
    if let Some(x) = &r.effort {
        a.extend(["--effort".into(), x.clone()]);
    }
    a
}

/// Claude's `--output-format json` result -> (session id, failed).
pub fn claude_result(text: &str) -> Option<(Option<String>, bool)> {
    let v: Value = serde_json::from_str(text.get(text.find('{')?..)?.trim()).ok()?;
    Some((v["session_id"].as_str().map(String::from), v["is_error"] == true || v["subtype"].as_str().is_some_and(|s| s.starts_with("error"))))
}

fn children() -> &'static Mutex<HashMap<String, Child>> {
    static C: std::sync::OnceLock<Mutex<HashMap<String, Child>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

fn runs_dir(e: &Engine) -> PathBuf {
    e.data.join("agents").join("runs")
}

/// The Claude Code home a run uses, of the person's own: `$CLAUDE_CONFIG_DIR`, the default one, then T3 Code's Claude
/// homes; the first with Forge's tools, else the first that exists (else the default). Returns the home, the
/// `CLAUDE_CONFIG_DIR` to run with (None: the default home) and whether Forge's tools are in it.
pub fn claude_run_home(h: &super::connect::Homes) -> (super::connect::ClaudeHome, Option<PathBuf>, bool) {
    use super::connect::{ClaudeHome, T3_SETTINGS, claude_connected, t3_providers};
    let default = ClaudeHome::of(&h.home, None);
    let mut cands: Vec<(ClaudeHome, Option<PathBuf>)> = vec![];
    if let Some(d) = &h.claude_config_dir {
        cands.push((ClaudeHome::of(&h.home, Some(d)), Some(d.clone())));
    }
    cands.push((default.clone(), None));
    if let Some(s) = std::fs::read_to_string(h.t3_home.join(T3_SETTINGS)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        for (_, home) in t3_providers(h, &s).0 {
            let cfg = (home != default).then(|| home.dir.clone());
            cands.push((home, cfg));
        }
    }
    cands.dedup_by(|a, b| a.0 == b.0);
    let exists = |c: &ClaudeHome| c.dir.is_dir() || c.json.is_file();
    if let Some((home, cfg)) = cands.iter().find(|(c, _)| exists(c) && claude_connected(c)) {
        return (home.clone(), cfg.clone(), true);
    }
    let (home, cfg) = cands.iter().find(|(c, _)| exists(c)).cloned().unwrap_or((default, None));
    let on = claude_connected(&home);
    (home, cfg, on)
}

/// `claude` with the run's Claude home.
fn claude_cmd(claude: &Path, cfg: Option<&Path>) -> Command {
    let mut c = Command::new(claude);
    match cfg {
        Some(d) => c.env("CLAUDE_CONFIG_DIR", d),
        None => c.env_remove("CLAUDE_CONFIG_DIR"),
    };
    c
}

fn claude_reach(e: &Engine) -> Result<(PathBuf, String), String> {
    let (claude, from) = crate::ext::setup::agent::find_claude(&platform::home()).ok_or("Claude Code isn't on this computer (no `claude` found).")?;
    let (home, _, on) = claude_run_home(&super::homes(e));
    let tools = if on { "Forge's tools connected" } else { "Forge's tools added for each run" };
    Ok((claude.clone(), format!("Claude Code ({from}: {}) with your config in {}, {tools}", claude.display(), home.dir.display())))
}

fn claude_probe(e: &Engine) -> Result<String, String> {
    let (claude, how) = claude_reach(e)?;
    let (_, cfg, _) = claude_run_home(&super::homes(e));
    let (code, out) = run_capture(claude_cmd(&claude, cfg.as_deref()).arg("--version"), Duration::from_secs(20))?;
    if code != 0 {
        return Err(format!("`claude --version` failed: {}", out.trim().chars().take(200).collect::<String>()));
    }
    Ok(format!("{how}: {} answered.", out.lines().next().unwrap_or("").trim()))
}

fn claude_start(e: &Engine, r: &LaunchReq) -> Result<Launched, String> {
    let (claude, _) = crate::ext::setup::agent::find_claude(&platform::home()).ok_or("Claude Code isn't on this computer.")?;
    let (_, cfg, connected) = claude_run_home(&super::homes(e));
    let mcp = (!connected).then(|| json!({"mcpServers": {"forge": super::connect::server_entry(&super::connect::Cmd::exe(&super::this_exe()))}}).to_string());
    let dir = runs_dir(e);
    std::fs::create_dir_all(&dir).map_err(|x| x.to_string())?;
    let out = std::fs::File::create(dir.join(format!("{}.json", r.job))).map_err(|x| x.to_string())?;
    let err = std::fs::File::create(dir.join(format!("{}.err", r.job))).map_err(|x| x.to_string())?;
    let mut c = claude_cmd(&claude, cfg.as_deref());
    c.args(claude_args(r, mcp.as_deref())).current_dir(&r.dir).stdin(Stdio::piped()).stdout(out).stderr(err);
    let mut child = c.spawn().map_err(|x| format!("couldn't start Claude Code: {x}"))?;
    if let Some(mut si) = child.stdin.take() {
        si.write_all(r.brief.as_bytes()).map_err(|x| x.to_string())?;
    }
    let thread = format!("claude:{}", r.job);
    children().lock().unwrap().insert(thread.clone(), child);
    Ok(Launched { thread, link: None })
}

fn claude_status(e: &Engine, thread: &str) -> Option<RunState> {
    let job = thread.strip_prefix("claude:")?;
    let mut g = children().lock().unwrap();
    if let Some(ch) = g.get_mut(thread) {
        match ch.try_wait() {
            Ok(None) => return Some(RunState::Running),
            _ => {
                g.remove(thread);
            }
        }
    }
    drop(g);
    let text = std::fs::read_to_string(runs_dir(e).join(format!("{job}.json"))).unwrap_or_default();
    Some(match claude_result(&text) {
        Some((_, false)) => RunState::Done,
        _ => RunState::Failed,
    })
}

/// The real one: `t3` and `claude` on this computer.
pub struct Real;
impl Launcher for Real {
    fn available(&self, e: &Engine, tool: Tool) -> Result<String, String> {
        match tool {
            Tool::T3 => t3_reach(&detect_t3(&platform::home())),
            Tool::Claude => claude_reach(e).map(|x| x.1),
        }
    }
    fn probe(&self, e: &Engine, tool: Tool) -> Result<String, String> {
        match tool {
            Tool::T3 => t3_probe(e),
            Tool::Claude => claude_probe(e),
        }
    }
    fn launch(&self, e: &Engine, r: &LaunchReq) -> Result<Launched, String> {
        match r.tool {
            Some(Tool::T3) => t3_start(r),
            Some(Tool::Claude) => claude_start(e, r),
            None => Err("no agent tool is chosen for this job".into()),
        }
    }
    fn status(&self, e: &Engine, tool: Tool, thread: &str) -> Option<RunState> {
        match tool {
            Tool::T3 => t3_status(thread),
            Tool::Claude => claude_status(e, thread),
        }
    }
    fn cancel(&self, _e: &Engine, tool: Tool, thread: &str) {
        if tool == Tool::Claude
            && let Some(mut ch) = children().lock().unwrap().remove(thread)
        {
            let _ = ch.kill();
        }
    }
}

/// What the window and `GET /api/agents` show about the agent tools here.
pub fn detected(home: &Path) -> Value {
    let claude = crate::ext::setup::agent::find_claude(home);
    json!({
        "t3": detect_t3(home),
        "claude": claude.as_ref().map(|c| c.0.to_string_lossy().into_owned()),
        "claudeFrom": claude.map(|c| c.1),
    })
}
