//! Forge native: one binary for Windows, macOS and Linux.
//!   forge                 Windows: open the window; elsewhere the usage text
//!   forge ui              open the window (a native app window; starts the engine on demand)
//!   forge daemon          the engine + local API (normally started for you; exits when idle)
//!   forge mcp             MCP over stdio for Claude Code (starts the engine on demand)
//!   forge ls | start | stop | restart | logs | add | open | status | shutdown
//!   forge hook guard-env  Claude Code PreToolUse hook
// The Windows app has no console of its own: started from the Start menu it shows only its window.
#![cfg_attr(all(windows, feature = "ui"), windows_subsystem = "windows")]

mod api;
mod approvals;
mod authority;
mod bring;
mod client;
mod codeindex;
mod command;
mod containers;
#[cfg(test)]
mod doc_counts;
mod deps;
mod disk;
mod engine;
mod enginelock;
mod ext;
mod extras;
mod hook;
mod hash;
mod health;
mod instances;
mod logs;
mod mcp;
mod packages;
mod platform;
mod ports;
mod recents;
mod redact;
mod runtime;
mod runtimes;
mod scout;
mod setupfile;
mod store;
mod supervisor;
mod tz;
#[cfg(feature = "ui")]
mod ui;
mod update;
mod vault;
mod vaultbackup;
mod windowid;
mod workspace;

use serde_json::{Value, json};
use std::io::{BufRead, Write};

const HELP: &str = "forge: one window for every project (Windows, macOS, Linux)

usage:
  forge                         Windows: open Forge; elsewhere this usage text
  forge ui                      open Forge's window
  forge ls                      projects and their services
  forge add <folder>            import a folder
  forge bring [--json] [--apply] [folder...]
                                find projects on this computer (read only); --apply brings in the suggested ones
  forge start <project> [svc]   start in dev mode   (--env <name>)
  forge stop <project> [svc]
  forge restart <project> [svc]
  forge logs <project> [svc]    follow output (Ctrl+C to leave)
  forge open <project>          open in your editor
  forge status                  engine, vault, docker
  forge package [list]          packages (features beyond the core) and their status
  forge package install|uninstall <name>   asks you in the window (uninstall --delete: its data too)
  forge package config <name>   its config file (--project <id>: the project's own)
  forge wsl [use <distro>|off]  Windows: run the engine inside WSL (or back on Windows)
  forge vault backup <file>     the vault's values in one file locked with a passphrase (typed, never an argument)
  forge vault restore <file>    read one back in (--overwrite: replace values already set)
  forge shutdown                stop everything and the engine
  forge engine-id               which engine runs on this data folder (checked against its lock)
  forge window reset [--stop]   forget the trusted Forge window (the next one to start is trusted)
  forge update [now|add <dir>]  self-update: status, check now, add a signed release folder
  forge daemon [--port N] [--stay]  run the engine in the foreground
  forge mcp                     MCP server on stdio (for Claude Code)
  forge hook guard-env          Claude Code hook: keep .env values away from the agent
  forge hook prompt             Claude Code hook: while Forge runs, tell every session to use it

in a folder with a forge.toml (the setup file):
  forge up [app...] [--env NAME]  start from forge.toml        forge down   stop
  forge ps | logs [app] | run <job> | check | init [--force] | add <recipe>
";

fn port() -> u16 {
    client::resolve_port(api::PORT)
}

fn main() {
    // `forge ls | head` must end quietly, not panic on a closed pipe.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Commands typed in cmd or PowerShell print to that console.
    #[cfg(windows)]
    if !args.is_empty() {
        unsafe {
            windows_sys::Win32::System::Console::AttachConsole(windows_sys::Win32::System::Console::ATTACH_PARENT_PROCESS);
        }
    }
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let code = match a.as_slice() {
        #[cfg(feature = "ui")]
        [] if cfg!(windows) => ui::run(),
        [] => {
            print!("{HELP}");
            0
        }
        #[cfg(feature = "ui")]
        ["ui"] => ui::run(),
        #[cfg(not(feature = "ui"))]
        ["ui"] => {
            eprintln!("forge: this build has no window. Open Forge from the Start menu or your apps.");
            1
        }
        ["daemon", rest @ ..] => daemon(rest),
        ["mcp"] => mcp_stdio(),
        ["hook", "guard-env", rest @ ..] => {
            hook::run_guard_env(rest);
            0
        }
        // Always exit 0: Claude Code reads anything else from a hook as a problem, 2 as a block.
        ["hook", "prompt", rest @ ..] => {
            hook::run_prompt(rest);
            0
        }
        // Agent sessions and the phone approval are gone; Claude settings written before still run these hooks, so
        // they stay a quiet exit 0.
        ["hook", "report" | "approve", ..] => 0,
        ["-h" | "--help" | "help"] => {
            print!("{HELP}");
            0
        }
        ["-V" | "--version" | "version"] => {
            println!("forge {} ({})", env!("CARGO_PKG_VERSION"), platform::OS);
            0
        }
        ["wsl", rest @ ..] => wsl_cli(rest),
        ["bring", rest @ ..] => bring_cli(rest),
        ["vault", rest @ ..] => vaultbackup::cli(rest),
        ["update", rest @ ..] => update::cli(port(), rest),
        ["__restart-after", pid, rest @ ..] => {
            update::wait_for_exit(pid);
            daemon(rest.get(1..).unwrap_or(&[]))
        }
        ["__update-watch", rest @ ..] => update::rollback::cli_watch(rest),
        ["__update-restore", rest @ ..] => update::rollback::cli_restore(rest),
        ["background"] => background(),
        ["engine-id"] => engine_id_cli(),
        ["window", "reset", rest @ ..] => window_reset_cli(rest),
        // A setup file's run line in Forge's built-in shell (the supervisor starts them this way; not in the help).
        ["sh", "-c", line] => setupfile::sh_main(line),
        [cmd, rest @ ..] if setupfile::cli::claims(cmd, rest) => setupfile::cli::run(port(), cmd, rest),
        [cmd, rest @ ..] => match ext::cli(cmd, rest) {
            Some(code) => code,
            None => cli(cmd, rest),
        },
    };
    std::process::exit(code);
}

/// `forge background` (what "Start Forge when I sign in" runs): the engine. No window; returns once it runs.
fn background() -> i32 {
    let port = port();
    let c = client::Client::new(port);
    if let Err(e) = c.ensure(port) {
        eprintln!("forge: {e}");
        return 1;
    }
    0
}

/// Linux with glibc: the engine's ~50 threads would each get a malloc arena that keeps its high-water mark (165 MB
/// resident after a day for ~13 MB in use). Two arenas for all of them; call before any thread starts.
pub(crate) fn few_malloc_arenas() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: mallopt only sets an allocator parameter; it is called before the engine starts its threads.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}

/// Linux with glibc: hands freed heap pages back to the system (the engine's idle tick, once a minute).
pub(crate) fn trim_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim is thread-safe and only releases memory the allocator holds free.
    unsafe {
        libc::malloc_trim(0);
    }
}

fn daemon(rest: &[&str]) -> i32 {
    // Before anything else (Linux): no other process of this user reads this one's memory, /proc files or stdin pipe.
    windowid::harden_now();
    few_malloc_arenas();
    let mut port = port();
    let mut stay = false;
    let mut enrol_stdin = false;
    let mut it = rest.iter();
    while let Some(x) = it.next() {
        match *x {
            "--port" => port = it.next().and_then(|p| p.parse().ok()).unwrap_or(port),
            "--stay" => stay = true,
            "--enrol-stdin" => enrol_stdin = true,
            _ => {}
        }
    }
    // The window that starts the engine hands it a one-time enrol secret on stdin (REVIEW-2 N2); nothing else does.
    let enrol = if enrol_stdin { read_enrol_secret() } else { None };
    // One engine per computer: inside WSL, only when Forge on Windows names this distro (or there is none).
    if let Some(why) = crate::runtime::engine_refusal() {
        eprintln!("forge: {why}");
        return 1;
    }
    if let Err(e) = enginelock::claim(&platform::data_dir(), port) {
        eprintln!("forge: {e}");
        return 1;
    }
    let engine = match engine::Engine::open(platform::data_dir()) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("forge: {e}");
            return 1;
        }
    };
    // Long-lived children (adb's server, emulators, tunnels) inherit the engine's working directory: keep it in
    // Forge's own folder so they never lock the folder Forge happened to be started from.
    let _ = std::env::set_current_dir(platform::data_dir());
    engine.store.add_event("forge.start", None, None, &format!("Forge {} started on {}", env!("CARGO_PKG_VERSION"), platform::OS));
    // A bug in a background job or a request is recorded where the person (and `forge events`) can see it: since
    // release builds unwind, it no longer takes the engine down, so it would otherwise go unnoticed.
    {
        let store = engine.store.clone();
        let default = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current().name().unwrap_or("worker").to_string();
            let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
            let msg = crate::api::panic_text(info.payload());
            let text = format!("A bug in Forge ({thread}): {}", crate::redact::scrub(&msg));
            // From another thread: the panicking one may hold the store's lock until it has unwound.
            let store = store.clone();
            std::thread::spawn(move || {
                store.add_event("forge.bug", None, Some(&at), &text);
            });
            default(info);
        }));
    }
    // REVIEW-2 N8: once, every command and setup step gets a record of its own; then no record means not approved.
    crate::authority::baseline_records(&engine);
    engine.spawn_background(!stay);
    // Who this engine is, for the window that started it (the first line on its pipe), and its identity channel.
    announce(&windowid::start(&engine, port, enrol));
    {
        let e = engine.clone();
        let _ = ctrlc_like(move || {
            e.store.add_event("forge.stop", None, None, "Forge's engine was stopped by a signal");
            e.shutdown();
            enginelock::release(&platform::data_dir());
            std::process::exit(0);
        });
    }
    let token = std::env::var("FORGE_TOKEN").ok().filter(|t| !t.is_empty());
    eprintln!("forge: engine on http://127.0.0.1:{port} (data in {})", platform::data_dir().display());
    match api::serve(engine, port, token) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("forge: {e}");
            1
        }
    }
}

/// `forge daemon --enrol-stdin`: the first line on stdin (the window writes it at once), then stdin points at nothing
/// so no child inherits the pipe. None when nothing valid came within a few seconds.
fn read_enrol_secret() -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        let mut input = std::io::stdin().lock();
        while buf.len() < 128 && matches!(input.read(&mut byte), Ok(1)) && byte[0] != b'\n' {
            buf.push(byte[0]);
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).trim().to_string());
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(5)).ok().filter(|s| windowid::valid_enrol_secret(s));
    if let Ok(null) = std::fs::File::open(if cfg!(windows) { "NUL" } else { "/dev/null" }) {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: dup2 onto our own stdin.
            unsafe {
                libc::dup2(null.as_raw_fd(), 0);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::IntoRawHandle;
            // SAFETY: the handle is ours and stays open for the process's life.
            unsafe {
                windows_sys::Win32::System::Console::SetStdHandle(windows_sys::Win32::System::Console::STD_INPUT_HANDLE, null.into_raw_handle() as _);
            }
        }
    }
    got
}

/// Prints the engine's identity line, then (stdout being a pipe) points stdout at nothing: the window that started
/// the engine stops reading after that line, and a later write must not fail.
fn announce(line: &str) {
    use std::io::IsTerminal;
    let mut out = std::io::stdout();
    if out.is_terminal() {
        return;
    }
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
    let Ok(null) = std::fs::OpenOptions::new().write(true).open(if cfg!(windows) { "NUL" } else { "/dev/null" }) else { return };
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: dup2 onto our own stdout.
        unsafe {
            libc::dup2(null.as_raw_fd(), 1);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        // SAFETY: the handle is ours and stays open for the process's life.
        unsafe {
            windows_sys::Win32::System::Console::SetStdHandle(windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE, null.into_raw_handle() as _);
        }
    }
}

/// `forge engine-id`: this data folder's engine identity, from its local socket or pipe, checked against the lock.
fn engine_id_cli() -> i32 {
    match windowid::engine_id(&platform::data_dir()) {
        Ok(id) => {
            println!("{}", serde_json::to_string(&id).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("forge: {e}");
            1
        }
    }
}

/// `forge window reset [--stop]`: forgets the trusted window. Refuses while an engine runs unless `--stop`.
fn window_reset_cli(rest: &[&str]) -> i32 {
    match windowid::reset(&platform::data_dir(), rest.contains(&"--stop")) {
        Ok(true) => {
            println!("The trusted window was forgotten: the next Forge window to start is trusted.");
            0
        }
        Ok(false) => {
            println!("No window was trusted yet.");
            0
        }
        Err(e) => {
            eprintln!("forge: {e}");
            1
        }
    }
}

/// `forge shutdown` when the engine refuses it to the CLI (it is the person's over the API): the engine is stopped
/// the way any program of this user could stop it, as a signal to the process that holds its lock.
fn stop_engine_here() -> Result<Value, String> {
    match runtime::wsl_target() {
        Some(t) => runtime::wsl_shutdown(&t),
        None => enginelock::stop(&platform::data_dir(), std::time::Duration::from_secs(20)),
    }
    .map(|_| Value::Null)
}

/// Stop children on Ctrl+C / SIGTERM so dev servers never outlive the engine.
fn ctrlc_like(f: impl Fn() + Send + Sync + 'static) -> Result<(), ()> {
    static HANDLER: std::sync::OnceLock<Box<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();
    let _ = HANDLER.set(Box::new(f));
    #[cfg(unix)]
    unsafe {
        extern "C" fn on_sig(_: libc::c_int) {
            if let Some(h) = HANDLER.get() {
                std::thread::spawn(|| HANDLER.get().map(|h| h()));
                let _ = h;
            }
        }
        libc::signal(libc::SIGINT, on_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGTERM, on_sig as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
        unsafe extern "system" fn on_ctrl(_: u32) -> i32 {
            if let Some(h) = HANDLER.get() {
                h();
            }
            1
        }
        SetConsoleCtrlHandler(Some(on_ctrl), 1);
    }
    Ok(())
}

/// stdio MCP: one JSON-RPC message per line in, one per line out, forwarded to the engine (started on demand).
fn mcp_stdio() -> i32 {
    let port = port();
    let c = client::Client::new(port);
    if let Err(e) = c.ensure(port) {
        eprintln!("forge: {e}");
        return 1;
    }
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let setup_run = std::env::var("FORGE_SETUP_RUN").ok();
    for line in stdin.lock().lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
        let is_request = msg.get("id").is_some();
        let _ = c.ensure(port); // the engine may have gone idle and exited between calls
        match c.send_mcp(&msg, setup_run.as_deref()) {
            Ok(v) if is_request && !v.is_null() => {
                let _ = writeln!(out, "{v}");
                let _ = out.flush();
            }
            Ok(_) => {}
            Err(e) if is_request => {
                let _ = writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32000, "message": e}}));
                let _ = out.flush();
            }
            Err(_) => {}
        }
    }
    0
}

/// `forge wsl`: where the engine runs (Windows only; the window's welcome tour and Settings do the same).
fn wsl_cli(rest: &[&str]) -> i32 {
    let port = port();
    let c = client::Client::new(port);
    let mut on = |p: runtime::Progress| match p {
        runtime::Progress::Begin(s) => println!("... {s}"),
        runtime::Progress::Done => {}
        runtime::Progress::Line(s) => println!("ok  {s}"),
        runtime::Progress::Note(s) => println!("    {s}"),
    };
    let r = match rest {
        [] => {
            match runtime::load().wsl {
                Some(t) => println!("engine: inside WSL ({}), {}", t.distro, t.forge),
                None => println!("engine: on this computer ({})", platform::OS),
            }
            runtime::distros().map(|ds| {
                for d in ds {
                    println!("  {}{}  WSL {}{}", if d.default { "* " } else { "  " }, d.name, d.version, if d.running { "  running" } else { "" });
                }
            })
        }
        ["use", d] => runtime::switch(&c, port, Some(d), &mut on),
        ["off"] => runtime::switch(&c, port, None, &mut on),
        _ => {
            eprint!("{HELP}");
            return 2;
        }
    };
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("forge: {e}");
            1
        }
    }
}

/// `forge bring`: the Bring list in a terminal (a dry run unless --apply). Good for CI on every OS: no window needed.
fn bring_cli(rest: &[&str]) -> i32 {
    let port = port();
    let c = client::Client::new(port);
    if let Err(e) = c.ensure(port) {
        eprintln!("forge: {e}");
        return 1;
    }
    let as_json = rest.contains(&"--json");
    let apply = rest.contains(&"--apply");
    let places: Vec<String> = rest
        .iter()
        .filter(|x| !x.starts_with("--"))
        .map(|p| std::path::Path::new(p).canonicalize().map(|x| x.to_string_lossy().into_owned()).unwrap_or(p.to_string()))
        .collect();
    let t0 = std::time::Instant::now();
    if let Err(e) = c.send("POST", "/api/bring/scan", &json!({"places": places})) {
        eprintln!("forge: {e}");
        return 1;
    }
    let mut v = Value::Null;
    while t0.elapsed() < std::time::Duration::from_secs(90) {
        std::thread::sleep(std::time::Duration::from_millis(300));
        match c.get("/api/bring?filter=all") {
            Ok(x) if x["scan"]["running"] == false => {
                v = x;
                break;
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("forge: {e}");
                return 1;
            }
        }
    }
    let cands: Vec<Value> = v["candidates"].as_array().cloned().unwrap_or_default();
    if as_json && !apply {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return 0;
    }
    if !as_json {
        for p in v["scan"]["places"].as_array().into_iter().flatten() {
            println!("{:<40} {:>3} projects  {:>3} recent{}", p["label"].as_str().unwrap_or(""), p["count"], p["recent"], if p["checked"] == true { "" } else { "  (not looked in)" });
        }
        println!();
        for c in &cands {
            println!(
                "{} {:<28} {:<12} {:<15} {}",
                if c["preselect"] == true { "[x]" } else { "[ ]" },
                c["name"].as_str().unwrap_or(""),
                c["stack"].as_str().unwrap_or(""),
                c["status"].as_str().unwrap_or(""),
                c["path"].as_str().unwrap_or("")
            );
        }
        println!("\n{} found in {:.1} s, {} suggested{}", cands.len(), t0.elapsed().as_secs_f32(), v["preselected"], if v["scan"]["stoppedEarly"] == true { " (stopped early: some folders are big)" } else { "" });
    }
    if !apply {
        return 0;
    }
    let paths: Vec<&str> = cands.iter().filter(|c| c["preselect"] == true).filter_map(|c| c["path"].as_str()).collect();
    if paths.is_empty() {
        println!("nothing suggested to bring in");
        return 0;
    }
    let id = match c.send("POST", "/api/bring/import", &json!({"paths": paths})) {
        Ok(x) => x["jobId"].as_str().unwrap_or("").to_string(),
        Err(e) => {
            eprintln!("forge: {e}");
            return 1;
        }
    };
    loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        match c.get(&format!("/api/bring/jobs/{id}")) {
            Ok(j) if j["done"] == true => {
                if as_json {
                    println!("{}", serde_json::to_string_pretty(&j).unwrap_or_default());
                } else {
                    for r in j["rows"].as_array().into_iter().flatten() {
                        println!("{:<28} {}", r["name"].as_str().unwrap_or(""), r["detail"].as_str().unwrap_or(""));
                    }
                }
                return 0;
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("forge: {e}");
                return 1;
            }
        }
    }
}

fn cli(cmd: &str, rest: &[&str]) -> i32 {
    let port = port();
    let c = client::Client::new(port);
    let needs_engine = !matches!(cmd, "status" | "shutdown");
    if needs_engine && let Err(e) = c.ensure(port) {
        eprintln!("forge: {e}");
        return 1;
    }
    let mut env: Option<&str> = None;
    let mut pos: Vec<&str> = vec![];
    let mut it = rest.iter();
    while let Some(x) = it.next() {
        if *x == "--env" {
            env = it.next().copied();
        } else {
            pos.push(x);
        }
    }
    let r: Result<Value, String> = match (cmd, pos.as_slice()) {
        ("ls" | "list", _) => c.get("/api/state").map(|s| {
            for p in s["projects"].as_array().into_iter().flatten() {
                println!("{}{}  {}", if p["running"].as_bool() == Some(true) { "● " } else { "○ " }, p["id"].as_str().unwrap_or(""), p["path"].as_str().unwrap_or(""));
                for sv in p["services"].as_array().into_iter().flatten() {
                    println!(
                        "    {:<16} {:<9} {:<6} {}",
                        sv["name"].as_str().unwrap_or(""),
                        sv["state"].as_str().unwrap_or(""),
                        sv["port"].as_u64().map(|p| p.to_string()).unwrap_or_default(),
                        sv["command"].as_str().unwrap_or("")
                    );
                }
            }
            Value::Null
        }),
        ("add", [path]) => {
            let abs = std::path::Path::new(path).canonicalize().map(|p| p.to_string_lossy().into_owned()).unwrap_or(path.to_string());
            c.send("POST", "/api/projects", &json!({"path": abs}))
        }
        ("start", [p, rest @ ..]) => c.send("POST", &format!("/api/projects/{p}/start"), &json!({"service": rest.first(), "environment": env})),
        ("stop", [p, rest @ ..]) => c.send("POST", &format!("/api/projects/{p}/stop"), &json!({"service": rest.first()})),
        ("restart", [p, rest @ ..]) => c.send("POST", &format!("/api/projects/{p}/restart"), &json!({"service": rest.first()})),
        ("open", [p]) => c.send("POST", &format!("/api/projects/{p}/open"), &json!({"what": "editor"})),
        ("logs", [p, rest @ ..]) => {
            let svc = rest.first().copied().unwrap_or("");
            let mut last = 0u64;
            loop {
                match c.get(&format!("/api/logs?project={p}&service={svc}&limit=300")) {
                    Ok(v) => {
                        for l in v.as_array().into_iter().flatten() {
                            let ts = l["ts"].as_u64().unwrap_or(0);
                            if ts > last {
                                println!("{:<10} {}", l["service"].as_str().unwrap_or(""), l["text"].as_str().unwrap_or(""));
                                last = ts;
                            }
                        }
                    }
                    Err(e) => break Err(e),
                }
                std::thread::sleep(std::time::Duration::from_millis(400));
            }
        }
        ("status", _) => {
            if !c.alive() {
                println!("engine: not running (starts on demand)");
                return 0;
            }
            c.get("/api/settings")
        }
        ("shutdown", _) => {
            if !c.alive() {
                return 0;
            }
            match c.send_full("POST", "/api/shutdown", &json!({})) {
                Err(r) if r.status == 401 || r.status == 403 => stop_engine_here(),
                r => r.map_err(|x| x.error),
            }
        }
        _ => {
            eprint!("{HELP}");
            return 2;
        }
    };
    match r {
        Ok(Value::Null) => 0,
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("forge: {e}");
            1
        }
    }
}
