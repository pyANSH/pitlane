//! The setup file's command line: `forge up | down | ps | logs | run | check | init | add`, run in a folder with a
//! `forge.toml` (or under one). Plain sentences; exit codes scripts can use: 0 done, 1 refused or failed (problems,
//! blockers, a job that failed), 2 the command was typed wrong.

use crate::client::Client;
use forge_manifest as fm;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

const USAGE: &str = "forge.toml commands (run them in the project folder):
  forge up [app...] [--env NAME]   start the apps (and what they need) from forge.toml
  forge down                       stop them
  forge ps                         what runs now
  forge logs [app] [--once]        follow the output (--once: print and leave)
  forge run <job> [--env NAME]     run a job once
  forge check                      list problems in forge.toml, with line numbers
  forge init [--force]             write forge.toml for this folder
  forge add <recipe>               add a database or tool (postgres, valkey, ...) to forge.toml
";

/// The folder holding `forge.toml`: this one or the nearest one above it.
pub fn find_root(from: &Path) -> Option<PathBuf> {
    from.ancestors().find(|d| d.join(fm::FILE_NAME).is_file()).map(Path::to_path_buf)
}

fn cwd() -> PathBuf {
    std::env::current_dir().map(|d| d.canonicalize().unwrap_or(d)).unwrap_or_else(|_| PathBuf::from("."))
}

/// `forge logs` and `forge add` mean the setup file's only in a setup-file folder (they keep their old meaning,
/// `forge logs <project>` and `forge add <folder>`, everywhere else).
pub fn claims(cmd: &str, rest: &[&str]) -> bool {
    match cmd {
        "up" | "down" | "ps" | "run" | "check" | "init" => true,
        "logs" => {
            let Some(root) = find_root(&cwd()) else { return false };
            match rest.iter().find(|x| !x.starts_with("--")) {
                None => true,
                Some(a) => fm::load(&root).is_ok_and(|m| m.app.contains_key(*a) || m.job.contains_key(*a)),
            }
        }
        "add" => matches!(rest, [r] if !Path::new(r).is_dir() && forge_compose::parse_use(r).is_ok_and(|(k, _)| fm::RECIPES.contains(&k.as_str()))),
        _ => false,
    }
}

struct Args<'a> {
    env: Option<&'a str>,
    flags: Vec<&'a str>,
    pos: Vec<&'a str>,
}

fn args<'a>(rest: &[&'a str]) -> Args<'a> {
    let mut a = Args { env: None, flags: vec![], pos: vec![] };
    let mut it = rest.iter();
    while let Some(x) = it.next() {
        match *x {
            "--env" => a.env = it.next().copied(),
            f if f.starts_with("--") => a.flags.push(f),
            p => a.pos.push(p),
        }
    }
    a
}

fn say_err(m: &str) -> i32 {
    eprintln!("forge: {m}");
    1
}

/// Runs one of the setup file's commands; the exit code.
pub fn run(port: u16, cmd: &str, rest: &[&str]) -> i32 {
    let a = args(rest);
    match cmd {
        "check" => check(),
        "add" => add(&a),
        "init" => init(port, &a),
        _ => {
            let Some(root) = find_root(&cwd()) else {
                return say_err("there is no forge.toml in this folder or above it. Write one with `forge init`.");
            };
            let c = Client::new(port);
            if let Err(e) = c.ensure(port) {
                return say_err(&e);
            }
            let pid = match project_of(&c, &root) {
                Ok(p) => p,
                Err(e) => return say_err(&e),
            };
            match cmd {
                "up" => up(&c, &root, &pid, &a),
                "down" => down(&c, &pid),
                "ps" => ps(&c, &pid),
                "logs" => logs(&c, &pid, &a),
                "run" => run_job(&c, &pid, &a),
                _ => {
                    eprint!("{USAGE}");
                    2
                }
            }
        }
    }
}

/// The project Forge has for this folder; brought in now when it has none.
fn project_of(c: &Client, root: &Path) -> Result<String, String> {
    let st = c.get("/api/state")?;
    let same = |p: &Value| p["path"].as_str().is_some_and(|x| Path::new(x).canonicalize().is_ok_and(|x| x == root));
    if let Some(p) = st["projects"].as_array().into_iter().flatten().find(|p| same(p)) {
        return Ok(p["id"].as_str().unwrap_or("").to_string());
    }
    let v = c.send("POST", "/api/projects", &json!({"path": root.to_string_lossy()}))?;
    if v["pending"] == true {
        return Err("this folder isn't in Forge yet and is outside your project folders: Forge asked you in its window (Needs you). Allow it there, then run this again.".into());
    }
    let id = v["id"].as_str().or(v["project"]["id"].as_str()).unwrap_or("").to_string();
    if id.is_empty() {
        return Err(format!("Forge couldn't bring this folder in ({})", v.get("error").and_then(|x| x.as_str()).unwrap_or("no answer")));
    }
    println!("Forge now knows this folder as {id}.");
    Ok(id)
}

/// Reads the file again in the engine; its problems, printed.
fn sync(c: &Client, pid: &str) -> Result<(), i32> {
    match c.send("POST", &format!("/api/projects/{pid}/setup-file/sync"), &json!({})) {
        Ok(v) if v["ok"] == false => {
            print_problems(v["problems"].as_array().map(Vec::as_slice).unwrap_or(&[]));
            Err(1)
        }
        Ok(_) => Ok(()),
        Err(e) => Err(say_err(&e)),
    }
}

fn print_problems(ps: &[Value]) {
    eprintln!("forge.toml has {} problem{}:", ps.len(), if ps.len() == 1 { "" } else { "s" });
    for p in ps {
        eprintln!("  {}", p["text"].as_str().unwrap_or(""));
    }
}

fn check() -> i32 {
    let Some(root) = find_root(&cwd()) else {
        return say_err("there is no forge.toml in this folder or above it. Write one with `forge init`.");
    };
    let text = match std::fs::read_to_string(root.join(fm::FILE_NAME)) {
        Ok(t) => t,
        Err(e) => return say_err(&format!("couldn't read forge.toml: {e}")),
    };
    let ps = fm::check(&text);
    if !ps.is_empty() {
        println!("{} has {} problem{}:", root.join(fm::FILE_NAME).display(), ps.len(), if ps.len() == 1 { "" } else { "s" });
        for p in &ps {
            println!("  {p}");
        }
        return 1;
    }
    let m = fm::parse(&text).unwrap_or_default();
    let n = |k: usize, w: &str| format!("{k} {w}{}", if k == 1 { "" } else { "s" });
    println!("forge.toml is fine: {}, {}, {} databases and tools, {}.", n(m.app.len(), "app"), n(m.job.len(), "job"), m.resource.len(), n(m.env_names().len(), "environment"));
    0
}

fn up(c: &Client, root: &Path, pid: &str, a: &Args) -> i32 {
    if let Err(code) = sync(c, pid) {
        return code;
    }
    let m = match fm::load(root) {
        Ok(m) => m,
        Err(p) => return say_err(&p.to_string()),
    };
    let env = a.env.unwrap_or(m.default_env()).to_string();
    let only: Option<Vec<&str>> = (!a.pos.is_empty()).then(|| a.pos.clone());
    let plan = match m.plan(&env, only.as_deref()) {
        Ok(p) => p,
        Err(p) => return say_err(&p.to_string()),
    };
    // Everything: one start (databases, steps before start, apps). Some apps: each, needs first.
    let targets: Vec<Option<String>> = if only.is_none() { vec![None] } else { plan.apps.iter().map(|x| Some(x.name.clone())).collect() };
    let mut started: Vec<String> = vec![];
    let mut ran: Vec<String> = vec![];
    for t in targets {
        match c.send_full("POST", &format!("/api/projects/{pid}/start"), &json!({"service": t, "environment": env})) {
            Ok(v) => {
                started.extend(v["started"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)));
                ran.extend(v["ran"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)));
            }
            Err(r) => {
                eprintln!("forge: {}", r.error);
                for b in r.blockers() {
                    if let Some(f) = b["fix"].as_str() {
                        eprintln!("  {}", f);
                    }
                }
                return 1;
            }
        }
    }
    if !ran.is_empty() {
        println!("Ran before start: {}.", ran.join(", "));
    }
    if started.is_empty() {
        println!("Nothing new to start in {env}: it was already running.");
    } else {
        println!("Started {} in {env}.", started.join(", "));
    }
    for x in &plan.apps {
        if let Some(port) = x.port {
            println!("  {:<12} http://localhost:{port}{}", x.name, if x.open { "   (open this one)" } else { "" });
        }
    }
    0
}

fn down(c: &Client, pid: &str) -> i32 {
    match c.send("POST", &format!("/api/projects/{pid}/down"), &json!({})) {
        Ok(v) => {
            println!("Stopped {pid} ({}).", v["environment"].as_str().unwrap_or(""));
            0
        }
        Err(e) => say_err(&e),
    }
}

fn ps(c: &Client, pid: &str) -> i32 {
    let st = match c.get("/api/state") {
        Ok(s) => s,
        Err(e) => return say_err(&e),
    };
    let Some(p) = st["projects"].as_array().into_iter().flatten().find(|p| p["id"] == pid) else {
        return say_err(&format!("Forge has no project {pid}"));
    };
    println!("{pid}{}", p["project"]["runEnv"].as_str().or(p["runEnv"].as_str()).or(p["run_env"].as_str()).map(|e| format!(" ({e})")).unwrap_or_default());
    for s in p["services"].as_array().into_iter().flatten() {
        let kind = s["kind"].as_str().unwrap_or("app");
        let kind = if kind == super::JOB_KIND { "job" } else { kind };
        let port = s["port"].as_u64().map(|p| format!("http://localhost:{p}")).unwrap_or_default();
        let state = s["state"].as_str().unwrap_or("");
        let state = if kind == "job" && state == "stopped" { "job (runs when asked)" } else { state };
        println!("  {:<14} {:<22} {}", s["name"].as_str().unwrap_or(""), state, port);
    }
    0
}

fn logs(c: &Client, pid: &str, a: &Args) -> i32 {
    let svc = a.pos.first().copied().unwrap_or("");
    let once = a.flags.contains(&"--once");
    let mut last = 0u64;
    loop {
        match c.get(&format!("/api/logs?project={pid}&service={svc}&limit=300")) {
            Ok(v) => {
                for l in v.as_array().into_iter().flatten() {
                    let ts = l["ts"].as_u64().unwrap_or(0);
                    if ts > last {
                        println!("{:<10} {}", l["service"].as_str().unwrap_or(""), l["text"].as_str().unwrap_or(""));
                        last = ts;
                    }
                }
            }
            Err(e) => return say_err(&e),
        }
        if once {
            return 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }
}

fn run_job(c: &Client, pid: &str, a: &Args) -> i32 {
    let [job] = a.pos.as_slice() else {
        eprint!("{USAGE}");
        return 2;
    };
    if let Err(code) = sync(c, pid) {
        return code;
    }
    match c.send("POST", &format!("/api/projects/{pid}/jobs/{job}/run"), &json!({"environment": a.env})) {
        Ok(v) => {
            // Its own lines (after Forge's `$ command` line of this run).
            if let Ok(l) = c.get(&format!("/api/logs?project={pid}&service={job}&limit=200")) {
                let lines: Vec<&Value> = l.as_array().map(|x| x.iter().collect()).unwrap_or_default();
                let from = lines.iter().rposition(|x| x["text"].as_str().is_some_and(|t| t.starts_with("[forge] $ "))).map(|i| i + 1).unwrap_or(0);
                for x in &lines[from..] {
                    if let Some(t) = x["text"].as_str().filter(|t| !t.starts_with("[forge]")) {
                        println!("  {t}");
                    }
                }
            }
            let secs = v["seconds"].as_f64().unwrap_or(0.0);
            if v["ok"] == true {
                println!("{job} finished in {secs:.1} s ({}).", v["environment"].as_str().unwrap_or(""));
                0
            } else {
                say_err(v["error"].as_str().unwrap_or("the job failed"))
            }
        }
        Err(e) => say_err(&e),
    }
}

fn init(port: u16, a: &Args) -> i32 {
    let root = cwd();
    let force = a.flags.contains(&"--force");
    if root.join(fm::FILE_NAME).exists() && !force {
        return say_err("forge.toml is there already: Forge didn't change it (add --force to write it again).");
    }
    let c = Client::new(port);
    if let Err(e) = c.ensure(port) {
        return say_err(&e);
    }
    match c.send("POST", "/api/setup-file/init", &json!({"path": root.to_string_lossy(), "force": force})) {
        Ok(v) => {
            println!("Wrote {} from {}:\n", v["file"].as_str().unwrap_or("forge.toml"), v["from"].as_str().unwrap_or(""));
            print!("{}", v["text"].as_str().unwrap_or(""));
            println!("\nIt stays on this computer: git ignores forge.toml and .forge/ until you allow committing them in the Forge window.");
            let ps = v["problems"].as_array().cloned().unwrap_or_default();
            if !ps.is_empty() {
                print_problems(&ps);
                return 1;
            }
            0
        }
        Err(e) => say_err(&e),
    }
}

/// `forge add postgres@17`: the `[resource.*]` block in forge.toml and its service in `.forge/compose.yaml`.
fn add(a: &Args) -> i32 {
    let [what] = a.pos.as_slice() else {
        eprint!("{USAGE}");
        return 2;
    };
    let Some(root) = find_root(&cwd()) else {
        return say_err("there is no forge.toml in this folder or above it. Write one with `forge init` first.");
    };
    let (kind, _) = match forge_compose::parse_use(what) {
        Ok(k) => k,
        Err(e) => return say_err(&e.message),
    };
    let text = std::fs::read_to_string(root.join(fm::FILE_NAME)).unwrap_or_default();
    let m = match fm::parse(&text) {
        Ok(m) => m,
        Err(p) => return say_err(&format!("fix forge.toml first: {p}")),
    };
    let name = if kind == "redis" { "valkey".to_string() } else { kind.clone() };
    if m.resource.contains_key(&name) {
        return say_err(&format!("forge.toml has a {name} already."));
    }
    match add_text(&text, &name, what, &forge_compose::default_gives(&kind)) {
        Ok(new) => {
            if let Err(e) = super::write_private(&root, fm::FILE_NAME, &new) {
                return say_err(&e);
            }
            if kind != "sqlite" {
                let spec = match forge_compose::ResourceSpec::from_use(&name, what) {
                    Ok(s) => s,
                    Err(e) => return say_err(&e.message),
                };
                if let Err(e) = forge_compose::ComposeFile::new(&root, &m.name).add(&spec) {
                    return say_err(&e.message);
                }
            }
            println!("Added {name} to forge.toml{}.", if kind == "sqlite" { "" } else { " and .forge/compose.yaml" });
            if !m.env.is_empty() {
                println!("Add \"{name}\" to the `resources` list of each local environment that needs it.");
            }
            0
        }
        Err(e) => say_err(&e),
    }
}

/// forge.toml with a `[resource.<name>]` block added at the end (the rest of the file as it was). Refused when the
/// result wouldn't be a valid setup file.
pub fn add_text(text: &str, name: &str, use_: &str, gives: &std::collections::BTreeMap<String, String>) -> Result<String, String> {
    let mut out = text.trim_end().to_string();
    out.push_str(&format!("\n\n[resource.{name}]\nuse = \"{use_}\"\n"));
    if !gives.is_empty() {
        let g: Vec<String> = gives.iter().map(|(k, v)| format!("{k} = \"{v}\"")).collect();
        out.push_str(&format!("gives = {{ {} }}\n", g.join(", ")));
    }
    let ps = fm::check(&out);
    if let Some(p) = ps.first() {
        return Err(format!("Forge didn't add it: {p}"));
    }
    Ok(out)
}
