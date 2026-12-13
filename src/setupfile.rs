//! The setup file bridge (RETHINK-2 phase 1): when a project folder has a `forge.toml`, that file is the source of
//! truth, and this module mirrors it into the engine's existing model so the window, logs, start/stop and the agent
//! tools keep working unchanged. Projects without one are never touched.
//!
//! - `sync`: read + validate the file (cached by modified time and size), then write apps as the project's services
//!   (kind `app`), jobs as services of kind `job` (never started with the project), each `[env.*]` as an
//!   environment with its safety (never lowered below what the person pinned), `before` as that environment's
//!   steps (hooks), per-environment changes and `envs` lists as per-service overrides. What left the file leaves.
//! - Starting: `check_start` stops a start on problems (plain sentences with line numbers) or a missing required
//!   key (the existing "Set NAME" ask); `extend_env` adds the file's plain values to every app and job.
//! - Running: `launch` makes the supervisor run a built-in line as `<forge> sh -c <line>` and a `.sh` script with
//!   the bash `forge_manifest::shell::find_bash` finds. `sh_main` is that hidden `forge sh -c`.
//! - Private by default: every write of `forge.toml` or `.forge/` calls `forge_manifest::ensure_private`; Forge never
//!   runs `git add` / `git commit`. "Allow committing the setup file" is the person's (window route).

pub mod cli;
#[cfg(test)]
mod tests;

use crate::engine::{Engine, StartError};
use crate::ext::envplus::profiles::{self, Blocker, Hook, ServiceEnv};
use crate::store::{Project, Service};
use forge_manifest as fm;
use rusqlite::params;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;
use tiny_http::Method;

/// `Service.kind` of a `[job.*]`: runs once, never with the project. The services table allows only `app`, `worker`,
/// `cron` and `gateway`; `cron` (runs now and then, not all the time) is the one that fits, and in a setup-file
/// project it means exactly a job.
pub const JOB_KIND: &str = "cron";

type R<T> = Result<T, String>;

// what the file asks for (pure) ---------------------------------------------------------------------------------------

/// One service row the file asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct WantService {
    pub name: String,
    pub kind: &'static str,
    pub command: String,
    pub cwd: String,
    pub port: Option<u16>,
}

/// One environment the file asks for.
#[derive(Clone, Debug, PartialEq)]
pub struct WantEnv {
    pub slug: String,
    pub safety: profiles::Safety,
    pub hooks: Vec<Hook>,
    /// Per-service rows that differ from the default (off here, another command, another port).
    pub overrides: BTreeMap<String, ServiceEnv>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Want {
    pub services: Vec<WantService>,
    pub envs: Vec<WantEnv>,
    pub default_env: String,
}

fn safety_of(s: fm::Safety) -> profiles::Safety {
    match s {
        fm::Safety::Local => profiles::Safety::Local,
        fm::Safety::Shared => profiles::Safety::Shared,
        fm::Safety::Production => profiles::Safety::Production,
    }
}

/// The engine model a (valid) manifest maps to.
pub fn want(m: &fm::Manifest) -> Want {
    let mut services = vec![];
    for (name, a) in &m.app {
        services.push(WantService { name: name.clone(), kind: "app", command: a.run.clone(), cwd: a.dir.clone().unwrap_or_else(|| ".".into()), port: a.port });
    }
    for (name, j) in &m.job {
        services.push(WantService { name: name.clone(), kind: JOB_KIND, command: j.run.clone(), cwd: j.dir.clone().unwrap_or_else(|| ".".into()), port: None });
    }
    let mut envs = vec![];
    for slug in m.env_names() {
        let e = m.env_or_implicit(&slug).unwrap_or_default();
        let safety = safety_of(m.safety(&slug));
        let hooks = if safety == profiles::Safety::Local {
            e.before
                .iter()
                .filter_map(|j| m.planned_job(j, &slug).ok())
                .map(|j| Hook { name: j.name.clone(), service: j.name.clone(), command: j.run.clone(), when: "before-start".into(), timeout_seconds: j.timeout_seconds.unwrap_or(profiles::HOOK_TIMEOUT_DEFAULT) })
                .collect()
        } else {
            vec![]
        };
        let mut overrides = BTreeMap::new();
        for (name, a) in &m.app {
            let o = e.app.get(name);
            let row = ServiceEnv {
                enabled: m.app_in_env(name, &slug),
                command: o.and_then(|o| o.run.clone()).filter(|r| *r != a.run),
                port: o.and_then(|o| o.port).filter(|p| Some(*p) != a.port),
            };
            if row != ServiceEnv::default() {
                overrides.insert(name.clone(), row);
            }
        }
        for (name, j) in &m.job {
            let o = e.job.get(name);
            let row = ServiceEnv { enabled: m.job_in_env(name, &slug), command: o.and_then(|o| o.run.clone()).filter(|r| *r != j.run), port: None };
            if row != ServiceEnv::default() {
                overrides.insert(name.clone(), row);
            }
        }
        envs.push(WantEnv { slug, safety, hooks, overrides });
    }
    Want { services, envs, default_env: m.default_env().to_string() }
}

/// A problem as the API and the window show it.
pub fn problem_json(p: &fm::Problem) -> Value {
    json!({"line": p.line, "path": p.path, "message": p.message, "fix": p.fix, "text": p.to_string()})
}

/// Problems as one plain paragraph (one per line).
pub fn problems_text(ps: &[fm::Problem]) -> String {
    ps.iter().map(|p| p.to_string()).collect::<Vec<_>>().join("\n")
}

/// The resolved plan of one environment, names and plain values only.
pub fn plan_json(m: &fm::Manifest, env: &str) -> Value {
    match m.plan(env, None) {
        Ok(p) => json!({
            "environment": p.env, "safety": p.safety.as_str(), "resources": p.resources, "tunnels": p.tunnels,
            "before": p.before.iter().map(|j| json!({"job": j.name, "run": j.run, "dir": j.dir})).collect::<Vec<_>>(),
            "apps": p.apps.iter().map(|a| json!({
                "name": a.name, "dir": a.dir, "run": a.run, "port": a.port, "open": a.open, "needs": a.needs,
                "values": a.values, "secrets": a.secrets, "gives": a.gives.iter().map(|g| g.name.clone()).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "jobs": m.job.keys().filter(|j| m.job_in_env(j, env)).cloned().collect::<Vec<_>>(),
        }),
        Err(p) => json!({"environment": env, "problem": problem_json(&p)}),
    }
}

// state per project ---------------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct Loaded {
    stamp: Option<(SystemTime, u64)>,
    text: String,
    manifest: Option<fm::Manifest>,
    problems: Vec<fm::Problem>,
    /// The file was mirrored into the engine at this stamp.
    synced: bool,
}

fn loaded() -> &'static Mutex<HashMap<String, Loaded>> {
    static M: OnceLock<Mutex<HashMap<String, Loaded>>> = OnceLock::new();
    M.get_or_init(Default::default)
}

/// Project id -> (its folder, names of its apps and jobs) from a setup file (the supervisor asks, it has no engine).
type Launchable = HashMap<String, (PathBuf, HashSet<String>)>;

fn launchable() -> &'static Mutex<Launchable> {
    static M: OnceLock<Mutex<Launchable>> = OnceLock::new();
    M.get_or_init(Default::default)
}

fn key(e: &Engine, pid: &str) -> String {
    format!("{}|{pid}", e.data.display())
}

fn file_of(p: &Project) -> PathBuf {
    Path::new(&p.path).join(fm::FILE_NAME)
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Reads the file again when it changed on disk. `None`: the project has no setup file.
fn load(e: &Engine, p: &Project) -> Option<Loaded> {
    let path = file_of(p);
    let k = key(e, &p.id);
    let Some(st) = stamp(&path) else {
        loaded().lock().unwrap().remove(&k);
        launchable().lock().unwrap().remove(&p.id);
        return None;
    };
    if let Some(l) = loaded().lock().unwrap().get(&k)
        && l.stamp == Some(st)
    {
        return Some(l.clone());
    }
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let (manifest, problems) = match fm::parse(&text) {
        Ok(m) => {
            let ps = m.validate();
            (Some(m), ps)
        }
        Err(p) => (None, vec![p]),
    };
    let l = Loaded { stamp: Some(st), text, manifest, problems, synced: false };
    loaded().lock().unwrap().insert(k, l.clone());
    Some(l)
}

/// Mirrors the file into the engine when it changed. `Ok(false)`: no setup file. `Err`: its problems (nothing was
/// changed in the engine).
pub fn sync(e: &Engine, p: &Project) -> Result<bool, Vec<fm::Problem>> {
    let Some(l) = load(e, p) else { return Ok(false) };
    if !l.problems.is_empty() {
        return Err(l.problems);
    }
    let Some(m) = l.manifest else { return Ok(false) };
    if l.synced {
        return Ok(true);
    }
    if let Err(x) = apply(e, p, &want(&m)) {
        return Err(vec![fm::Problem::new(0, "", format!("Forge couldn't use the setup file: {x}."), "Check the file, then start again.")]);
    }
    launchable().lock().unwrap().insert(p.id.clone(), (PathBuf::from(&p.path), m.app.keys().chain(m.job.keys()).cloned().collect()));
    if let Some(x) = loaded().lock().unwrap().get_mut(&key(e, &p.id)) {
        x.synced = true;
    }
    e.store.add_event("setupfile.sync", Some(&p.id), None, &format!("{}: read forge.toml ({} apps, {} jobs)", p.name, m.app.len(), m.job.len()));
    Ok(true)
}

/// Every project with a setup file, again when its file changed (the engine's tick and its start).
pub fn tick(e: &Engine) {
    for p in e.store.projects() {
        if let Err(ps) = sync(e, &p) {
            // Said once per change of the file (load caches by stamp; `synced` stays false).
            let k = key(e, &p.id);
            let said = loaded().lock().unwrap().get(&k).is_some_and(|l| l.synced);
            if !said {
                e.logs.push(&p.id, "forge", &format!("[forge] forge.toml has problems:\n{}", problems_text(&ps)), true);
                if let Some(x) = loaded().lock().unwrap().get_mut(&k) {
                    x.synced = true;
                }
            }
        }
    }
}

/// The setting that remembers which environments the file made (so removing one from the file removes it here).
fn made_key(pid: &str) -> String {
    format!("setupfile.envs.{pid}")
}

fn apply(e: &Engine, p: &Project, w: &Want) -> R<()> {
    let by_person = crate::authority::is_person();
    let pid = &p.id;
    // Services: the file's, nothing else.
    let have = e.store.services(Some(pid));
    for ws in &w.services {
        let id = format!("{pid}:{}", ws.name);
        let old = have.iter().find(|x| x.id == id || x.name == ws.name);
        let s = Service {
            id: old.map(|o| o.id.clone()).unwrap_or(id),
            project_id: pid.clone(),
            name: ws.name.clone(),
            kind: ws.kind.into(),
            command: ws.command.clone(),
            cwd: ws.cwd.clone(),
            port: ws.port,
            framework: old.and_then(|o| o.framework.clone()),
            stack: old.and_then(|o| o.stack.clone()),
            internal_only: old.is_some_and(|o| o.internal_only),
        };
        if old != Some(&s) {
            e.store.upsert_service(&s)?;
        }
        if old.is_none_or(|o| o.command != s.command || o.cwd != s.cwd) {
            crate::authority::note_command(e, &s, by_person);
        }
    }
    for s in have.iter().filter(|s| !w.services.iter().any(|x| x.name == s.name)) {
        e.sup.stop(pid, &s.name);
        e.store.delete_service(&s.id)?;
    }
    let services = e.store.services(Some(pid));
    // Environments.
    let before: Vec<String> = e.store.setting(&made_key(pid)).and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
    let now: Vec<String> = w.envs.iter().map(|x| x.slug.clone()).collect();
    for gone in before.iter().filter(|x| !now.contains(x)) {
        e.store.with(|c| c.execute("DELETE FROM env_environments WHERE project_id=? AND slug=?", params![pid, gone]))?;
        profiles::on_delete(e, pid, gone)?;
    }
    for we in &w.envs {
        let name = crate::ext::envplus::layers::title_of(&we.slug);
        e.store.with(|c| {
            c.execute(
                "INSERT INTO env_environments(project_id, slug, name, mode, created_at) VALUES(?,?,?,'standalone',?) ON CONFLICT(project_id, slug) DO NOTHING",
                params![pid, we.slug, name, crate::store::now()],
            )
        })?;
        // Safety: the file's, but never below what someone pinned (an agent can raise it, never lower it).
        let cur = profiles::profile(e, pid, &we.slug);
        let safety = if cur.safety_set { cur.safety.max(we.safety) } else { we.safety };
        let hooks = serde_json::to_string(&we.hooks).unwrap_or_else(|_| "[]".into());
        e.store.with(|c| {
            c.execute(
                "INSERT INTO env_profiles(project_id, env, safety, hooks, updated_at) VALUES(?,?,?,?,?)
                 ON CONFLICT(project_id, env) DO UPDATE SET safety=excluded.safety, hooks=excluded.hooks, updated_at=excluded.updated_at",
                params![pid, we.slug, safety.as_str(), hooks, crate::store::now()],
            )
        })?;
        if cur.hooks != we.hooks {
            crate::authority::note_hooks(e, pid, &we.slug, &we.hooks, by_person);
        }
        for s in &services {
            let row = we.overrides.get(&s.name);
            let old = profiles::service_env(e, &s.id, &we.slug);
            match row {
                Some(r) => {
                    e.store.with(|c| {
                        c.execute(
                            "INSERT INTO service_env(service_id, env, enabled, command, port) VALUES(?,?,?,?,?)
                             ON CONFLICT(service_id, env) DO UPDATE SET enabled=excluded.enabled, command=excluded.command, port=excluded.port",
                            params![s.id, we.slug, r.enabled as i64, r.command, r.port.map(i64::from)],
                        )
                    })?;
                    if r.command.is_some() && r.command != old.command {
                        let mut eff = s.clone();
                        eff.command = r.command.clone().unwrap_or_default();
                        crate::authority::note_command_env(e, &eff, &we.slug, by_person);
                    }
                }
                None => {
                    e.store.with(|c| c.execute("DELETE FROM service_env WHERE service_id=? AND env=?", params![s.id, we.slug]))?;
                }
            }
        }
    }
    e.store.set_setting(&made_key(pid), &json!(now))?;
    if !now.contains(&p.run_env) && now.contains(&w.default_env) {
        e.store.update_project_field(pid, "run_env", Some(&w.default_env))?;
    }
    e.bump();
    Ok(())
}

// starting ------------------------------------------------------------------------------------------------------------

fn blocker(kind: &str, message: String, fix: &str, target: Option<String>) -> Blocker {
    Blocker { kind: kind.into(), message, fix: fix.into(), target }
}

/// Before anything starts: the file is read again if it changed, and its problems, an environment it doesn't have,
/// or a missing required key stop the start. Nothing to do for a project without a setup file.
pub fn check_start(e: &Engine, p: &Project, env: &str, service: Option<&str>) -> Result<(), StartError> {
    let synced = match sync(e, p) {
        Ok(s) => s,
        Err(ps) => {
            let b: Vec<Blocker> = ps.iter().map(|x| blocker("setup-file", x.to_string(), "Fix forge.toml (forge check lists every problem), then start again.", None)).collect();
            return Err(StartError { message: format!("{}'s forge.toml has {} problem{}:\n{}", p.name, ps.len(), if ps.len() == 1 { "" } else { "s" }, problems_text(&ps)), blockers: b });
        }
    };
    if !synced {
        return Ok(());
    }
    let Some(m) = manifest(e, p) else { return Ok(()) };
    if m.env_or_implicit(env).is_none() {
        let msg = format!("{}'s forge.toml has no environment called {env}. Environments in it: {}.", p.name, m.env_names().join(", "));
        return Err(StartError { message: msg.clone(), blockers: vec![blocker("setup-file", msg, "Start one of those, or add it to forge.toml.", None)] });
    }
    // Required keys: their values live in the vault; a missing one is asked for (the window's "Set NAME").
    let names: Vec<String> = match service {
        Some(s) => vec![s.to_string()],
        None => m.app.keys().filter(|a| m.app_in_env(a, env)).cloned().collect(),
    };
    let mut missing: BTreeSet<String> = BTreeSet::new();
    for n in &names {
        let Some(s) = e.store.services(Some(&p.id)).into_iter().find(|s| s.name == *n) else { continue };
        let vals = crate::ext::envplus::layered_values(e, p, &s.id, env).unwrap_or_default();
        for (k, sec) in &m.secret {
            if sec.required && (sec.apps.is_empty() || sec.apps.contains(n)) && vals.get(k).is_none_or(|v| v.is_empty()) {
                missing.insert(k.clone());
            }
        }
    }
    if !missing.is_empty() {
        let b: Vec<Blocker> = missing
            .iter()
            .map(|k| {
                let note = m.secret.get(k).and_then(|s| s.note.clone());
                e.ask_secret(&p.id, k, note.as_deref().or(Some("forge.toml says it is required")));
                blocker("secret", format!("Set {k}: forge.toml says {} needs it{}.", p.name, note.map(|n| format!(" ({n})")).unwrap_or_default()), "Set it in the Forge window (Keys), then start again.", Some(k.clone()))
            })
            .collect();
        let list: Vec<&str> = missing.iter().map(String::as_str).collect();
        return Err(StartError { message: format!("{} can't start in {env} yet: set {} first (Forge window, Keys).", p.name, list.join(", ")), blockers: b });
    }
    Ok(())
}

fn manifest(e: &Engine, p: &Project) -> Option<fm::Manifest> {
    loaded().lock().unwrap().get(&key(e, &p.id)).and_then(|l| l.manifest.clone())
}

/// The file's plain values for this app or job in `env` (under the vault's).
pub fn extend_env(e: &Engine, p: &Project, s: &Service, env: &str, out: &mut BTreeMap<String, String>) {
    let Some(m) = manifest(e, p) else { return };
    let values = if s.kind == JOB_KIND { m.planned_job(&s.name, env).map(|j| j.values).ok() } else { m.planned_app(&s.name, env).map(|a| a.values).ok() };
    for (k, v) in values.into_iter().flatten() {
        out.entry(k).or_insert(v);
    }
}

/// A start with no service named leaves a setup file's jobs out (other projects' services start as before).
pub fn is_job(s: &Service) -> bool {
    s.kind == JOB_KIND && launchable().lock().unwrap().contains_key(&s.project_id)
}

// running commands ----------------------------------------------------------------------------------------------------

/// The supervisor's process for an app or job of a setup file: a built-in line runs as `<forge> sh -c <line>` (the
/// same on every system), a `.sh` script in bash. `None`: not a setup-file process, or a line only bash can run
/// (the validator refuses those): the supervisor launches it as before.
pub fn launch(project: &str, service: &str, cmd: &str, cwd: &Path) -> Option<std::process::Command> {
    let root = launchable().lock().unwrap().get(project).filter(|(_, s)| s.contains(service)).map(|(r, _)| r.clone())?;
    match fm::classify(cmd) {
        fm::RunKind::Builtin => self_exe().map(|exe| builtin_command(&exe, cmd)),
        fm::RunKind::Script { path, args } => {
            let path = script_path(&root, cwd, &path);
            script_command(fm::shell::find_bash().ok()?, &path, &args)
        }
        fm::RunKind::NeedsBash(_) => None,
    }
}

/// A script's path as written, relative to the app's folder; else the project's (`.forge/scripts/x.sh` from an app
/// with its own `dir`), made absolute.
pub fn script_path(root: &Path, cwd: &Path, path: &str) -> String {
    let p = Path::new(path);
    if p.is_absolute() || cwd.join(p).is_file() || !root.join(p).is_file() {
        return path.to_string();
    }
    root.join(p).to_string_lossy().into_owned()
}

fn script_command(bash: fm::shell::Bash, path: &str, args: &[String]) -> Option<std::process::Command> {
    match bash {
        fm::shell::Bash::Native(b) => {
            let mut c = std::process::Command::new(b);
            c.arg(path).args(args);
            Some(c)
        }
        fm::shell::Bash::Wsl(w) => {
            let mut c = std::process::Command::new(w);
            c.arg("bash").arg(path.replace('\\', "/")).args(args);
            Some(c)
        }
    }
}

/// This forge binary (a test binary isn't one: unit tests run lines the old way).
fn self_exe() -> Option<PathBuf> {
    if cfg!(test) { None } else { std::env::current_exe().ok() }
}

/// `<forge> sh -c <line>`.
pub fn builtin_command(exe: &Path, line: &str) -> std::process::Command {
    let mut c = std::process::Command::new(exe);
    c.arg("sh").arg("-c").arg(line);
    c
}

/// `forge sh -c "<line>"`: the line in Forge's built-in shell; its exit code.
pub fn sh_main(line: &str) -> i32 {
    use std::io::Write;
    let r = fm::shell::Command::new(line).spawn(|stream, l| match stream {
        fm::shell::Stream::Stdout => {
            let mut o = std::io::stdout().lock();
            let _ = writeln!(o, "{l}");
            let _ = o.flush();
        }
        fm::shell::Stream::Stderr => {
            let _ = writeln!(std::io::stderr().lock(), "{l}");
        }
    });
    match r {
        Ok(h) => h.wait(),
        Err(x) => {
            eprintln!("forge: {x}");
            127
        }
    }
}

// a job's Run button ----------------------------------------------------------------------------------------------

/// Runs one job now, as a step before start runs (same values, folder, time limit and log), and says how it ended.
pub fn run_job(e: &Engine, project: &str, job: &str, env: Option<&str>) -> R<Value> {
    let p = e.project(project)?;
    let env = e.start_env(&p, env);
    check_start(e, &p, &env, None).map_err(|x| x.message)?;
    let m = manifest(e, &p).ok_or_else(|| format!("{} has no forge.toml: jobs come from its setup file", p.name))?;
    let j = m.planned_job(job, &env).map_err(|x| x.to_string())?;
    if !m.job_in_env(job, &env) {
        return Err(format!("The job {job} is not part of the {env} environment (its `envs` list)."));
    }
    let safety = profiles::safety(e, &p.id, &env);
    if safety != profiles::Safety::Local && !crate::authority::is_person() {
        return Err(format!("{env} is a {} environment: only the person runs a job there, from the Forge window.", safety.as_str()));
    }
    let h = Hook { name: j.name.clone(), service: j.name.clone(), command: j.run.clone(), when: "before-start".into(), timeout_seconds: j.timeout_seconds.unwrap_or(profiles::HOOK_TIMEOUT_DEFAULT) };
    let t0 = std::time::Instant::now();
    let r = e.run_job_hook(&p, &h, &env);
    let secs = t0.elapsed().as_secs_f32();
    e.store.add_event("setupfile.job", Some(&p.id), Some(job), &format!("ran {job} ({env}): {}", if r.is_ok() { "done" } else { "failed" }));
    Ok(match r {
        Ok(()) => json!({"ok": true, "job": job, "environment": env, "seconds": secs, "exitCode": 0}),
        Err(x) => json!({"ok": false, "job": job, "environment": env, "seconds": secs, "error": x}),
    })
}

// views ---------------------------------------------------------------------------------------------------------------

/// The setup file of a project: its text, problems, and the plan of each environment. `None`: it has none.
pub fn view(e: &Engine, p: &Project) -> Option<Value> {
    let l = load(e, p)?;
    let root = Path::new(&p.path);
    let plans: Vec<Value> = l.manifest.as_ref().map(|m| m.env_names().iter().map(|n| plan_json(m, n)).collect()).unwrap_or_default();
    Some(json!({
        "projectId": p.id, "file": file_of(p).to_string_lossy(), "setupFile": true,
        "text": l.text, "problems": l.problems.iter().map(problem_json).collect::<Vec<_>>(), "ok": l.problems.is_empty(),
        "defaultEnvironment": l.manifest.as_ref().map(|m| m.default_env().to_string()),
        "plans": plans, "private": fm::is_private(root),
    }))
}

/// MCP `get_manifest` for a setup-file project (None: the project has no `forge.toml`; the old answer stands).
pub fn mcp_view(e: &Engine, project: &str) -> Option<Result<Value, String>> {
    let p = e.project(project).ok()?;
    let mut v = view(e, &p)?;
    v["next"] = json!(if v["ok"] == true {
        "forge.toml is the source of truth for this project: edit the file to change how it runs (forge check lists problems)."
    } else {
        "Fix the problems listed (each has its line number), then check again."
    });
    Some(Ok(v))
}

// writing the file (always private first) -----------------------------------------------------------------------------

/// Writes `forge.toml` (or a file under `.forge/`), private first: git is told to ignore it before it exists.
pub fn write_private(root: &Path, rel: &str, text: &str) -> R<()> {
    fm::ensure_private(root).map_err(|x| format!("couldn't keep the setup file private: {x}"))?;
    let path = root.join(rel);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|x| x.to_string())?;
    }
    std::fs::write(&path, text).map_err(|x| format!("couldn't write {}: {x}", path.display()))
}

/// `forge init` from what the engine knows about the project (apps, jobs, environments, steps, overrides,
/// databases). Pure enough to test: reads the store only.
pub fn manifest_from_engine(e: &Engine, p: &Project) -> fm::Manifest {
    let mut m = fm::Manifest { name: crate::store::slug(&p.name), ..Default::default() };
    let services = e.store.services(Some(&p.id));
    let hook_names: BTreeSet<String> = profiles::hook_names(e, &p.id).into_iter().collect();
    for s in &services {
        let dir = (s.cwd != "." && !s.cwd.is_empty()).then(|| s.cwd.clone());
        if s.kind == JOB_KIND {
            m.job.insert(s.name.clone(), fm::Job { dir, run: s.command.clone(), ..Default::default() });
        } else {
            m.app.insert(s.name.clone(), fm::App { dir, run: s.command.clone(), port: s.port, ..Default::default() });
        }
    }
    if let Some(first) = services.iter().find(|s| s.kind != JOB_KIND && s.port.is_some() && !s.internal_only)
        && let Some(a) = m.app.get_mut(&first.name)
    {
        a.open = true;
    }
    // Databases connected to its services.
    let res = e.store.resources(None);
    for x in e.store.edges(Some(&p.id)) {
        if let Some(r) = res.iter().find(|r| r.id == x.resource_id) {
            let kind = match r.kind.as_str() {
                "redis" => "valkey",
                k => k,
            };
            if fm::RECIPES.contains(&kind) && !m.resource.contains_key(kind) {
                let mut gives = fm::Map::new();
                gives.insert(x.env_name.clone(), "{url}".into());
                m.resource.insert(kind.to_string(), fm::Resource { use_: Some(kind.to_string()), gives, ..Default::default() });
            }
        }
    }
    // Environments with something of their own: safety, steps, overrides.
    for c in crate::ext::envplus::env_choices(e, p) {
        let prof = profiles::profile(e, &p.id, &c.slug);
        let mut env = fm::Env::default();
        let used = c.slug == p.run_env || !prof.hooks.is_empty() || prof.safety_set;
        if !used {
            continue;
        }
        env.safety = Some(match profiles::safety(e, &p.id, &c.slug) {
            profiles::Safety::Local => fm::Safety::Local,
            profiles::Safety::Shared => fm::Safety::Shared,
            profiles::Safety::Production => fm::Safety::Production,
        });
        if env.safety == Some(fm::Safety::Local) {
            env.resources = m.resource.keys().cloned().collect();
        }
        for h in &prof.hooks {
            // A step becomes a job (its own name), run in its service's folder.
            if !m.job.contains_key(&h.name) && !m.app.contains_key(&h.name) {
                let dir = services.iter().find(|s| s.name == h.service).map(|s| s.cwd.clone()).filter(|d| d != ".");
                m.job.insert(h.name.clone(), fm::Job { dir, run: h.command.clone(), ..Default::default() });
            }
            if env.safety == Some(fm::Safety::Local) {
                env.before.push(h.name.clone());
            }
        }
        for s in &services {
            let o = profiles::service_env(e, &s.id, &c.slug);
            if o.command.is_some() || o.port.is_some() {
                env.app.insert(s.name.clone(), fm::Override { run: o.command.clone(), port: o.port, ..Default::default() });
            }
        }
        m.env.insert(c.slug.clone(), env);
    }
    let _ = hook_names;
    if !m.env.contains_key(&p.run_env) && !m.env.is_empty() {
        m.default_env = m.env.keys().next().cloned();
    } else if p.run_env != "local" && m.env.contains_key(&p.run_env) {
        m.default_env = Some(p.run_env.clone());
    }
    m
}

/// `forge init` for a folder Forge doesn't know: what the scout finds.
pub fn manifest_from_scout(root: &Path) -> fm::Manifest {
    let sc = crate::scout::scout(root);
    let name = root.file_name().map(|n| crate::store::slug(&n.to_string_lossy())).unwrap_or_else(|| "project".into());
    let mut m = fm::Manifest { name, ..Default::default() };
    for s in &sc.services {
        let dir = (s.cwd != "." && !s.cwd.is_empty()).then(|| s.cwd.clone());
        m.app.insert(crate::store::slug(&s.name), fm::App { dir, run: s.command.clone(), port: s.port, ..Default::default() });
    }
    if let Some((_, a)) = m.app.iter_mut().find(|(_, a)| a.port.is_some()) {
        a.open = true;
    }
    for r in &sc.resources {
        let kind = if r == "redis" { "valkey" } else { r.as_str() };
        if fm::RECIPES.contains(&kind) {
            let gives = forge_compose::default_gives(kind).into_iter().collect();
            m.resource.insert(kind.to_string(), fm::Resource { use_: Some(kind.to_string()), gives, ..Default::default() });
        }
    }
    m
}

/// `forge init`: writes `forge.toml` into `path` (never over one without `force`). Returns the text written.
pub fn init(e: &Engine, path: &str, force: bool) -> R<Value> {
    let root = PathBuf::from(path);
    if !root.is_dir() {
        return Err(format!("{path} is not a folder"));
    }
    let file = root.join(fm::FILE_NAME);
    if file.exists() && !force {
        return Err(format!("{} is there already: Forge didn't change it (add --force to write it again).", file.display()));
    }
    let canon = root.canonicalize().unwrap_or(root.clone());
    let known = e.store.projects().into_iter().find(|p| Path::new(&p.path).canonicalize().is_ok_and(|x| x == canon));
    let (m, from) = match &known {
        Some(p) => (manifest_from_engine(e, p), "what Forge knows about the project"),
        None => (manifest_from_scout(&root), "what Forge found in the folder"),
    };
    let text = fm::to_toml(&m);
    write_private(&root, fm::FILE_NAME, &text)?;
    let problems = fm::check(&text);
    Ok(json!({"file": file.to_string_lossy(), "text": text, "from": from, "projectId": known.map(|p| p.id), "problems": problems.iter().map(problem_json).collect::<Vec<_>>()}))
}

// API -----------------------------------------------------------------------------------------------------------------

fn bad(m: impl Into<String>) -> (u16, String) {
    (400, m.into())
}

/// `GET /api/projects/{id}/setup-file`, `POST .../setup-file/sync`, `POST .../setup-file/allow-commit` (the person
/// only), `POST .../jobs/{job}/run`, `POST .../down`, `POST /api/setup-file/init {path, force}`.
pub fn route(e: &Engine, m: &Method, seg: &[&str], b: &Value) -> Option<Result<Value, (u16, String)>> {
    let pr = |id: &str| e.project(id).map_err(|x| (404, x));
    Some(match (m, seg) {
        (Method::Get, ["api", "projects", id, "setup-file"]) => pr(id).map(|p| view(e, &p).unwrap_or_else(|| json!({"projectId": p.id, "setupFile": false}))),
        (Method::Post, ["api", "projects", id, "setup-file", "sync"]) => pr(id).map(|p| match sync(e, &p) {
            Ok(has) => json!({"ok": true, "setupFile": has}),
            Err(ps) => json!({"ok": false, "setupFile": true, "problems": ps.iter().map(problem_json).collect::<Vec<_>>()}),
        }),
        (Method::Post, ["api", "projects", id, "setup-file", "allow-commit"]) => pr(id).and_then(|p| {
            crate::authority::require_person("allow committing the setup file").map_err(|x| (403, x))?;
            let n = fm::allow_commit(Path::new(&p.path)).map_err(|x| bad(x.to_string()))?;
            e.store.add_event("setupfile.allow-commit", Some(&p.id), None, &format!("{}: forge.toml and .forge/ may be committed now", p.name));
            Ok(json!({"ok": true, "removed": n}))
        }),
        (Method::Post, ["api", "projects", id, "jobs", job, "run"]) => run_job(e, id, job, b["environment"].as_str()).map_err(bad),
        (Method::Post, ["api", "projects", id, "down"]) => pr(id).and_then(|p| down(e, &p).map_err(bad)),
        (Method::Post, ["api", "setup-file", "init"]) => init(e, b["path"].as_str().unwrap_or(""), b["force"].as_bool() == Some(true)).map_err(bad),
        _ => return None,
    })
}

/// `forge down`: the project's apps stop.
pub fn down(e: &Engine, p: &Project) -> R<Value> {
    let env = e.running_env_of(&p.id).unwrap_or_else(|| p.run_env.clone());
    e.stop(&p.id, None)?;
    Ok(json!({"ok": true, "environment": env}))
}
