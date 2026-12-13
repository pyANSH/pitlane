//! A deploy while it runs (v2 `deploys.ts`): one thread per deploy, one deploy per project at a time, every line
//! redacted into the deploy's own log file (and the project's `deploy` log), the row's step and status kept current.
//!
//!   SSH machine with Docker (`kamal`): build the image here (the repo's Dockerfile, else one Forge writes in a temp
//!     folder), ship it (`docker save | ssh docker load`, or the target's registry), start the prod databases next to
//!     it, start the new container, wait until it answers, switch Caddy to it, check it from here, and go back to the
//!     last healthy version by itself when that check fails.
//!   Static site: build the frontend here, copy the files over (scp) to a folder Caddy serves, switch, check.
//!   Files (`artefact`): build here, keep the outputs under Forge's data folder for download.
//!
//! Secret values: read from the vault (prod) into this process for one run, sent to the target inside the script on
//! ssh's stdin (written there as a mode-600 docker env file), never on a command line, in a row, an event or the log.

use super::db::{self, Deploy, NewDeploy, Target};
use super::plan::{self, BuildHow, Step};
use super::remote::{self, AppRun, Sink, Ssh};
use crate::engine::Engine;
use crate::platform;
use crate::store::{Project, Service};
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

const BUILD_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const ARTEFACT_TIMEOUT: Duration = Duration::from_secs(90 * 60);
const SHIP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const REMOTE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const HEALTH_TRIES: u32 = 10;
/// The SSH check before a build (ssh's own ConnectTimeout is 10 s; this also covers a login that hangs).
const REACH_TIMEOUT: Duration = Duration::from_secs(30);

pub const NO_TARGET: &str = "No deploy target yet: the user adds one in Forge on the Deploy targets page (g y): a machine with Docker reached over SSH, a static site, or files.";
pub const NO_COOLIFY: &str = "Coolify targets aren't in Forge native: add the machine itself as an SSH target with Docker.";

// one deploy per project ------------------------------------------------------------------------------------------

fn running() -> &'static Mutex<HashMap<String, Arc<AtomicBool>>> {
    static R: OnceLock<Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
    R.get_or_init(Default::default)
}

fn key(e: &Engine, project: &str) -> String {
    format!("{}|{project}", e.data.display())
}

pub fn is_running(e: &Engine, project: &str) -> bool {
    running().lock().unwrap().contains_key(&key(e, project))
}

/// Stops the running deploy of a project: its current command is killed; nothing switches over.
pub fn cancel(e: &Engine, project: &str) -> bool {
    match running().lock().unwrap().get(&key(e, project)) {
        Some(c) => {
            c.store(true, Ordering::Relaxed);
            true
        }
        None => false,
    }
}

fn claim(e: &Engine, p: &Project) -> Result<Arc<AtomicBool>, String> {
    let mut g = running().lock().unwrap();
    let k = key(e, &p.id);
    if g.contains_key(&k) {
        return Err(format!("{} is deploying right now: one deploy at a time", p.name));
    }
    let c = Arc::new(AtomicBool::new(false));
    g.insert(k, c.clone());
    Ok(c)
}

fn release(e: &Engine, project: &str) {
    running().lock().unwrap().remove(&key(e, project));
}

// the log ---------------------------------------------------------------------------------------------------------

pub fn log_path(e: &Engine, project: &str, id: &str) -> PathBuf {
    e.data.join("deploys").join(project).join(format!("{id}.log"))
}

pub fn read_log(e: &Engine, d: &Deploy, tail: usize) -> Vec<String> {
    let text = std::fs::read_to_string(log_path(e, &d.project_id, &d.id)).unwrap_or_default();
    let lines: Vec<String> = text.lines().filter(|l| !l.is_empty()).map(|l| l.replace(FROM_PROGRAM, "")).collect();
    let n = lines.len();
    lines[n.saturating_sub(tail)..].to_vec()
}

/// Marks (invisibly, after the time) a line that came from a program Forge ran: a build, `docker`, `ssh`.
const FROM_PROGRAM: char = '\u{2063}';

/// Only Forge's own lines (steps, summaries), never what a program printed: what an agent reads of a deploy built from
/// uncommitted changes, whose build output can hold anything the new code printed.
pub fn read_log_own(e: &Engine, d: &Deploy, tail: usize) -> Vec<String> {
    let text = std::fs::read_to_string(log_path(e, &d.project_id, &d.id)).unwrap_or_default();
    let lines: Vec<String> = text.lines().filter(|l| !l.is_empty() && !l.contains(FROM_PROGRAM)).map(String::from).collect();
    let n = lines.len();
    lines[n.saturating_sub(tail)..].to_vec()
}

/// What an agent (or any caller that is not the person) is told about a deploy's failure, whatever the deploy was built
/// from: Forge's own words, never the error text (which can hold a program's output). The person reads the rest on the
/// Deploy tab.
#[allow(dead_code)] // the agent-facing views in src/ext/deploys.rs call it
pub fn agent_error(d: &Deploy) -> Option<String> {
    d.error.as_ref().map(|_| format!("It failed at step \"{}\". The details are on the Deploy tab: the person can read them there.", d.step))
}

/// A deploy built from uncommitted changes (or with no git history): its tag says so.
pub fn built_from_uncommitted(d: &Deploy) -> bool {
    d.version.as_deref().is_some_and(|v| v.contains("-dirty-") || v.starts_with("nogit-"))
}

/// Every line goes through here: ANSI off, this run's own values and every vault value replaced, then kept.
#[derive(Clone)]
pub struct Log {
    e: Engine,
    project: String,
    file: PathBuf,
    secrets: Arc<Mutex<Vec<(String, String)>>>,
    hide: Arc<Mutex<Vec<String>>>,
    write: Arc<Mutex<()>>,
}

impl Log {
    fn new(e: &Engine, project: &str, id: &str) -> Log {
        Log {
            e: e.clone(),
            project: project.into(),
            file: log_path(e, project, id),
            secrets: Arc::new(Mutex::new(crate::redact::known_secrets(e))),
            hide: Default::default(),
            write: Default::default(),
        }
    }

    /// A value this run holds (a generated password, a connection string): hidden even before the vault has it.
    fn hide(&self, v: &str) {
        if v.len() >= 4 {
            let mut h = self.hide.lock().unwrap();
            h.push(v.to_string());
            h.sort_by_key(|x| std::cmp::Reverse(x.len()));
        }
    }

    fn refresh(&self) {
        *self.secrets.lock().unwrap() = crate::redact::known_secrets(&self.e);
    }

    fn clean(&self, raw: &str) -> String {
        let mut t = crate::logs::strip_ansi(raw).trim_end().to_string();
        for v in self.hide.lock().unwrap().iter() {
            if t.contains(v.as_str()) {
                t = t.replace(v.as_str(), "[redacted]");
            }
        }
        crate::redact::redact(&t, &self.secrets.lock().unwrap())
    }

    fn line(&self, raw: &str) {
        self.write_line(raw, false);
    }

    fn write_line(&self, raw: &str, from_program: bool) {
        let t = self.clean(raw);
        {
            let _g = self.write.lock().unwrap();
            if let Some(d) = self.file.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.file) {
                let _ = writeln!(f, "{} {}{t}", plan::iso(crate::logs::now_ms()), if from_program { FROM_PROGRAM.to_string() } else { String::new() });
            }
        }
        // The project's log (what an agent reads with the log tools) gets Forge's own lines only: what a build, `docker`
        // or `ssh` printed stays in the deploy's own log, for the person (a deploy from uncommitted changes, or one
        // committed a moment before the click, can print anything).
        if !from_program {
            self.e.logs.push(&self.project, "deploy", &t, false);
        }
    }

    fn sink(&self) -> Sink {
        let me = self.clone();
        Arc::new(move |l: &str| me.write_line(l, true))
    }
}

// a run -----------------------------------------------------------------------------------------------------------

struct Run {
    e: Engine,
    id: String,
    p: Project,
    s: Service,
    t: Target,
    log: Log,
    cancel: Arc<AtomicBool>,
    health: String,
    primary: bool,
}

/// A temporary folder that goes away with the run (generated Dockerfiles, a staged plain-HTML site).
struct Tmp(PathBuf);
impl Tmp {
    fn new(id: &str) -> Result<Tmp, String> {
        let p = std::env::temp_dir().join(format!("forge-deploy-{id}"));
        std::fs::create_dir_all(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        Ok(Tmp(p))
    }
    fn write(&self, name: &str, text: &str) -> Result<PathBuf, String> {
        let f = self.0.join(name);
        std::fs::write(&f, text).map_err(|e| format!("{}: {e}", f.display()))?;
        Ok(f)
    }
}
impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Run {
    fn dir(&self) -> PathBuf {
        Path::new(&self.p.path).join(&self.s.cwd)
    }
    fn line(&self, s: &str) {
        self.log.line(s)
    }
    fn host(&self) -> &str {
        self.t.host.as_deref().unwrap_or("")
    }
    fn ssh(&self) -> Result<Ssh, String> {
        let host = self.t.host.as_deref().ok_or("this target has no host")?;
        let s = Ssh::new(&self.t.ssh_user, host, self.t.ssh_port, self.t.ssh_key.as_deref())?;
        remote::ssh_bin()?;
        Ok(s)
    }
    /// A few seconds' check that SSH gets in, before a build that can take minutes: an unreachable machine, a name
    /// that doesn't resolve or a refused key is said plainly at once instead of after the build.
    fn reach(&self, ssh: &Ssh) -> Result<(), String> {
        if let Some(k) = &ssh.key
            && !k.is_file()
        {
            return Err(format!("There is no key {} in your .ssh folder: pick another key for {} on the Deploy targets page", self.t.ssh_key.as_deref().unwrap_or(""), self.t.name));
        }
        self.line(&format!("Checking that SSH reaches {}@{}:{}", self.t.ssh_user, self.host(), self.t.ssh_port));
        let mut c = Command::new(remote::ssh_bin()?);
        c.args(ssh.ssh_args(false, remote::SH));
        let last = Arc::new(Mutex::new(String::new()));
        let (l, log) = (last.clone(), self.log.sink());
        let sink: Sink = Arc::new(move |x: &str| {
            if !x.trim().is_empty() {
                *l.lock().unwrap() = x.trim().to_string();
            }
            log(x)
        });
        let code = remote::stream(c, Some(b"exit 0\n".to_vec()), &self.cancel, REACH_TIMEOUT, sink)?;
        if self.cancel.load(Ordering::Relaxed) {
            return Err("Stopped".into());
        }
        if code != 0 {
            return Err(plan::ssh_failure(&self.t.ssh_user, self.host(), self.t.ssh_port, &last.lock().unwrap()));
        }
        Ok(())
    }
    fn step(&self, s: Step) {
        db::set_step(&self.e, &self.id, s.as_str());
    }
    /// Moves on after a step that worked (the step machine decides where to).
    fn advance(&self, s: Step) {
        self.step(plan::next_step(&self.t.kind, s, true, false).0);
    }
    fn run(&self, cmd: Command, input: Option<Vec<u8>>, timeout: Duration) -> Result<i32, String> {
        remote::stream(cmd, input, &self.cancel, timeout, self.log.sink())
    }
    /// A script on the target (on ssh's stdin).
    fn remote(&self, ssh: &Ssh, script: String) -> Result<i32, String> {
        let mut c = Command::new(remote::ssh_bin()?);
        c.args(ssh.ssh_args(false, remote::SH));
        let code = self.run(c, Some(script.into_bytes()), REMOTE_TIMEOUT)?;
        if code == 255 {
            return Err(format!("SSH to {}@{} failed: Test SSH on the Deploy targets page shows why", self.t.ssh_user, self.host()));
        }
        Ok(code)
    }
    fn proxy_host(&self) -> Option<String> {
        plan::proxy_host_for(self.t.domain.as_deref(), &self.p.id, &self.s.name, self.primary)
    }
    fn stack(&self) -> String {
        self.s.stack.clone().filter(|x| !x.is_empty()).unwrap_or_else(|| self.p.stack.clone())
    }
}

fn event(e: &Engine, kind: &str, project: &str, deploy: &str, summary: &str) {
    e.store.add_event(kind, Some(project), Some(&format!("deploy:{deploy}")), summary);
    e.bump();
}

fn finish(r: &Run, status: &str, error: Option<&str>) {
    let safe = error.map(|x| r.log.clean(x));
    if !db::finish(&r.e, &r.id, status, safe.as_deref()) {
        return;
    }
    let d = db::get(&r.e, &r.id);
    let secs = d.as_ref().and_then(|d| d.duration_ms).unwrap_or(0) / 1000;
    let word = match status {
        "healthy" => "Done",
        "rolled-back" => "Rolled back",
        _ => "Failed",
    };
    r.line(&format!("{word} in {secs} s{}", safe.as_ref().map(|x| format!(": {x}")).unwrap_or_default()));
    let what = format!("{} / {}", r.p.name, r.s.name);
    let url = d.as_ref().and_then(|d| d.url.clone()).map(|u| format!(" ({u})")).unwrap_or_default();
    let version = d.as_ref().and_then(|d| d.version.clone()).map(|v| format!(" to {v}")).unwrap_or_default();
    let summary = match status {
        "healthy" => format!("{what} deployed to {}{url} in {secs} s", r.t.name),
        "rolled-back" => format!("{what} on {} rolled back{version}", r.t.name),
        _ => format!("Deploy of {what} to {} failed: {}", r.t.name, safe.as_deref().unwrap_or("see the log")),
    };
    event(&r.e, &format!("deploy.{status}"), &r.p.id, &r.id, &summary);
}

/// The service a deploy means when none is named: a frontend first, else one with a port, else the first.
pub fn pick_service(services: &[Service], name: Option<&str>) -> Option<Service> {
    if let Some(n) = name {
        return services.iter().find(|s| s.name == n).cloned();
    }
    let c: Vec<&Service> = services.iter().filter(|s| s.kind != "gateway").collect();
    c.iter()
        .find(|s| s.framework.as_deref().is_some_and(|f| plan::static_out(f).is_some()))
        .or_else(|| c.iter().find(|s| s.port.is_some()))
        .or(c.first())
        .map(|s| (*s).clone())
}

// start, rollback, test -------------------------------------------------------------------------------------------

pub struct StartInput {
    pub target: String,
    pub service: Option<String>,
    pub platform: Option<String>,
    pub health_path: Option<String>,
    pub who: String,
}

fn spawn(run: Run, body: impl FnOnce(&Run) -> Result<(), String> + Send + 'static) {
    std::thread::spawn(move || {
        if let Err(m) = body(&run) {
            run.line(&format!("Forge: {m}"));
            finish(&run, "failed", Some(&m));
        }
        release(&run.e, &run.p.id);
    });
}

/// Starts a deploy in the background; the row comes back at once (its log grows as it goes).
pub fn start(e: &Engine, project: &str, i: StartInput) -> Result<Deploy, String> {
    let p = e.project(project)?;
    // The security package's check (a secret in the code stops it); nothing while that package isn't installed.
    crate::packages::security::gate(e, &p.id, "deploy").map_err(|f| crate::packages::security::gate_words(&f))?;
    if db::targets(e).is_empty() {
        return Err(NO_TARGET.into());
    }
    let t = db::find_target(e, &i.target).ok_or_else(|| format!("no deploy target `{}` (deploy_targets lists them)", i.target))?;
    if t.kind == "coolify" {
        return Err(NO_COOLIFY.into());
    }
    let health = i.health_path.filter(|h| !h.is_empty()).unwrap_or_else(|| "/".into());
    if !plan::is_health_path(&health) {
        return Err("healthPath: a plain path like /health".into());
    }
    if let Some(pl) = &i.platform
        && !plan::PLATFORMS.contains(&pl.as_str())
    {
        return Err(format!("platform: one of {}", plan::PLATFORMS.join(", ")));
    }
    let services = e.store.services(Some(&p.id));
    let s = pick_service(&services, i.service.as_deref()).ok_or_else(|| match &i.service {
        Some(n) => format!("no service {n} in {} (services: {})", p.name, services.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")),
        None => format!("{} has no service to deploy", p.name),
    })?;
    let primary = pick_service(&services, None).is_some_and(|x| x.name == s.name);
    let cancel = claim(e, &p)?;
    let id = db::new_id("dep");
    let d = match db::insert(e, &NewDeploy { id: &id, project: &p.id, service: &s.name, target: &t, step: "build", who: &i.who, rollback_of: None }) {
        Ok(d) => d,
        Err(x) => {
            release(e, &p.id);
            return Err(x);
        }
    };
    event(e, "deploy.started", &p.id, &id, &format!("Deploy of {} / {} to {} started ({})", p.name, s.name, t.name, i.who));
    let log = Log::new(e, &p.id, &id);
    let run = Run { e: e.clone(), id, p, s, t, log, cancel, health, primary };
    let platform = i.platform;
    spawn(run, move |r| {
        // A checkpoint first (the checkpoints package, when installed and on for the project).
        match crate::packages::checkpoints::checkpoint_before(&r.e, &r.p.id, "deploy") {
            Ok(Some(cp)) => r.line(&format!("Forge: checkpoint {} before deploying", cp["id"].as_str().unwrap_or(""))),
            Ok(None) => {}
            Err(x) => r.line(&format!("Forge: no checkpoint before deploying: {x}")),
        }
        match r.t.kind.as_str() {
            "artefact" => artefacts(r, platform.as_deref()),
            "static" => static_site(r),
            _ => server(r),
        }
    });
    Ok(d)
}

/// Back to an earlier healthy deploy (an id), or the last healthy one before what serves now.
pub fn rollback(e: &Engine, project: &str, deploy_id: Option<&str>, who: &str) -> Result<Deploy, String> {
    let p = e.project(project)?;
    if is_running(e, &p.id) {
        return Err(format!("{} is deploying right now", p.name));
    }
    let all = db::list(e, &p.id, 100);
    let to = match deploy_id {
        Some(id) => all.iter().find(|d| d.id == id).cloned().ok_or_else(|| format!("no deploy {id} of {}", p.name))?,
        None => db::current(&all)
            .and_then(|c| c.target_id.as_deref().and_then(|t| db::healthy_before(e, &p.id, &c.service, t, c.version.as_deref())))
            .ok_or("No earlier healthy deploy to go back to")?,
    };
    if to.status != "healthy" || to.version.is_none() || to.kind == "artefact" {
        return Err("Only a healthy server deploy can be gone back to".into());
    }
    let t = to.target_id.as_deref().and_then(|t| db::target(e, t)).ok_or("That deploy target was removed")?;
    if t.kind == "coolify" {
        return Err(NO_COOLIFY.into());
    }
    let services = e.store.services(Some(&p.id));
    let s = services.iter().find(|s| s.name == to.service).cloned().ok_or_else(|| format!("no service {} any more", to.service))?;
    let primary = pick_service(&services, None).is_some_and(|x| x.name == s.name);
    let cancel = claim(e, &p)?;
    let id = db::new_id("dep");
    let d = match db::insert(e, &NewDeploy { id: &id, project: &p.id, service: &s.name, target: &t, step: "rollback", who, rollback_of: Some(&to) }) {
        Ok(d) => d,
        Err(x) => {
            release(e, &p.id);
            return Err(x);
        }
    };
    event(e, "deploy.rollback", &p.id, &id, &format!("Go back of {} / {} on {} to {} ({who})", p.name, s.name, t.name, to.version.as_deref().unwrap_or("")));
    let log = Log::new(e, &p.id, &id);
    let run = Run { e: e.clone(), id, p, s, t, log, cancel, health: "/".into(), primary };
    spawn(run, move |r| {
        let ok = go_back(r, &to)?;
        finish(r, if ok { "rolled-back" } else { "failed" }, (!ok).then_some("The rollback failed (see the log)"));
        Ok(())
    });
    Ok(d)
}

/// "Test SSH": this computer's keys reach the machine, and that user can run Docker there.
pub fn test_target(e: &Engine, id: &str) -> Result<(bool, String), String> {
    let t = db::target(e, id).ok_or("no such target")?;
    match t.kind.as_str() {
        "artefact" => return Ok((true, "Builds run on this computer: nothing to reach.".into())),
        "coolify" => return Ok((false, NO_COOLIFY.into())),
        _ => {}
    }
    let host = t.host.clone().ok_or("this target has no host")?;
    let ssh = Ssh::new(&t.ssh_user, &host, t.ssh_port, t.ssh_key.as_deref())?;
    if let Some(k) = &ssh.key
        && !k.is_file()
    {
        return Ok((false, format!("There is no key {} in your .ssh folder.", t.ssh_key.as_deref().unwrap_or(""))));
    }
    let mut c = Command::new(remote::ssh_bin()?);
    c.args(ssh.ssh_args(false, remote::SH));
    let out = Arc::new(Mutex::new(String::new()));
    let o = out.clone();
    let sink: Sink = Arc::new(move |l: &str| {
        let mut g = o.lock().unwrap();
        g.push_str(l);
        g.push('\n');
    });
    let code = remote::stream(c, Some(remote::test_script().into_bytes()), &AtomicBool::new(false), Duration::from_secs(30), sink)?;
    let text = out.lock().unwrap().clone();
    let (ok, msg) = plan::judge_test(code, &text, &t.ssh_user, &host, t.ssh_port);
    Ok((ok, crate::redact::scrub(&msg)))
}

// helpers ---------------------------------------------------------------------------------------------------------

fn git_state(dir: &str) -> (Option<String>, bool) {
    let run = |args: &[&str], secs: u64| {
        let mut c = Command::new("git");
        c.arg("-C").arg(dir).args(crate::ext::git::safe_git_args(Path::new(dir))).args(args);
        crate::supervisor::run_capture(&mut c, Duration::from_secs(secs)).ok()
    };
    let sha = run(&["rev-parse", "HEAD"], 10).filter(|(c, _)| *c == 0).map(|(_, o)| o.trim().to_string()).filter(|s| !s.is_empty());
    if sha.is_none() {
        return (None, true);
    }
    let dirty = run(&["status", "--porcelain"], 20).is_none_or(|(c, o)| c != 0 || !o.trim().is_empty());
    (sha, dirty)
}

fn names_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir).map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
}

fn package_json(dir: &Path) -> serde_json::Value {
    std::fs::read_to_string(dir.join("package.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// The runtime version a repo pins: .nvmrc / .node-version, .python-version, go.mod's `go` line.
fn runtime_version(dir: &Path, root: &Path, stack: &str) -> Option<String> {
    let read = |f: &str| std::fs::read_to_string(dir.join(f)).or_else(|_| std::fs::read_to_string(root.join(f))).ok();
    match stack {
        "node" => read(".nvmrc").or_else(|| read(".node-version")).map(|v| v.trim().to_string()),
        "python" => read(".python-version").map(|v| v.trim().to_string()),
        "go" => read("go.mod").and_then(|t| t.lines().find_map(|l| l.trim().strip_prefix("go ").map(|v| v.trim().to_string()))),
        _ => None,
    }
}

/// The vault's prod values (group layer, then the project's), in memory for this run only.
fn prod_values(e: &Engine, p: &Project) -> Result<BTreeMap<String, String>, String> {
    let mut m = BTreeMap::new();
    if let Some(g) = &crate::ext::envplus::family::key_group(e, p) {
        m.extend(e.vault.values(&format!("group:{g}"), "prod").unwrap_or_default());
    }
    m.extend(e.vault.values(&format!("project:{}", p.id), "prod").map_err(|x| format!("Couldn't read the vault's prod environment: {x}"))?);
    Ok(m)
}

/// Prod databases for the service's connections (canvas edges): one container each for postgres / valkey / mongo /
/// mysql, its password generated once and kept in the vault (prod) with the app's connection string, never shown.
/// A connection whose env name already has a prod value Forge didn't write is the user's own (an RDS, say).
fn databases(r: &Run, repo: &str, values: &mut BTreeMap<String, String>) -> Result<Vec<(plan::ProdDb, String)>, String> {
    let res = r.e.store.resources(Some(&r.p.id));
    let conns: Vec<(String, String)> = r
        .e
        .store
        .edges(Some(&r.p.id))
        .into_iter()
        .filter(|x| x.service_id == r.s.id)
        .filter_map(|x| res.iter().find(|y| y.id == x.resource_id).map(|y| (y.kind.clone(), x.env_name.clone())))
        .collect();
    let owner = format!("project:{}", r.p.id);
    let mut out: Vec<(plan::ProdDb, String)> = vec![];
    let mut missing = vec![];
    for (kind, env) in conns {
        let Some(db) = plan::prod_db(&kind, repo) else {
            if !values.contains_key(&env) {
                missing.push(format!("{env} ({kind})"));
            }
            continue;
        };
        let pw_name = plan::prod_password_name(&kind);
        if values.contains_key(&env) && !values.contains_key(&pw_name) {
            r.line(&format!("{env}: your own {kind} (set in prod), left as is"));
            continue;
        }
        let pw = match values.get(&pw_name) {
            Some(p) => p.clone(),
            None => {
                let p = crate::vault::password(32);
                r.log.hide(&p);
                r.e.vault.set(&owner, "prod", &pw_name, &p)?;
                values.insert(pw_name.clone(), p.clone());
                p
            }
        };
        r.log.hide(&pw);
        let url = db.url(&pw);
        r.log.hide(&url);
        if values.get(&env) != Some(&url) {
            r.e.vault.set(&owner, "prod", &env, &url)?;
            values.insert(env.clone(), url);
        }
        r.line(&format!("{kind}: runs next to the app ({}); {env} written to the vault (prod)", db.name));
        if !out.iter().any(|(d, _)| d.name == db.name) {
            out.push((db, pw));
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "Forge can't run these on a deploy target: set {} in the vault's prod environment (the project's Keys and settings tab, environment prod), then deploy again",
            missing.join(", ")
        ));
    }
    r.log.refresh();
    Ok(out)
}

// SSH machine with Docker -----------------------------------------------------------------------------------------

fn server(r: &Run) -> Result<(), String> {
    let docker = remote::docker_bin()?;
    let ssh = r.ssh()?;
    let dir = r.dir();
    if !dir.is_dir() {
        return Err(format!("{} is not there", dir.display()));
    }
    r.reach(&ssh)?;
    let (sha, dirty) = git_state(&r.p.path);
    let version = plan::image_version(sha.as_deref(), dirty, crate::logs::now_ms());
    let repo = plan::image_repo(&r.p.id, &r.s.name);
    let image = plan::image_ref(r.t.registry.as_deref(), &repo, &version)?;
    let tmp = Tmp::new(&r.id)?;
    let own = dir.join("Dockerfile");
    let names = names_in(&dir);
    let pm = plan::package_manager(&names);
    let (dockerfile, port) = match plan::build_how(&r.t.kind, own.is_file(), r.s.framework.as_deref(), &r.stack()) {
        BuildHow::Dockerfile => {
            r.line("Building with the repo's Dockerfile");
            (own.clone(), plan::dockerfile_port(&std::fs::read_to_string(&own).unwrap_or_default()).or(r.s.port))
        }
        BuildHow::StaticImage(fw) => {
            let f = tmp.write("Dockerfile", &plan::static_dockerfile(&fw, pm, runtime_version(&dir, Path::new(&r.p.path), "node").as_deref()))?;
            r.line(&format!("No Dockerfile: building the {fw} site, served by Caddy (a Dockerfile Forge wrote in a temporary folder)"));
            (f, Some(80))
        }
        BuildHow::Generated(stack) => {
            let start = plan::prod_command(&stack, r.s.framework.as_deref(), &r.s.command, package_json(&dir)["scripts"]["start"].is_string(), pm);
            let v = runtime_version(&dir, Path::new(&r.p.path), &stack);
            let text = plan::app_dockerfile(&plan::AppImage { stack: &stack, version: v.as_deref(), pm, start: &start, port: r.s.port });
            let f = tmp.write("Dockerfile", &text)?;
            r.line(&format!("No Dockerfile: building with one Forge wrote for {stack} in a temporary folder (starts with `{start}`)"));
            (f, r.s.port)
        }
        BuildHow::None(why) | BuildHow::StaticFiles(why) => return Err(format!("Can't build {}: {why}", r.s.name)),
    };
    if dockerfile != own {
        let ignore = std::fs::read_to_string(dir.join(".dockerignore")).ok();
        tmp.write("Dockerfile.dockerignore", &plan::dockerignore(ignore.as_deref()))?;
    }
    let proxy_host = r.proxy_host();
    let url = port.and_then(|_| plan::deploy_url(r.t.url.as_deref(), r.t.host.as_deref(), r.t.http_port, proxy_host.as_deref()));
    db::set_build(&r.e, &r.id, Some(&image), &version, sha.as_deref(), url.as_deref(), port);
    r.line(&format!(
        "Deploying {} / {} to {} as {image}{}",
        r.p.name,
        r.s.name,
        r.t.name,
        if dirty && sha.is_some() { " (uncommitted changes included)" } else { "" }
    ));

    // build
    let mut c = Command::new(&docker);
    c.args(remote::build_args(&image, &dockerfile, &dir, &repo, &r.p.id, &r.t.arch)).current_dir(&dir).env("DOCKER_BUILDKIT", "1").env("BUILDKIT_PROGRESS", "plain");
    if r.run(c, None, BUILD_TIMEOUT)? != 0 {
        return Err("The image build failed (see the log)".into());
    }
    drop(tmp);
    r.advance(Step::Build);

    // push
    match &r.t.registry {
        Some(reg) => {
            r.line(&format!("Pushing {image} to {reg}"));
            let mut c = Command::new(&docker);
            c.args(remote::push_args(&image));
            if r.run(c, None, SHIP_TIMEOUT)? != 0 {
                return Err(format!("docker push failed: is this computer logged in to {reg} (docker login)?"));
            }
        }
        None => {
            r.line(&format!("Copying the image to {} (docker save | ssh docker load)", r.host()));
            let mut a = Command::new(&docker);
            a.args(remote::save_args(&image));
            let mut b = Command::new(remote::ssh_bin()?);
            b.args(ssh.ssh_args(true, remote::LOAD));
            let (ca, cb) = remote::pipe(a, b, &r.cancel, SHIP_TIMEOUT, r.log.sink())?;
            if ca != 0 {
                return Err("docker save failed (see the log)".into());
            }
            if cb == 255 {
                return Err(format!("SSH to {}@{} failed: Test SSH on the Deploy targets page shows why", r.t.ssh_user, r.host()));
            }
            if cb != 0 {
                return Err(format!("docker load failed on {} (see the log)", r.host()));
            }
        }
    }
    r.advance(Step::Push);

    // databases
    let previous = db::healthy_before(&r.e, &r.p.id, &r.s.name, &r.t.id, Some(&version));
    let mut values = prod_values(&r.e, &r.p)?;
    let dbs = databases(r, &repo, &mut values)?;
    if dbs.is_empty() {
        r.line("No databases to run next to it");
    }
    for (db, pw) in &dbs {
        let (body, _) = plan::env_file(&db.env_with(pw));
        if r.remote(&ssh, remote::db_script(db, &repo, &body))? != 0 {
            return Err(format!("The prod {} didn't start on {} (see the log)", db.kind, r.host()));
        }
    }
    r.advance(Step::Databases);

    // deploy
    if !app_up(r, &ssh, &repo, &version, &image, port, &values)? {
        let why = match &previous {
            Some(p) => format!("The new version didn't take over: {} is still serving", p.version.as_deref().unwrap_or("the previous version")),
            None => "The new version didn't start (see the log)".into(),
        };
        finish(r, "failed", Some(&why));
        return Ok(());
    }
    r.advance(Step::Deploy);
    health_step(r, url, previous)
}

/// The new container next to the old one, the switch once it answers (remote::app_script).
#[allow(clippy::too_many_arguments)]
fn app_up(r: &Run, ssh: &Ssh, repo: &str, version: &str, image: &str, port: Option<u16>, values: &BTreeMap<String, String>) -> Result<bool, String> {
    let names = plan::app_env_names(values);
    let pairs: Vec<(String, String)> = names.iter().map(|n| (n.clone(), values[n].clone())).collect();
    let (body, skipped) = plan::env_file(&pairs);
    for n in &skipped {
        r.line(&format!("{n} has a line break: a docker env file can't carry it, left out"));
    }
    r.line(&format!("Env from the vault (prod): {}", if names.is_empty() { "none".to_string() } else { names.join(", ") }));
    let site = plan::site_address(r.proxy_host().as_deref());
    let script = remote::app_script(&AppRun { repo, version, image, port, health: &r.health, site: &site, http_port: r.t.http_port, env_body: &body });
    Ok(r.remote(ssh, script)? == 0)
}

fn health_step(r: &Run, url: Option<String>, previous: Option<Deploy>) -> Result<(), String> {
    let Some(url) = url else {
        r.line("No HTTP port (a worker): it counts as healthy once it runs");
        finish(r, "healthy", None);
        return Ok(());
    };
    let why = match wait_healthy(r, &url) {
        Ok(status) => {
            r.line(&format!("Healthy: it answered HTTP {status}"));
            finish(r, "healthy", None);
            return Ok(());
        }
        Err(w) => w,
    };
    if r.cancel.load(Ordering::Relaxed) {
        return Err("Stopped".into());
    }
    r.line(&format!("Health check failed: {url}: {why}"));
    let (next, _) = plan::next_step(&r.t.kind, Step::Health, false, previous.is_some());
    let Some(prev) = previous.filter(|_| next == Step::Rollback) else {
        finish(r, "failed", Some(&format!("Health check failed ({why}); nothing to go back to")));
        return Ok(());
    };
    r.step(Step::Rollback);
    let ok = go_back(r, &prev).unwrap_or_else(|m| {
        r.line(&format!("Forge: {m}"));
        false
    });
    let v = prev.version.as_deref().unwrap_or("");
    if ok {
        finish(r, "rolled-back", Some(&format!("Health check failed ({why}): went back to {v}")));
    } else {
        finish(r, "failed", Some(&format!("Health check failed ({why}) and going back to {v} failed too")));
    }
    Ok(())
}

fn wait_healthy(r: &Run, url: &str) -> Result<u16, String> {
    let (u, host) = plan::health_request(url, r.t.url.as_deref(), r.t.host.as_deref(), r.t.http_port, &r.health);
    r.line(&format!("Checking {u}{} from this computer", host.as_deref().map(|h| format!(" (Host: {h})")).unwrap_or_default()));
    let mut last = "no answer".to_string();
    for i in 0..HEALTH_TRIES {
        if r.cancel.load(Ordering::Relaxed) {
            return Err("Stopped".into());
        }
        match probe(&u, host.as_deref()) {
            Ok(s) if (200..400).contains(&s) => return Ok(s),
            Ok(s) => last = format!("HTTP {s}"),
            Err(x) => last = x,
        }
        if i + 1 < HEALTH_TRIES {
            std::thread::sleep(Duration::from_secs(3));
        }
    }
    Err(last)
}

/// GET once: plain HTTP by hand (so `Host` can name an app the laptop can't resolve), HTTPS through ureq.
fn probe(url: &str, host_header: Option<&str>) -> Result<u16, String> {
    let t = Duration::from_secs(8);
    if let Some((h, port, path)) = plan::parse_http_url(url) {
        use std::net::ToSocketAddrs;
        let addr = (h.as_str(), port).to_socket_addrs().map_err(|e| format!("{h}: {e}"))?.next().ok_or_else(|| format!("{h}: no address"))?;
        let mut s = std::net::TcpStream::connect_timeout(&addr, t).map_err(|e| e.to_string())?;
        let _ = s.set_read_timeout(Some(t));
        let _ = s.set_write_timeout(Some(t));
        let hh = host_header.map(String::from).unwrap_or_else(|| if port == 80 { h.clone() } else { format!("{h}:{port}") });
        write!(s, "GET {path} HTTP/1.1\r\nHost: {hh}\r\nUser-Agent: forge-deploy\r\nConnection: close\r\n\r\n").map_err(|e| e.to_string())?;
        let mut first = String::new();
        std::io::BufReader::new(s).read_line(&mut first).map_err(|e| e.to_string())?;
        return first.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| "not an HTTP answer".into());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(t)).http_status_as_error(false).max_redirects(0).build().into();
    agent.get(url).header("User-Agent", "forge-deploy").call().map(|r| r.status().as_u16()).map_err(|e| e.to_string())
}

/// Puts an earlier healthy version back: its container (today's prod env), or its static folder.
fn go_back(r: &Run, to: &Deploy) -> Result<bool, String> {
    let version = to.version.clone().ok_or("that deploy has no version")?;
    r.line(&format!("Going back to {version}"));
    let ssh = r.ssh()?;
    let repo = plan::image_repo(&r.p.id, &r.s.name);
    if r.t.kind == "static" {
        let site = plan::site_address(r.proxy_host().as_deref());
        return Ok(r.remote(&ssh, remote::static_switch_script(&repo, &version, &site, r.t.http_port))? == 0);
    }
    let image = to.image.clone().ok_or("that deploy has no image")?;
    let values = prod_values(&r.e, &r.p)?;
    app_up(r, &ssh, &repo, &version, &image, to.port, &values)
}

// static site -----------------------------------------------------------------------------------------------------

/// A plain-HTML folder staged without dot files, node_modules or symlinks.
fn copy_site(src: &Path, dst: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    for e in std::fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
        if m.is_dir() {
            copy_site(&e.path(), &dst.join(&name))?;
        } else if m.is_file() {
            std::fs::copy(e.path(), dst.join(&name)).map_err(|x| x.to_string())?;
        }
    }
    Ok(())
}

fn static_site(r: &Run) -> Result<(), String> {
    let ssh = r.ssh()?;
    let scp = remote::scp_bin()?;
    let dir = r.dir();
    // A folder of plain HTML (no framework detected) is a static site as it is.
    let plain = r.s.framework.as_deref().is_none_or(|f| f.is_empty()) && (dir.join("index.html").is_file() || dir.join("public").join("index.html").is_file());
    let framework = if plain { Some("static") } else { r.s.framework.as_deref() };
    let fw = match plan::build_how("static", false, framework, &r.stack()) {
        BuildHow::StaticFiles(fw) => fw,
        BuildHow::None(why) => return Err(format!("Can't deploy {} here: {why}", r.s.name)),
        _ => return Err("not a static site".into()),
    };
    r.reach(&ssh)?;
    let (sha, dirty) = git_state(&r.p.path);
    let version = plan::image_version(sha.as_deref(), dirty, crate::logs::now_ms());
    let repo = plan::image_repo(&r.p.id, &r.s.name);
    let url = plan::deploy_url(r.t.url.as_deref(), r.t.host.as_deref(), r.t.http_port, r.proxy_host().as_deref());
    db::set_build(&r.e, &r.id, None, &version, sha.as_deref(), url.as_deref(), None);
    r.line(&format!("Deploying {} / {} to {} as files ({version})", r.p.name, r.s.name, r.t.name));
    let tmp = Tmp::new(&r.id)?;
    let (out_rel, script) = plan::static_out(&fw).unwrap_or(("dist", "build"));

    // build
    let out = if fw == "static" {
        let src = if dir.join("public").join("index.html").is_file() { dir.join("public") } else { dir.clone() };
        let staged = tmp.0.join("site");
        copy_site(&src, &staged)?;
        staged
    } else {
        // Only public values: a build bakes what it reads into files anyone can download.
        let public: BTreeMap<String, String> = prod_values(&r.e, &r.p)?.into_iter().filter(|(k, _)| plan::is_public_name(k)).collect();
        if !public.is_empty() {
            r.line(&format!("Public values from the vault (prod) for the build: {}", public.keys().cloned().collect::<Vec<_>>().join(", ")));
        }
        let cmd = if fw == "hugo" {
            "hugo --minify".to_string()
        } else {
            let names = names_in(&dir);
            let pm = plan::package_manager(&names);
            if !dir.join("node_modules").is_dir() {
                let install = plan::local_install_cmd(pm, names.iter().any(|n| n == "package-lock.json"));
                r.line(&format!("$ {install}"));
                let mut c = platform::shell_for(&install, &dir)?;
                c.current_dir(&dir);
                if r.run(c, None, BUILD_TIMEOUT)? != 0 {
                    return Err("Installing the dependencies failed (see the log)".into());
                }
            }
            format!("{} {script}", plan::run_cmd(pm))
        };
        r.line(&format!("$ {cmd}"));
        let mut c = platform::shell_for(&cmd, &dir)?;
        c.current_dir(&dir).envs(&public).env("NODE_ENV", "production");
        if r.run(c, None, BUILD_TIMEOUT)? != 0 {
            return Err("The site build failed (see the log)".into());
        }
        dir.join(out_rel)
    };
    if !out.is_dir() {
        return Err(format!("The build ran, but {out_rel} isn't there"));
    }
    if !out.join("index.html").is_file() {
        r.line(&format!("Note: {out_rel} has no index.html at its top"));
    }
    r.advance(Step::Build);

    // push
    if r.remote(&ssh, remote::static_prepare_script(&repo, &version))? != 0 {
        return Err(format!("Couldn't make the site's folder on {} (see the log)", r.host()));
    }
    let remote_dir = format!("forge/static/{repo}/{version}");
    r.line(&format!("Copying the files to {}:{remote_dir}", r.host()));
    let (parent, name) = (out.parent().unwrap_or(&dir).to_path_buf(), out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
    let mut c = Command::new(scp);
    c.args(ssh.scp_args(&name, &remote_dir)).current_dir(&parent);
    match r.run(c, None, SHIP_TIMEOUT)? {
        0 => {}
        255 => return Err(format!("SSH to {}@{} failed: Test SSH on the Deploy targets page shows why", r.t.ssh_user, r.host())),
        _ => return Err("Copying the files failed (see the log)".into()),
    }
    drop(tmp);
    r.advance(Step::Push);

    // deploy
    let previous = db::healthy_before(&r.e, &r.p.id, &r.s.name, &r.t.id, Some(&version));
    let site = plan::site_address(r.proxy_host().as_deref());
    if r.remote(&ssh, remote::static_switch_script(&repo, &version, &site, r.t.http_port))? != 0 {
        let still = previous.as_ref().and_then(|p| p.version.clone()).map(|v| format!(": {v} is still serving")).unwrap_or_default();
        finish(r, "failed", Some(&format!("Caddy didn't switch to the new files{still}")));
        return Ok(());
    }
    r.advance(Step::Deploy);
    health_step(r, url, previous)
}

// files (artefacts) -----------------------------------------------------------------------------------------------

pub fn artefacts_dir(e: &Engine, project: &str, deploy: &str) -> PathBuf {
    e.data.join("artefacts").join(project).join(deploy)
}

fn safe_name(n: &str) -> String {
    n.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect()
}

fn artefacts(r: &Run, platform_wanted: Option<&str>) -> Result<(), String> {
    let dir = r.dir();
    if !dir.is_dir() {
        return Err(format!("{} is not there", dir.display()));
    }
    let pkg = package_json(&dir);
    let mut deps: Vec<String> = vec![];
    for k in ["dependencies", "devDependencies"] {
        if let Some(o) = pkg[k].as_object() {
            deps.extend(o.keys().cloned());
        }
    }
    let files: Vec<&str> = ["eas.json", "pubspec.yaml", "src-tauri/tauri.conf.json"].into_iter().filter(|f| dir.join(f).is_file()).collect();
    let mobile = deps.iter().any(|d| d == "expo") || files.contains(&"eas.json") || files.contains(&"pubspec.yaml");
    let plat = platform_wanted.unwrap_or(if mobile { "android" } else { platform::OS });
    let plan = plan::artefact_plan(&deps, &files, plat, platform::OS)?;
    let (sha, dirty) = git_state(&r.p.path);
    let version = plan::image_version(sha.as_deref(), dirty, crate::logs::now_ms());
    db::set_build(&r.e, &r.id, None, &version, sha.as_deref(), None, None);
    if let Some(n) = plan.note {
        r.line(n);
    }
    r.line(&format!("$ {} (in {})", plan.command, r.s.cwd));
    let mut c = platform::shell_for(&plan.command, &dir)?;
    c.current_dir(&dir);
    if r.run(c, None, ARTEFACT_TIMEOUT)? != 0 {
        return Err(format!("The {} build failed (see the log)", plan.tool));
    }
    r.advance(Step::Build);
    let dest = artefacts_dir(&r.e, &r.p.id, &r.id);
    std::fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    let base = dir.canonicalize().map_err(|e| e.to_string())?;
    let mut found: Vec<serde_json::Value> = vec![];
    for pattern in &plan.outputs {
        let (folder, glob) = pattern.rsplit_once('/').unwrap_or((".", pattern));
        // Only under the build's folder, never through a symlink (a build could point one at the user's keys).
        let Ok(folder) = dir.join(folder).canonicalize() else { continue };
        if !folder.starts_with(&base) {
            continue;
        }
        for e in std::fs::read_dir(&folder).map_err(|e| e.to_string())?.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !plan::glob_match(glob, &name) {
                continue;
            }
            let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
            if m.is_file() {
                let to = safe_name(&name);
                std::fs::copy(e.path(), dest.join(&to)).map_err(|x| x.to_string())?;
                found.push(json!({"name": to, "bytes": m.len()}));
            } else if m.is_dir() {
                let to = format!("{}.tar.gz", safe_name(&name));
                let mut t = Command::new("tar");
                t.arg("-czf").arg(dest.join(&to)).arg("-C").arg(e.path()).arg(".");
                match crate::supervisor::run_capture(&mut t, Duration::from_secs(600)) {
                    Ok((0, _)) => found.push(json!({"name": to, "bytes": std::fs::metadata(dest.join(&to)).map(|m| m.len()).unwrap_or(0)})),
                    _ => r.line(&format!("Couldn't pack {name} (tar)")),
                }
            }
        }
    }
    if found.is_empty() {
        return Err(format!("The build ran, but nothing was found in {}", plan.outputs.join(", ")));
    }
    let names: Vec<String> = found.iter().filter_map(|f| f["name"].as_str().map(String::from)).collect();
    db::set_artefacts(&r.e, &r.id, &json!(found));
    r.line(&format!("Kept for download: {}", names.join(", ")));
    finish(r, "healthy", None);
    Ok(())
}

/// A built file: only plain names, only under Forge's artefacts folder.
pub fn artefact_path(e: &Engine, project: &str, deploy: &str, name: &str) -> Option<PathBuf> {
    if ![project, deploy, name].iter().all(|x| plan::is_plain_name(x)) {
        return None;
    }
    let p = artefacts_dir(e, project, deploy).join(name);
    p.is_file().then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_programs_output_stays_out_of_the_project_log_but_in_the_deploys_own_log() {
        let (e, tmp, pid) = crate::ext::devtools::tests::engine();
        let log = Log::new(&e, &pid, "d1");
        log.line("[forge] building");
        log.sink()("npm ERR! the new code printed canary-line");
        let project_lines: Vec<String> = e.logs.tail(&pid, Some("deploy"), 50).into_iter().map(|l| l.text).collect();
        assert!(project_lines.iter().any(|l| l.contains("building")), "{project_lines:?}");
        assert!(!project_lines.iter().any(|l| l.contains("canary-line")), "{project_lines:?}");
        let d = Deploy { id: "d1".into(), project_id: pid.clone(), ..sample() };
        assert!(read_log(&e, &d, 10).iter().any(|l| l.contains("canary-line")), "the person sees all of it");
        assert!(!read_log_own(&e, &d, 10).iter().any(|l| l.contains("canary-line")));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn an_agent_sees_only_forges_words_about_a_failure() {
        let d = Deploy { status: "failed".into(), step: "build".into(), error: Some("npm ERR! canary-line".into()), ..sample() };
        let t = agent_error(&d).unwrap();
        assert!(t.contains("build") && !t.contains("canary"));
        assert!(agent_error(&Deploy { error: None, ..d }).is_none());
    }

    fn sample() -> Deploy {
        Deploy { id: String::new(), project_id: String::new(), service: "api".into(), target_id: None, target_name: "t".into(), kind: "server".into(), status: "running".into(), step: "build".into(), image: None, version: None, sha: None, url: None, port: None, who: "x".into(), error: None, rollback_of: None, artefacts: json!([]), started_at: 0, finished_at: None, duration_ms: None }
    }
}
