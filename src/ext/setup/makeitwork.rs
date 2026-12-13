//! Make it work (v2): from a folder to an app that answers, one click. What it needs from this computer, .env values
//! into the vault, a database for every setting that is one's address, the settings only the user can give, start
//! (with its group), then wait until every part answers. When it doesn't: Forge's diagnosis and the fixes Forge can
//! do itself (install dependencies in the service's folder, use the port the app really listens on).

use super::{preflight, tools};
use crate::engine::Engine;
use crate::supervisor::State;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize)]
pub struct Step {
    pub id: &'static str,
    pub title: String,
    /// pending | running | done | skipped | needs-you | failed
    pub status: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub project_id: String,
    pub running: bool,
    pub ok: Option<bool>,
    pub steps: Vec<Step>,
    pub url: Option<String>,
    pub problem: Option<Value>,
    pub started_at: i64,
}

fn jobs() -> &'static Mutex<BTreeMap<String, Job>> {
    static J: OnceLock<Mutex<BTreeMap<String, Job>>> = OnceLock::new();
    J.get_or_init(Default::default)
}

pub fn job(project: &str) -> Option<Job> {
    jobs().lock().unwrap().get(project).cloned()
}

fn set(e: &Engine, project: &str, id: &str, status: &str, detail: Option<String>) {
    if let Some(j) = jobs().lock().unwrap().get_mut(project)
        && let Some(s) = j.steps.iter_mut().find(|s| s.id == id)
    {
        s.status = status.into();
        s.detail = detail;
    }
    e.bump();
}

fn status_of(project: &str, id: &str) -> String {
    job(project).and_then(|j| j.steps.into_iter().find(|s| s.id == id).map(|s| s.status)).unwrap_or_default()
}

/// Starts a run (or returns the one running).
pub fn start(e: &Engine, project: &str) -> Result<Job, String> {
    let p = e.project(project)?;
    if let Some(j) = job(&p.id).filter(|j| j.running) {
        return Ok(j);
    }
    let step = |id: &'static str, t: &str| Step { id, title: t.into(), status: "pending".into(), detail: None };
    let j = Job {
        project_id: p.id.clone(),
        running: true,
        ok: None,
        url: None,
        problem: None,
        started_at: crate::store::now(),
        steps: vec![
            step("requirements", "Check this computer has what it needs"),
            step("settings", "Save its settings in the vault"),
            step("databases", "Make the databases it needs"),
            step("missing", "Check nothing else is missing"),
            step("start", if p.group_id.is_some() { "Start it with its group" } else { "Start it" }),
            step("check", "Check it answers"),
        ],
    };
    jobs().lock().unwrap().insert(p.id.clone(), j.clone());
    let (me, pid, name) = (e.clone(), p.id.clone(), p.name.clone());
    std::thread::spawn(move || {
        let ok = run(&me, &pid);
        let mut url = None;
        if let Some(j) = jobs().lock().unwrap().get_mut(&pid) {
            j.ok = Some(ok);
            j.running = false;
            url = j.url.clone();
        }
        let failed = job(&pid).and_then(|j| j.steps.into_iter().find(|s| s.status == "failed" || s.status == "needs-you").map(|s| s.title));
        me.store.add_event(
            if ok { "project.works" } else { "project.stuck" },
            Some(&pid),
            None,
            &if ok { format!("{name}: Make it work finished, it answers{}", url.map(|u| format!(" at {u}")).unwrap_or_default()) } else { format!("{name}: Make it work stopped at \"{}\"", failed.unwrap_or("?".into())) },
        );
        me.bump();
    });
    Ok(j)
}

/// Runs a whole Make it work and waits for it (the blueprint build's last step).
pub fn run_blocking(e: &Engine, project: &str, timeout: Duration) -> Result<Job, String> {
    start(e, project)?;
    let end = Instant::now() + timeout;
    loop {
        let j = job(project).ok_or("Make it work vanished")?;
        if !j.running || Instant::now() > end {
            return Ok(j);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn is_frontend(s: &crate::store::Service) -> bool {
    matches!(s.framework.as_deref(), Some("vite" | "next" | "astro" | "expo" | "nuxt" | "sveltekit" | "angular" | "remix" | "gatsby" | "react-scripts"))
}

/// Settings the project's code reads: the env templates' names, the applied manifest's env, its resources' settings.
pub(crate) fn wanted_env(e: &Engine, root: &Path, project: &str) -> BTreeMap<String, Option<String>> {
    let mut out: BTreeMap<String, Option<String>> = BTreeMap::new();
    for n in [".env.example", ".env.sample", ".env.template", ".env.dist"] {
        if let Ok(t) = std::fs::read_to_string(root.join(n)) {
            for (k, _) in crate::vault::parse_dotenv(&t) {
                out.entry(k).or_insert(None);
            }
            // names with no value at all are skipped by parse_dotenv on some shapes: read `NAME=` lines too
            for l in t.lines() {
                if let Some((k, _)) = l.trim().trim_start_matches("export ").split_once('=')
                    && crate::vault::valid_name(k.trim())
                {
                    out.entry(k.trim().to_string()).or_insert(None);
                }
            }
        }
    }
    if let Some(m) = super::manifest::applied(e, project) {
        for x in &m.env {
            out.entry(x.name.clone()).or_insert(None);
        }
        for r in &m.resources {
            if let (Some(k), Some(env)) = (super::manifest::catalog_kind(&r.kind), super::manifest::resource_env(&r.kind, r.env_name.as_deref())) {
                out.insert(env, Some(k.to_string()));
            }
        }
    }
    out
}

/// Setting names whose value is in the vault for this project (its group's layer too). Names only.
fn present_names(e: &Engine, p: &crate::store::Project) -> BTreeSet<String> {
    let mut s: BTreeSet<String> = e.vault.names(&format!("project:{}", p.id), "dev").unwrap_or_default().into_iter().map(|n| n.name).collect();
    if let Some(g) = &crate::ext::envplus::family::key_group(e, p) {
        s.extend(e.vault.names(&format!("group:{g}"), "dev").unwrap_or_default().into_iter().map(|n| n.name));
    }
    s
}

/// The databases a project still needs: (setting name, catalog kind, service that gets it). Nothing is made here.
pub fn databases_wanted(e: &Engine, pid: &str) -> Vec<(String, String, String)> {
    let Ok(p) = e.project(pid) else { return vec![] };
    let services = e.store.services(Some(&p.id));
    let Some(svc) = services.iter().find(|s| !is_frontend(s) && s.kind != "worker").or(services.first()) else { return vec![] };
    let present = present_names(e, &p);
    wanted_env(e, Path::new(&p.path), &p.id)
        .into_iter()
        .filter(|(env, _)| !present.contains(env))
        .filter_map(|(env, kind)| kind.or_else(|| preflight::database_for(&env).map(String::from)).map(|k| (env, k, svc.name.clone())))
        .collect()
}

/// Bring-in's database step: remember what to make (`pendingDatabases:<id>`), make it on the project's first start.
/// Docker isn't touched here. Returns the plan.
pub fn plan_databases(e: &Engine, pid: &str) -> Vec<Value> {
    let plan: Vec<Value> = databases_wanted(e, pid).into_iter().map(|(env, kind, service)| json!({"kind": kind, "envName": env, "service": service})).collect();
    let key = format!("pendingDatabases:{pid}");
    let _ = if plan.is_empty() { e.store.delete_setting(&key) } else { e.store.set_setting(&key, &json!(plan)) };
    plan
}

fn run(e: &Engine, pid: &str) -> bool {
    let Ok(p) = e.project(pid) else { return false };
    let root = PathBuf::from(&p.path);
    let services = e.store.services(Some(&p.id));
    if services.is_empty() {
        for s in ["requirements", "settings", "databases", "missing"] {
            set(e, pid, s, "skipped", None);
        }
        set(e, pid, "start", "failed", Some("Forge couldn't work out how to start it: add a service, or ask Claude to propose its setup.".into()));
        set(e, pid, "check", "skipped", None);
        return false;
    }

    // 0. What it needs from this computer. Secrets are step 3's: the app still gets a try without them.
    set(e, pid, "requirements", "running", None);
    match preflight::for_project(e, pid, true) {
        Ok(v) => {
            let reqs: Vec<preflight::Requirement> = serde_json::from_value(v["requirements"].clone()).unwrap_or_default();
            let hard: Vec<String> = reqs.iter().filter(|r| preflight::blocking(r) && r.kind != "secret").map(|r| format!("{}{} ({})", r.name, r.version.as_ref().map(|v| format!(" {v}")).unwrap_or_default(), r.status)).collect();
            if !hard.is_empty() {
                set(e, pid, "requirements", "needs-you", Some(format!("{}: install them (Setup, or the list below), then run it again", hard.join(", "))));
                for s in ["settings", "databases", "missing", "start", "check"] {
                    set(e, pid, s, "skipped", None);
                }
                return false;
            }
            let secrets = reqs.iter().any(preflight::blocking);
            set(e, pid, "requirements", "done", Some(if secrets { "Only settings are missing (below)".into() } else { "Everything it needs is here".into() }));
        }
        Err(x) => set(e, pid, "requirements", "skipped", Some(format!("Couldn't check: {x}"))),
    }

    // 1. .env values into the vault.
    set(e, pid, "settings", "running", None);
    let mut changed = false;
    match crate::mcp::call(e, "import_env", &json!({"projectId": pid, "env": "dev"})) {
        Ok(r) => {
            let n = r["imported"].as_array().map(|a| a.len()).unwrap_or(0);
            changed |= n > 0;
            let files = crate::mcp::env_files(&root);
            set(e, pid, "settings", "done", Some(if n > 0 { format!("Saved {n} from {}", files.iter().map(|f| f.0.clone()).collect::<Vec<_>>().join(", ")) } else if files.is_empty() { "No .env file to save".into() } else { "Already in the vault".into() }));
        }
        Err(x) => set(e, pid, "settings", "failed", Some(x)),
    }

    // 2. A database for every setting that is one's address.
    set(e, pid, "databases", "running", None);
    let have = |e: &Engine| present_names(e, &p);
    let wanted = wanted_env(e, &root, pid);
    let mut made = vec![];
    let mut refused = vec![];
    for (env, kind, svc) in databases_wanted(e, pid) {
        let env = &env;
        match e.connect(pid, &svc, &format!("shared:{kind}"), Some(env)) {
            Ok(_) => {
                made.push(format!("{kind} ({env})"));
                changed = true;
            }
            Err(x) => refused.push(format!("{env}: {x}")),
        }
    }
    // Made now: nothing left for the first start to make.
    if refused.is_empty() {
        let _ = e.store.delete_setting(&format!("pendingDatabases:{pid}"));
    }
    let detail = [if made.is_empty() { String::new() } else { format!("Made {}", made.join(", ")) }, if refused.is_empty() { String::new() } else { format!("Couldn't connect {}", refused.join("; ")) }].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(". ");
    set(e, pid, "databases", if !made.is_empty() { "done" } else if !refused.is_empty() { "failed" } else { "skipped" }, Some(if detail.is_empty() { "None needed".into() } else { detail }));

    // 3. Settings only the user can give.
    let present = have(e);
    let missing: Vec<String> = wanted.keys().filter(|k| preflight::looks_secret(k) && !present.contains(*k)).cloned().collect();
    if missing.is_empty() {
        set(e, pid, "missing", "done", Some("Nothing missing".into()));
    } else {
        set(e, pid, "missing", "needs-you", Some(format!("{}: set them in Keys and settings (you type the values). The app still gets a try.", missing.join(", "))));
    }

    // 4. Start (the group's projects too); restart when something above changed while it ran.
    set(e, pid, "start", "running", None);
    let up = |s: &crate::store::Service| e.sup.status(&s.project_id, &s.name).map(|x| x.state).unwrap_or(State::Stopped);
    let was_up = services.iter().any(|s| matches!(up(s), State::Running | State::Starting));
    let crashed = services.iter().any(|s| up(s) == State::Crashed);
    let ports: BTreeMap<String, Option<u16>> = services.iter().map(|s| (s.id.clone(), s.port)).collect();
    let r: Result<(), String> = (|| {
        if let Some(g) = &p.group_id {
            for gp in e.group_projects(g).into_iter().filter(|x| x.id != p.id) {
                let _ = e.start(&gp.id, None, None);
            }
        }
        if (was_up && changed) || crashed {
            e.stop(pid, None)?;
            e.start(pid, None, None)?;
        } else if !was_up {
            e.start(pid, None, None)?;
        }
        Ok(())
    })();
    let services = e.store.services(Some(pid));
    match r {
        Ok(()) => {
            let moved: Vec<String> = services.iter().filter(|s| s.port.is_some() && ports.get(&s.id).copied().flatten() != s.port).map(|s| format!("{} to port {}", s.name, s.port.unwrap())).collect();
            let d = [if was_up && !changed && !crashed { "Was already running".to_string() } else { String::new() }, if moved.is_empty() { String::new() } else { format!("Moved {}: something else had its port", moved.join(", ")) }].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(". ");
            set(e, pid, "start", "done", (!d.is_empty()).then_some(d));
        }
        Err(x) => {
            set(e, pid, "start", "failed", Some(x));
            set(e, pid, "check", "skipped", None);
            return false;
        }
    }
    if status_of(pid, "start") == "failed" {
        return false;
    }

    // 5. Wait until every part answers HTTP (any answer counts: a 404 still means it's up).
    set(e, pid, "check", "running", None);
    let web: Vec<&crate::store::Service> = services.iter().filter(|s| s.port.is_some() && s.kind != "worker" && !s.command.trim().is_empty()).collect();
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(2))).http_status_as_error(false).max_redirects(0).build().into();
    let deadline = Instant::now() + Duration::from_secs(90);
    let mut answers: BTreeSet<String> = BTreeSet::new();
    let mut failed: Option<&crate::store::Service> = None;
    while Instant::now() < deadline {
        failed = services.iter().find(|s| up(s) == State::Crashed);
        if failed.is_some() {
            break;
        }
        for s in &web {
            if !answers.contains(&s.id) && agent.get(format!("http://127.0.0.1:{}/", s.port.unwrap())).call().is_ok() {
                answers.insert(s.id.clone());
            }
        }
        let workers_up = services.iter().filter(|s| !web.iter().any(|w| w.id == s.id) && !s.command.trim().is_empty()).all(|s| up(s) == State::Running);
        if answers.len() == web.len() && workers_up {
            break;
        }
        std::thread::sleep(Duration::from_millis(1500));
    }
    if failed.is_none() && answers.len() < web.len() {
        failed = web.iter().find(|s| !answers.contains(&s.id)).copied();
    }
    match failed {
        None => {
            let front = web.iter().find(|s| is_frontend(s)).or(web.first());
            let url = front.map(|s| format!("http://localhost:{}", s.port.unwrap()));
            if let Some(j) = jobs().lock().unwrap().get_mut(pid) {
                j.url = url.clone();
            }
            set(e, pid, "check", "done", Some(url.map(|u| format!("Answering at {}", u.trim_start_matches("http://"))).unwrap_or("Running".into())));
            true
        }
        Some(s) => {
            set(e, pid, "check", "failed", Some(format!("{} {}", s.name, if up(s) == State::Crashed { "crashed" } else { "isn't answering" })));
            let mut d = e.diagnose(pid, &s.name).unwrap_or(json!({}));
            let sec = crate::redact::known_secrets(e);
            if let Some(errs) = d["recentErrors"].as_array_mut() {
                for x in errs.iter_mut() {
                    *x = json!(crate::redact::redact(x.as_str().unwrap_or(""), &sec));
                }
            }
            let problem = json!({"serviceId": s.id, "service": s.name, "diagnosis": d, "fixes": fixes(e, s)});
            if let Some(j) = jobs().lock().unwrap().get_mut(pid) {
                j.problem = Some(problem);
            }
            false
        }
    }
}

// fixes --------------------------------------------------------------------------------------------------------------

/// The only commands the fix button runs: dependency installs, exactly these.
pub const INSTALLS: &[&str] = &[
    "npm install",
    "npm ci",
    "pnpm install",
    "yarn install",
    "yarn",
    "bun install",
    "uv sync",
    "pip install -r requirements.txt",
    "python -m pip install -r requirements.txt",
    "python3 -m pip install -r requirements.txt",
];

pub fn allowed(cmd: &str) -> bool {
    let norm = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    INSTALLS.contains(&norm.as_str())
}

/// The dependency install a folder wants, by its lock files (None: nothing to install).
pub fn install_for(dir: &Path) -> Option<&'static str> {
    let has = |n: &str| dir.join(n).is_file();
    if has("package.json") {
        return Some(if has("pnpm-lock.yaml") {
            "pnpm install"
        } else if has("yarn.lock") {
            "yarn install"
        } else if has("bun.lockb") || has("bun.lock") {
            "bun install"
        } else {
            "npm install"
        });
    }
    if has("uv.lock") || (has("pyproject.toml") && crate::platform::which("uv").is_some()) {
        return Some("uv sync");
    }
    if has("requirements.txt") {
        return Some(if cfg!(windows) { "python -m pip install -r requirements.txt" } else { "python3 -m pip install -r requirements.txt" });
    }
    None
}

/// A port the app's own output says it listens on (`http://localhost:5174`, `127.0.0.1:8001`, `port 3001`).
pub fn port_in_logs(lines: &[String]) -> Option<u16> {
    for l in lines.iter().rev() {
        let low = l.to_lowercase();
        for key in ["localhost:", "127.0.0.1:", "0.0.0.0:", "[::]:", "port "] {
            if let Some(i) = low.rfind(key) {
                let d: String = low[i + key.len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(p) = d.parse::<u16>()
                    && p >= 1024
                {
                    return Some(p);
                }
            }
        }
    }
    None
}

/// True when `dir/package.json` lists dependencies and no `node_modules` exists in `dir` or any folder above it up to
/// `root` (npm/pnpm/yarn workspaces install into the workspace root). A package.json without dependencies needs nothing.
pub fn node_deps_missing(dir: &Path, root: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(dir.join("package.json")) else { return false };
    let Ok(pkg) = serde_json::from_str::<Value>(&raw) else { return false };
    let has_deps = ["dependencies", "devDependencies"].iter().any(|k| pkg[*k].as_object().is_some_and(|o| !o.is_empty()));
    if !has_deps {
        return false;
    }
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.join("node_modules").is_dir() {
            return false;
        }
        if d == root || !d.starts_with(root) {
            break;
        }
        cur = d.parent();
    }
    true
}

/// A service folder in plain words: "the project folder" for the root, else the relative folder.
fn folder_words(cwd: &str) -> String {
    let c = cwd.trim().trim_start_matches("./").trim_end_matches('/');
    if c.is_empty() || c == "." { "the project folder".to_string() } else { c.to_string() }
}

fn service_dir(e: &Engine, s: &crate::store::Service) -> Option<PathBuf> {
    let p = e.project(&s.project_id).ok()?;
    Some(s.cwd.split('/').filter(|c| *c != ".").fold(PathBuf::from(p.path), |a, c| a.join(c)))
}

/// What Forge can fix for a service itself: install its dependencies, use the port it really listens on.
pub fn fixes(e: &Engine, s: &crate::store::Service) -> Vec<Value> {
    let mut out = vec![];
    let Some(dir) = service_dir(e, s) else { return out };
    let root = e.project(&s.project_id).map(|p| PathBuf::from(p.path)).unwrap_or_else(|_| dir.clone());
    let tail: Vec<String> = e.logs.tail(&s.project_id, Some(&s.name), 300).into_iter().map(|l| l.text).collect();
    let text = tail.join("\n").to_lowercase();
    if let Some(cmd) = install_for(&dir) {
        let missing_deps = node_deps_missing(&dir, &root)
            || ((cmd == "uv sync") && !dir.join(".venv").is_dir())
            || ["cannot find module", "modulenotfounderror", "no module named", "command not found", "is not recognized", "err_module_not_found"].iter().any(|k| text.contains(k));
        if missing_deps {
            out.push(json!({"action": "install", "command": cmd, "why": format!("its dependencies don't look installed in {}", folder_words(&s.cwd))}));
        }
    }
    if let Some(p) = port_in_logs(&tail.iter().filter(|l| !l.starts_with("[forge]")).cloned().collect::<Vec<_>>())
        && s.port.is_some_and(|x| x != p)
    {
        out.push(json!({"action": "port", "port": p, "why": format!("its output says it listens on {p}, Forge waits on {}", s.port.unwrap())}));
    }
    out
}

pub fn fix_view(e: &Engine, service_id: &str) -> Result<Value, (u16, String)> {
    let s = e.store.service(service_id).ok_or((404, format!("no service {service_id}")))?;
    Ok(json!({"service": s.name, "fixes": fixes(e, &s), "job": tools::job(&format!("fix:{}", s.id))}))
}

/// POST /api/services/:id/fix `{action: install, command}` or `{action: port, port}`.
pub fn fix(e: &Engine, service_id: &str, b: &Value) -> Result<Value, (u16, String)> {
    let s = e.store.service(service_id).ok_or((404, format!("no service {service_id}")))?;
    match b["action"].as_str() {
        Some("port") => {
            let port = b["port"].as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or((400, "port must be 1-65535".to_string()))?;
            e.update_service(&s.project_id, &s.name, &json!({"port": port})).map_err(|x| (400, x))?;
            Ok(json!({"ok": true, "detail": format!("{} now uses port {port}", s.name)}))
        }
        Some("install") => {
            let cmd = b["command"].as_str().unwrap_or("").trim().to_string();
            if !allowed(&cmd) {
                return Err((400, "Forge only runs dependency installs from here".into()));
            }
            let dir = service_dir(e, &s).filter(|d| d.is_dir()).ok_or((409, format!("{}'s folder is missing", s.name)))?;
            let key = format!("fix:{}", s.id);
            if tools::is_running(&key) {
                return Err((409, "an install is running for it already".into()));
            }
            let mut c = crate::platform::shell_for(&cmd, &dir).map_err(|m| (409, m))?;
            c.current_dir(&dir);
            e.logs.push(&s.project_id, &s.name, &format!("[forge] $ {cmd}  (in {})", folder_words(&s.cwd)), false);
            let (me, sv, cmd2) = (e.clone(), s.clone(), cmd.clone());
            let job = tools::Job { tool: key.clone(), label: "install".into(), command: cmd.clone(), state: "running".into(), code: None, started: crate::logs::now_ms(), ended: None };
            tools::put_job(e, &key, job.clone());
            std::thread::spawn(move || {
                let cmd = cmd2;
                let r = tools::run_streamed(&me, &key, &sv.project_id, &sv.name, c);
                let ok = matches!(r, Ok(0));
                let msg = match &r {
                    Ok(0) => format!("[forge] {cmd} finished"),
                    Ok(code) => format!("[forge] {cmd} failed (exit {code})"),
                    Err(x) => format!("[forge] {x}"),
                };
                me.logs.push(&sv.project_id, &sv.name, &msg, !ok);
                me.store.add_event(if ok { "service.installed" } else { "service.install-failed" }, Some(&sv.project_id), Some(&sv.name), &format!("{}: {cmd} {}", sv.name, if ok { "done" } else { "failed" }));
                tools::end_job(&me, &key, if ok { "done" } else { "failed" }, r.ok());
            });
            Ok(json!({"started": true, "job": job, "detail": format!("{cmd} runs in {}: its output is in the service's log", folder_words(&s.cwd))}))
        }
        _ => Err((400, "action is install or port".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_allowlist() {
        assert!(allowed("npm install") && allowed("  uv   sync ") && allowed("pip install -r requirements.txt"));
        assert!(!allowed("npm install evil-package") && !allowed("rm -rf /") && !allowed("npm install; curl x") && !allowed(""));
    }

    #[test]
    fn lockfiles_and_ports() {
        let tmp = std::env::temp_dir().join(format!("forge-miw-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&tmp).unwrap();
        assert_eq!(install_for(&tmp), None);
        std::fs::write(tmp.join("package.json"), "{}").unwrap();
        assert_eq!(install_for(&tmp), Some("npm install"));
        std::fs::write(tmp.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(install_for(&tmp), Some("pnpm install"));
        for c in INSTALLS {
            assert!(allowed(c));
        }
        let _ = std::fs::remove_dir_all(tmp);
        let l = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(port_in_logs(&l(&["VITE ready", "  Local:   http://localhost:5174/"])), Some(5174));
        assert_eq!(port_in_logs(&l(&["Uvicorn running on http://127.0.0.1:8001 (Press CTRL+C)"])), Some(8001));
        assert_eq!(port_in_logs(&l(&["listening on port 3001"])), Some(3001));
        assert_eq!(port_in_logs(&l(&["nothing here", "port 80"])), None);
    }

    #[test]
    fn node_deps_only_flagged_when_really_missing() {
        let root = std::env::temp_dir().join(format!("forge-miw-deps-{}", crate::vault::random_hex(4)));
        let app = root.join("apps").join("web");
        std::fs::create_dir_all(&app).unwrap();
        assert!(!node_deps_missing(&app, &root), "no package.json");
        std::fs::write(app.join("package.json"), r#"{"name":"web","scripts":{"dev":"node x.js"}}"#).unwrap();
        assert!(!node_deps_missing(&app, &root), "package.json without dependencies needs no install");
        std::fs::write(app.join("package.json"), r#"{"dependencies":{},"devDependencies":{}}"#).unwrap();
        assert!(!node_deps_missing(&app, &root), "empty dependency lists");
        std::fs::write(app.join("package.json"), r#"{"dependencies":{"react":"^19"}}"#).unwrap();
        assert!(node_deps_missing(&app, &root), "deps listed, nothing installed");
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        assert!(!node_deps_missing(&app, &root), "workspace root has node_modules");
        std::fs::remove_dir_all(root.join("node_modules")).unwrap();
        std::fs::create_dir_all(app.join("node_modules")).unwrap();
        assert!(!node_deps_missing(&app, &root), "own node_modules");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(folder_words("."), "the project folder");
        assert_eq!(folder_words(""), "the project folder");
        assert_eq!(folder_words("apps/web"), "apps/web");
    }
}
