//! Runs Docker Compose: finds it, runs every call with a timeout, and refuses any project name that doesn't start
//! with the prefix it was made with.

use crate::lint::{errors_text, lint};
use crate::recipe::{recipe, var_name};
use crate::values::{fill, gives, sqlite_path};
use crate::{Error, ErrorKind, Keep, ResourceSpec, Target};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How Compose is called on this computer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Engine {
    /// `docker`, `docker.exe`, `docker-compose`, `podman`.
    pub program: String,
    /// Arguments before Compose's own (`["compose"]`, or none for `docker-compose`).
    pub base: Vec<String>,
    /// The program that answers `info` and `volume` (the daemon CLI).
    pub cli: String,
    /// A Windows program called from WSL: paths go through `wslpath -w` and variables through `WSLENV`.
    pub windows_from_wsl: bool,
}

/// Output of one call.
#[derive(Debug, Clone)]
pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs a program with a timeout; the child is killed when it runs over. `env` is added to the inherited
/// environment (values never go on the command line).
pub fn run_with_timeout(program: &str, args: &[String], env: &[(String, String)], dir: Option<&Path>, timeout: Duration) -> Result<Output, Error> {
    let mut c = Command::new(program);
    c.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    for (k, v) in env {
        c.env(k, v);
    }
    if let Some(d) = dir {
        c.current_dir(d);
    }
    let mut child = c.spawn().map_err(|e| {
        // A PATH folder that can't be read makes a missing program look like PermissionDenied.
        if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied) {
            Error::new(ErrorKind::NotInstalled, format!("{program} isn't installed (or can't be run)."))
        } else {
            Error::failed(format!("Couldn't start {program}: {e}"))
        }
    })?;
    let mut so = child.stdout.take().expect("piped");
    let mut se = child.stderr.take().expect("piped");
    let t1 = std::thread::spawn(move || {
        let mut s = Vec::new();
        so.read_to_end(&mut s).ok();
        s
    });
    let t2 = std::thread::spawn(move || {
        let mut s = Vec::new();
        se.read_to_end(&mut s).ok();
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if start.elapsed() >= timeout => {
                child.kill().ok();
                child.wait().ok();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(Error::failed(format!("Lost track of {program}: {e}"))),
        }
    };
    let stdout = String::from_utf8_lossy(&t1.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&t2.join().unwrap_or_default()).into_owned();
    match status {
        None => Err(Error::new(ErrorKind::Timeout, format!("{program} {} took longer than {} s and was stopped.", args.iter().take(3).cloned().collect::<Vec<_>>().join(" "), timeout.as_secs()))),
        Some(s) => Ok(Output { ok: s.success(), stdout, stderr }),
    }
}

fn is_wsl() -> bool {
    cfg!(target_os = "linux") && std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|s| s.to_ascii_lowercase().contains("microsoft"))
}

fn probe(program: &str, args: &[&str]) -> bool {
    let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    run_with_timeout(program, &a, &[], None, Duration::from_secs(10)).is_ok_and(|o| o.ok)
}

/// The sentence for a daemon that doesn't answer.
pub const NOT_RUNNING: &str = "Docker isn't running: start Docker Desktop (or the Docker service) and try again.";

impl Engine {
    /// Finds Compose: `FORGE_DOCKER` (a path to docker or podman) first, then `docker compose`, Windows
    /// `docker.exe` (from WSL), the old `docker-compose`, and Podman's `podman compose`.
    pub fn detect() -> Result<Engine, Error> {
        let mut candidates: Vec<String> = vec![];
        if let Ok(p) = std::env::var("FORGE_DOCKER")
            && !p.is_empty()
        {
            candidates.push(p);
        }
        candidates.push(if cfg!(windows) { "docker.exe".into() } else { "docker".into() });
        if is_wsl() {
            candidates.push("docker.exe".into());
        }
        for c in &candidates {
            let podman = Path::new(c).file_name().is_some_and(|f| f.to_string_lossy().starts_with("podman"));
            if probe(c, &["compose", "version"]) {
                let win = is_wsl() && c.ends_with(".exe");
                return Ok(Engine { program: c.clone(), base: vec!["compose".into()], cli: c.clone(), windows_from_wsl: win });
            }
            if podman {
                continue;
            }
        }
        if probe("docker-compose", &["version"]) {
            return Ok(Engine { program: "docker-compose".into(), base: vec![], cli: "docker".into(), windows_from_wsl: false });
        }
        if probe("podman", &["compose", "version"]) {
            return Ok(Engine { program: "podman".into(), base: vec!["compose".into()], cli: "podman".into(), windows_from_wsl: false });
        }
        if candidates.iter().any(|c| probe(c, &["--version"])) || probe("podman", &["--version"]) {
            return Err(Error::new(ErrorKind::NotInstalled, "Docker is installed but without Compose: update Docker Desktop, or install the Compose plugin.".into()));
        }
        Err(Error::new(ErrorKind::NotInstalled, "Docker isn't installed: install Docker Desktop (or Docker Engine), then try again.".into()))
    }

    /// One sentence when the daemon doesn't answer.
    pub fn check_running(&self) -> Result<(), Error> {
        let o = run_with_timeout(&self.cli, &["info".into(), "--format".into(), "{{.ServerVersion}}".into()], &[], None, Duration::from_secs(15))
            .map_err(|e| if e.kind == ErrorKind::Timeout { Error::new(ErrorKind::NotRunning, NOT_RUNNING.into()) } else { e })?;
        if o.ok && !o.stdout.trim().is_empty() { Ok(()) } else { Err(Error::new(ErrorKind::NotRunning, NOT_RUNNING.into())) }
    }

    fn path_arg(&self, p: &Path) -> String {
        if self.windows_from_wsl
            && let Ok(o) = run_with_timeout("wslpath", &["-w".into(), p.to_string_lossy().into_owned()], &[], None, Duration::from_secs(5))
            && o.ok
        {
            return o.stdout.trim().to_string();
        }
        p.to_string_lossy().into_owned()
    }

    /// Adds `WSLENV` so a Windows program sees the variables.
    fn env_for(&self, env: &[(String, String)]) -> Vec<(String, String)> {
        let mut e = env.to_vec();
        if self.windows_from_wsl && !env.is_empty() {
            let mut w: Vec<String> = std::env::var("WSLENV").ok().filter(|s| !s.is_empty()).into_iter().collect();
            w.extend(env.iter().map(|(k, _)| k.clone()));
            e.push(("WSLENV".into(), w.join(":")));
        }
        e
    }
}

/// One published port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    pub host_ip: String,
    pub host_port: u16,
    pub container_port: u16,
}

/// One service's container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceStatus {
    pub service: String,
    /// The `forge.resource` label (none on your own services).
    pub resource: Option<String>,
    pub container: String,
    /// `running`, `exited`, `created`, `paused`, `restarting`, `dead`.
    pub state: String,
    /// `healthy`, `unhealthy`, `starting`, or "" when it has no "Is it up?" check.
    pub health: String,
    pub ports: Vec<Published>,
}

impl ServiceStatus {
    pub fn ready(&self) -> bool {
        self.state == "running" && (self.health.is_empty() || self.health == "healthy")
    }
}

/// One named volume and its size on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeUsage {
    pub name: String,
    pub resource: Option<String>,
    /// Bytes, when Docker reported a size.
    pub bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub project: String,
    pub services: Vec<ServiceStatus>,
    pub volumes: Vec<VolumeUsage>,
}

/// What `up` returns.
#[derive(Debug, Clone)]
pub struct UpReport {
    pub status: Status,
    /// Resource name -> the values it gives (`DATABASE_URL` -> ...).
    pub values: BTreeMap<String, BTreeMap<String, String>>,
    /// Lint warnings (open ports, fixed names), as "file line N: message".
    pub warnings: Vec<String>,
}

/// Timeouts for each kind of call.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    /// `up`, including image downloads.
    pub up: Duration,
    /// Waiting for every "Is it up?" check after `up`.
    pub ready: Duration,
    /// stop, down, wipe.
    pub down: Duration,
    /// ps, logs, port, exec.
    pub query: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts { up: Duration::from_secs(900), ready: Duration::from_secs(180), down: Duration::from_secs(120), query: Duration::from_secs(30) }
    }
}

/// Compose for one project folder.
#[derive(Debug, Clone)]
pub struct Compose {
    pub engine: Engine,
    /// Every Compose project name starts with `<prefix>-`. Forge uses `forge`; tests use `forgetest-compose`.
    pub prefix: String,
    /// The project root (Compose's project directory: relative paths in adopted files resolve from here).
    pub root: PathBuf,
    /// Compose files, `.forge/compose.yaml` first, then adopted files like `docker-compose.yml`.
    pub files: Vec<PathBuf>,
    pub timeouts: Timeouts,
}

/// `<prefix>-<project>-<env>[-<instance>]`, all parts slugs.
pub fn project_name(prefix: &str, target: &Target) -> Result<String, Error> {
    crate::recipe::check_slug("prefix", prefix)?;
    crate::recipe::check_slug("project", &target.project)?;
    crate::recipe::check_slug("environment", &target.env)?;
    let mut n = format!("{prefix}-{}-{}", target.project, target.env);
    if let Some(i) = &target.instance {
        crate::recipe::check_slug("copy", i)?;
        n.push('-');
        n.push_str(i);
    }
    Ok(n)
}

/// Hides every value longer than 3 characters from text that leaves the crate.
pub fn scrub(text: &str, values: &BTreeMap<String, String>) -> String {
    let mut t = text.to_string();
    let mut v: Vec<&String> = values.values().filter(|v| v.len() > 3).collect();
    v.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for s in v {
        t = t.replace(s.as_str(), "[hidden]");
    }
    t
}

/// Docker's sizes (`"40.2MB"`, `"0B"`, `"1.5GiB"`) in bytes.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let i = s.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let n: f64 = s[..i].parse().ok()?;
    let mult: f64 = match s[i..].trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1048576.0,
        "gib" => 1073741824.0,
        "tib" => 1099511627776.0,
        _ => return None,
    };
    Some((n * mult).round() as u64)
}

fn labels_of(s: &str) -> BTreeMap<String, String> {
    s.split(',').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

/// Parses `docker compose ps --format json` (one object per line, or one array on older Compose).
pub fn parse_ps(out: &str) -> Vec<ServiceStatus> {
    let mut items: Vec<serde_json::Value> = vec![];
    let t = out.trim();
    if t.starts_with('[') {
        if let Ok(serde_json::Value::Array(a)) = serde_json::from_str(t) {
            items = a;
        }
    } else {
        items = t.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    }
    items
        .iter()
        .map(|v| {
            let s = |k: &str| v[k].as_str().unwrap_or_default().to_string();
            let mut ports: Vec<Published> = v["Publishers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|p| {
                    let host_port = p["PublishedPort"].as_u64().filter(|n| *n > 0)? as u16;
                    Some(Published { host_ip: p["URL"].as_str().unwrap_or_default().to_string(), host_port, container_port: p["TargetPort"].as_u64()? as u16 })
                })
                .collect();
            ports.sort_by_key(|p| (p.container_port, p.host_ip.contains(':')));
            ports.dedup_by_key(|p| p.container_port);
            let labels = labels_of(&s("Labels"));
            ServiceStatus {
                service: s("Service"),
                resource: labels.get("forge.resource").filter(|r| !r.is_empty()).cloned(),
                container: s("Name"),
                state: s("State").to_ascii_lowercase(),
                health: s("Health").to_ascii_lowercase(),
                ports,
            }
        })
        .collect()
}

/// A free TCP port on 127.0.0.1 (for kafka, which must know its own).
fn free_port() -> Result<u16, Error> {
    std::net::TcpListener::bind("127.0.0.1:0").and_then(|l| l.local_addr()).map(|a| a.port()).map_err(|e| Error::failed(format!("Couldn't find a free port: {e}")))
}

/// A bucket name from the list: `$NAME` / `${NAME}` takes it from the values.
fn bucket_name(b: &str, values: &BTreeMap<String, String>) -> Result<String, Error> {
    let name = if let Some(v) = b.strip_prefix("${").and_then(|r| r.strip_suffix('}')).or_else(|| b.strip_prefix('$')) {
        values.get(v).cloned().or_else(|| std::env::var(v).ok()).ok_or_else(|| Error::refused(format!("The bucket setting {v} has no value: set it in keys and settings.")))?
    } else {
        b.to_string()
    };
    let ok = (3..=63).contains(&name.len()) && name.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'.' || c == b'-');
    // A name read from a setting is never echoed: it could be any key's value.
    if ok { Ok(name) } else { Err(Error::refused(format!("`{b}` isn't a valid bucket name: 3 to 63 lower-case letters, digits, dots and dashes."))) }
}

/// A Compose service name before it goes on a command line: letters, digits, `.`, `_`, `-`, starting with a
/// letter or digit (so it can never be read as an option).
fn check_service(s: &str) -> Result<(), Error> {
    let ok = (1..=63).contains(&s.len()) && s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok { Ok(()) } else { Err(Error::refused(format!("`{s}` isn't a Compose service name Forge can use: letters, digits, dots, dashes and underscores."))) }
}

/// Every service name and every sqlite resource name (it becomes a file path) of a resource list.
fn check_resources(resources: &[ResourceSpec]) -> Result<(), Error> {
    for r in resources {
        if let Some(s) = r.service_name() {
            check_service(&s)?;
        }
        if r.recipe.as_ref().and_then(|(k, _)| recipe(k)).is_some_and(|rc| rc.port == 0) {
            crate::recipe::check_slug("resource", &r.name)?;
        }
    }
    Ok(())
}

/// Trailing separators off, and case folded for Windows paths, so two spellings of one folder compare equal.
fn same_dir(a: &str, b: &str, windows: bool) -> bool {
    let (a, b) = (a.trim_end_matches(['/', '\\']), b.trim_end_matches(['/', '\\']));
    if windows { a.eq_ignore_ascii_case(b) } else { a == b }
}

/// `docker ps` lines `forge.project|forge.env|forge.instance|working_dir` of a Compose project: the first one that
/// isn't this target's, as a refusal. Containers with Forge's labels must carry this target's; containers without
/// them (your own services, or a Compose project Forge didn't make) must have been started from `root`.
fn owner_conflict(name: &str, out: &str, target: &Target, root: &str, windows: bool) -> Option<Error> {
    for l in out.lines().filter(|l| !l.trim().is_empty()) {
        let p: Vec<&str> = l.splitn(4, '|').collect();
        let (proj, env, inst, dir) = (p[0], p.get(1).copied().unwrap_or(""), p.get(2).copied().unwrap_or(""), p.get(3).copied().unwrap_or("").trim());
        if !proj.is_empty() {
            if proj != target.project || env != target.env || inst != target.instance.as_deref().unwrap_or("") {
                return Some(Error::refused(format!("The containers of {name} belong to project {proj} ({env}), not to this one. Forge left them alone.")));
            }
        } else if !dir.is_empty() && !same_dir(dir, root, windows) {
            return Some(Error::refused(format!("The Compose project {name} was started from {dir}, not from this project's folder. Forge left it alone.")));
        }
    }
    None
}

impl Compose {
    /// Finds Compose and checks the daemon answers.
    pub fn new(prefix: &str, root: &Path, files: Vec<PathBuf>) -> Result<Compose, Error> {
        crate::recipe::check_slug("prefix", prefix)?;
        let engine = Engine::detect()?;
        engine.check_running()?;
        Ok(Compose { engine, prefix: prefix.to_string(), root: root.to_path_buf(), files, timeouts: Timeouts::default() })
    }

    /// The Compose project name for a target; refuses one outside this prefix.
    pub fn name(&self, target: &Target) -> Result<String, Error> {
        let n = project_name(&self.prefix, target)?;
        self.guard(&n)?;
        Ok(n)
    }

    fn guard(&self, name: &str) -> Result<(), Error> {
        if name.starts_with(&format!("{}-", self.prefix)) {
            Ok(())
        } else {
            Err(Error::refused(format!("Forge won't touch the Compose project {name}: it isn't one of Forge's ({}-…).", self.prefix)))
        }
    }

    fn base_args(&self, name: &str) -> Vec<String> {
        let mut a = self.engine.base.clone();
        a.extend(["-p".into(), name.to_string(), "--project-directory".into(), self.engine.path_arg(&self.root)]);
        for f in self.files.iter().filter(|f| f.exists()) {
            a.push("-f".into());
            a.push(self.engine.path_arg(f));
        }
        a
    }

    fn compose(&self, name: &str, args: &[&str], env: &[(String, String)], timeout: Duration) -> Result<Output, Error> {
        self.guard(name)?;
        let mut a = self.base_args(name);
        a.extend(args.iter().map(|s| s.to_string()));
        run_with_timeout(&self.engine.program, &a, &self.engine.env_for(env), Some(&self.root), timeout)
    }

    fn env(&self, target: &Target, values: &BTreeMap<String, String>) -> Vec<(String, String)> {
        let mut e: Vec<(String, String)> = values.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        e.push(("FORGE_PROJECT".into(), target.project.clone()));
        e.push(("FORGE_ENV".into(), target.env.clone()));
        e.push(("FORGE_INSTANCE".into(), target.instance.clone().unwrap_or_default()));
        e
    }

    fn fail(&self, what: &str, o: &Output, values: &BTreeMap<String, String>) -> Error {
        let msg = o.stderr.lines().filter(|l| !l.contains("variable is not set")).collect::<Vec<_>>().join("\n");
        let msg = scrub(msg.trim(), values);
        if msg.contains("Cannot connect to the Docker daemon") || msg.contains("docker daemon is not running") || msg.contains("error during connect") {
            return Error::new(ErrorKind::NotRunning, NOT_RUNNING.into());
        }
        Error::failed(format!("{what} failed: {msg}"))
    }

    /// Lints every Compose file; errors refuse, warnings come back as text.
    pub fn lint_files(&self) -> Result<Vec<String>, Error> {
        let mut warnings = vec![];
        for f in self.files.iter().filter(|f| f.exists()) {
            let text = std::fs::read_to_string(f).map_err(|e| Error::failed(format!("Couldn't read {}: {e}", f.display())))?;
            let found = lint(&text);
            let shown = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if let Some(e) = errors_text(&shown, &found) {
                return Err(Error::refused(e));
            }
            warnings.extend(found.iter().map(|w| format!("{shown} line {}: {}", w.line, w.message)));
        }
        Ok(warnings)
    }

    /// Starts the resources (all services when `resources` is empty), waits for each "Is it up?" check, creates
    /// S3 buckets and returns what each resource gives. `values` holds `FORGE_<RESOURCE>_PASSWORD` (required, see
    /// [`crate::required_values`]) and optionally `FORGE_<RESOURCE>_PORT` (a fixed host port; otherwise Docker
    /// picks one) plus anything adopted files reference. Values reach Compose through its environment only.
    pub fn up(&self, target: &Target, resources: &[ResourceSpec], values: &BTreeMap<String, String>) -> Result<UpReport, Error> {
        let name = self.name(target)?;
        check_resources(resources)?;
        // `up --remove-orphans` removes containers too: same ownership check as stop, down and wipe.
        self.check_owner(&name, target)?;
        let warnings = self.lint_files()?;
        let mut values = values.clone();
        for v in crate::required_values(resources) {
            if values.get(&v).is_none_or(|x| x.is_empty()) {
                return Err(Error::refused(format!("{v} has no value: Forge makes one when the environment is created.")));
            }
        }
        for r in resources {
            if let Some(rc) = r.recipe.as_ref().and_then(|(k, _)| recipe(k)) {
                if rc.needs_host_port && !values.contains_key(&var_name(&r.name, "PORT")) {
                    values.insert(var_name(&r.name, "PORT"), free_port()?.to_string());
                }
                if rc.port == 0 {
                    let p = sqlite_path(&self.root, target, &r.name);
                    if let Some(d) = p.parent() {
                        std::fs::create_dir_all(d).map_err(|e| Error::failed(format!("Couldn't create {}: {e}", d.display())))?;
                    }
                }
            }
        }
        let services: Vec<String> = resources.iter().filter_map(|r| r.service_name()).collect();
        let env = self.env(target, &values);
        if resources.is_empty() || !services.is_empty() {
            let mut args = vec!["up", "-d", "--remove-orphans"];
            args.extend(services.iter().map(String::as_str));
            let o = self.compose(&name, &args, &env, self.timeouts.up)?;
            if !o.ok {
                return Err(self.fail("Starting the containers", &o, &values));
            }
            self.wait_ready(&name, &services, &env, &values)?;
        }
        let status = self.status(&name, &env)?;
        for r in resources {
            if r.recipe.as_ref().is_some_and(|(k, _)| k == "s3") && !r.buckets.is_empty() {
                self.make_buckets(&name, r, &env, &values)?;
            }
        }
        let mut out = BTreeMap::new();
        for r in resources {
            let st = r.service_name().and_then(|s| status.services.iter().find(|x| x.service == s));
            let f = fill(target, &self.root, r, st, &values)?;
            out.insert(r.name.clone(), gives(r, &f)?);
        }
        Ok(UpReport { status, values: out, warnings })
    }

    fn wait_ready(&self, name: &str, services: &[String], env: &[(String, String)], values: &BTreeMap<String, String>) -> Result<(), Error> {
        let start = Instant::now();
        loop {
            let st = self.services(name, env)?;
            let wanted: Vec<&ServiceStatus> = st.iter().filter(|s| services.is_empty() || services.contains(&s.service)).collect();
            if let Some(bad) = wanted.iter().find(|s| matches!(s.state.as_str(), "exited" | "dead") || s.health == "unhealthy") {
                let logs = self.compose(name, &["logs", "--no-color", "--tail", "20", &bad.service], env, self.timeouts.query).map(|o| o.stdout + &o.stderr).unwrap_or_default();
                return Err(Error::failed(format!("{} stopped while starting ({}{}). Last lines of its log:\n{}", bad.service, bad.state, if bad.health.is_empty() { String::new() } else { format!(", {}", bad.health) }, scrub(logs.trim(), values))));
            }
            let all_there = services.iter().all(|s| wanted.iter().any(|w| &w.service == s));
            if all_there && !wanted.is_empty() && wanted.iter().all(|s| s.ready()) {
                return Ok(());
            }
            if start.elapsed() >= self.timeouts.ready {
                let waiting: Vec<String> = wanted.iter().filter(|s| !s.ready()).map(|s| s.service.clone()).collect();
                return Err(Error::new(ErrorKind::Timeout, format!("{} didn't answer its \"Is it up?\" check in {} s. Look at its log.", waiting.join(", "), self.timeouts.ready.as_secs())));
            }
            std::thread::sleep(Duration::from_millis(700));
        }
    }

    fn make_buckets(&self, name: &str, r: &ResourceSpec, env: &[(String, String)], values: &BTreeMap<String, String>) -> Result<(), Error> {
        let svc = r.service_name().unwrap_or_default();
        check_service(&svc)?;
        for b in &r.buckets {
            let bucket = bucket_name(b, values)?;
            let o = self.compose(name, &["exec", "-T", &svc, "awslocal", "s3api", "create-bucket", "--bucket", &bucket], env, self.timeouts.query)?;
            if !o.ok && !(o.stderr.contains("BucketAlreadyOwnedByYou") || o.stderr.contains("BucketAlreadyExists")) {
                return Err(self.fail(&format!("Making the bucket {b}"), &o, values));
            }
        }
        Ok(())
    }

    fn services(&self, name: &str, env: &[(String, String)]) -> Result<Vec<ServiceStatus>, Error> {
        let o = self.compose(name, &["ps", "-a", "--format", "json"], env, self.timeouts.query)?;
        if !o.ok {
            return Err(self.fail("Reading the containers", &o, &BTreeMap::new()));
        }
        Ok(parse_ps(&o.stdout))
    }

    /// Named volumes of the project (by Compose's label, and only names under `<project>_`).
    fn volumes(&self, name: &str) -> Result<Vec<String>, Error> {
        self.guard(name)?;
        let o = run_with_timeout(
            &self.engine.cli,
            &["volume".into(), "ls".into(), "-q".into(), "--filter".into(), format!("label=com.docker.compose.project={name}")],
            &[],
            None,
            self.timeouts.query,
        )?;
        Ok(o.stdout.lines().map(str::trim).filter(|v| v.starts_with(&format!("{name}_"))).map(str::to_string).collect())
    }

    fn status(&self, name: &str, env: &[(String, String)]) -> Result<Status, Error> {
        let services = self.services(name, env)?;
        let vols = self.volumes(name)?;
        let sizes = self.volume_sizes().unwrap_or_default();
        let volumes = vols
            .into_iter()
            .map(|v| {
                let short = v.strip_prefix(&format!("{name}_")).unwrap_or(&v).to_string();
                VolumeUsage { resource: short.strip_suffix("-data").map(str::to_string), bytes: sizes.get(&v).copied(), name: v }
            })
            .collect();
        Ok(Status { project: name.to_string(), services, volumes })
    }

    /// Every volume's size from `docker system df -v` (slow on big disks: it has its own timeout).
    fn volume_sizes(&self) -> Result<BTreeMap<String, u64>, Error> {
        let o = run_with_timeout(&self.engine.cli, &["system".into(), "df".into(), "-v".into(), "--format".into(), "json".into()], &[], None, self.timeouts.query)?;
        let v: serde_json::Value = serde_json::from_str(o.stdout.trim()).map_err(|e| Error::failed(format!("Unexpected answer from docker system df: {e}")))?;
        Ok(v["Volumes"].as_array().into_iter().flatten().filter_map(|x| Some((x["Name"].as_str()?.to_string(), parse_size(x["Size"].as_str()?)?))).collect())
    }

    /// State, health, published ports and per-volume size.
    pub fn ps(&self, target: &Target) -> Result<Status, Error> {
        let name = self.name(target)?;
        self.status(&name, &self.env(target, &BTreeMap::new()))
    }

    /// What each resource gives, from the running containers (after an engine restart, say).
    pub fn connections(&self, target: &Target, resources: &[ResourceSpec], values: &BTreeMap<String, String>) -> Result<BTreeMap<String, BTreeMap<String, String>>, Error> {
        let name = self.name(target)?;
        let st = self.services(&name, &self.env(target, values))?;
        resources
            .iter()
            .map(|r| {
                let s = r.service_name().and_then(|n| st.iter().find(|x| x.service == n));
                Ok((r.name.clone(), gives(r, &fill(target, &self.root, r, s, values)?)?))
            })
            .collect()
    }

    /// Before removing anything: every container that carries Forge's labels must belong to this target (two
    /// targets can map to one name, like project `a-b` env `c` and project `a` env `b-c`).
    fn check_owner(&self, name: &str, target: &Target) -> Result<(), Error> {
        self.guard(name)?;
        let o = run_with_timeout(
            &self.engine.cli,
            &[
                "ps".into(),
                "-a".into(),
                "--filter".into(),
                format!("label=com.docker.compose.project={name}"),
                "--format".into(),
                "{{.Label \"forge.project\"}}|{{.Label \"forge.env\"}}|{{.Label \"forge.instance\"}}|{{.Label \"com.docker.compose.project.working_dir\"}}".into(),
            ],
            &[],
            None,
            self.timeouts.query,
        )?;
        // Not knowing who owns the containers is a no, never a yes.
        if !o.ok {
            return Err(Error::refused(format!("Forge couldn't check who owns {name} ({}), so it left it alone. Try again.", o.stderr.trim())));
        }
        match owner_conflict(name, &o.stdout, target, &self.engine.path_arg(&self.root), self.engine.windows_from_wsl) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Removes the session resources' containers and volumes (`keep = "session"`) and their sqlite files.
    fn drop_session(&self, name: &str, target: &Target, resources: &[ResourceSpec], env: &[(String, String)]) -> Result<(), Error> {
        let session: Vec<&ResourceSpec> = resources.iter().filter(|r| r.keep == Keep::Session).collect();
        let services: Vec<String> = session.iter().filter_map(|r| r.service_name()).collect();
        if !services.is_empty() {
            let mut a = vec!["rm", "-s", "-f", "-v"];
            a.extend(services.iter().map(String::as_str));
            let o = self.compose(name, &a, env, self.timeouts.down)?;
            if !o.ok {
                return Err(self.fail("Removing the session data", &o, &BTreeMap::new()));
            }
        }
        let vols = self.volumes(name)?;
        for r in &session {
            if r.recipe.as_ref().and_then(|(k, _)| recipe(k)).is_some_and(|rc| rc.port == 0) {
                std::fs::remove_file(sqlite_path(&self.root, target, &r.name)).ok();
                continue;
            }
            let v = format!("{name}_{}-data", r.name);
            if vols.contains(&v) {
                self.remove_volume(name, &v)?;
            }
        }
        Ok(())
    }

    fn remove_volume(&self, name: &str, v: &str) -> Result<(), Error> {
        self.guard(name)?;
        if !v.starts_with(&format!("{name}_")) {
            return Err(Error::refused(format!("Forge won't remove the volume {v}: it isn't part of {name}.")));
        }
        let o = run_with_timeout(&self.engine.cli, &["volume".into(), "rm".into(), "-f".into(), v.to_string()], &[], None, self.timeouts.down)?;
        if o.ok { Ok(()) } else { Err(Error::failed(format!("Couldn't remove the volume {v}: {}", o.stderr.trim()))) }
    }

    /// Stops the containers and keeps their data; session resources lose theirs.
    pub fn stop(&self, target: &Target, resources: &[ResourceSpec]) -> Result<(), Error> {
        let name = self.name(target)?;
        check_resources(resources)?;
        self.check_owner(&name, target)?;
        let env = self.env(target, &BTreeMap::new());
        let o = self.compose(&name, &["stop", "-t", "10"], &env, self.timeouts.down)?;
        if !o.ok {
            return Err(self.fail("Stopping the containers", &o, &BTreeMap::new()));
        }
        self.drop_session(&name, target, resources, &env)
    }

    /// Removes containers and network; keeps volumes except the session resources'.
    pub fn down(&self, target: &Target, resources: &[ResourceSpec]) -> Result<(), Error> {
        let name = self.name(target)?;
        check_resources(resources)?;
        self.check_owner(&name, target)?;
        let env = self.env(target, &BTreeMap::new());
        let o = self.compose(&name, &["down", "--remove-orphans", "-t", "10"], &env, self.timeouts.down)?;
        if !o.ok {
            return Err(self.fail("Removing the containers", &o, &BTreeMap::new()));
        }
        self.drop_session(&name, target, resources, &env)
    }

    /// Down plus every volume and sqlite file: the environment leaves nothing behind. `resources` names the
    /// sqlite files to delete (containers and volumes are found by the project's name).
    pub fn wipe(&self, target: &Target, resources: &[ResourceSpec]) -> Result<(), Error> {
        let name = self.name(target)?;
        check_resources(resources)?;
        self.check_owner(&name, target)?;
        let env = self.env(target, &BTreeMap::new());
        let o = self.compose(&name, &["down", "--remove-orphans", "--volumes", "-t", "10"], &env, self.timeouts.down)?;
        if !o.ok {
            return Err(self.fail("Wiping the environment", &o, &BTreeMap::new()));
        }
        // Volumes of services no longer in the file are not removed by `down -v`.
        for v in self.volumes(&name)? {
            self.remove_volume(&name, &v)?;
        }
        for r in resources {
            if r.recipe.as_ref().and_then(|(k, _)| recipe(k)).is_some_and(|rc| rc.port == 0) {
                std::fs::remove_file(sqlite_path(&self.root, target, &r.name)).ok();
            }
        }
        Ok(())
    }

    /// The last `tail` lines of one service's log, with values hidden.
    pub fn logs(&self, target: &Target, service: &str, tail: usize, values: &BTreeMap<String, String>) -> Result<String, Error> {
        let name = self.name(target)?;
        check_service(service)?;
        let t = tail.to_string();
        let o = self.compose(&name, &["logs", "--no-color", "--tail", &t, service], &self.env(target, values), self.timeouts.query)?;
        if !o.ok {
            return Err(self.fail("Reading the log", &o, values));
        }
        Ok(scrub(&(o.stdout + &o.stderr), values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_names() {
        assert_eq!(project_name("forge", &Target::new("storefront", "local", None)).unwrap(), "forge-storefront-local");
        assert_eq!(project_name("forge", &Target::new("storefront", "local", Some("tkt4908"))).unwrap(), "forge-storefront-local-tkt4908");
        assert!(project_name("forge", &Target::new("Storefront", "local", None)).is_err());
        assert!(project_name("forge", &Target::new("storefront", "local env", None)).is_err());
        assert!(project_name("forge", &Target::new("storefront", "local", Some("../x"))).is_err());
    }

    #[test]
    fn guard_refuses_other_projects() {
        let c = Compose {
            engine: Engine { program: "docker".into(), base: vec!["compose".into()], cli: "docker".into(), windows_from_wsl: false },
            prefix: "forgetest-compose".into(),
            root: PathBuf::from("/nonexistent"),
            files: vec![],
            timeouts: Timeouts::default(),
        };
        assert!(c.guard("forge-storefront-local").is_err());
        assert!(c.guard("forgetest-composex-a-b").is_err());
        assert!(c.guard("forgetest-compose-a-b").is_ok());
        assert!(c.remove_volume("forgetest-compose-a-b", "forge-postgres").is_err());
        assert_eq!(c.name(&Target::new("a", "b", None)).unwrap(), "forgetest-compose-a-b");
    }

    #[test]
    fn ps_parsing_both_shapes() {
        let line = r#"{"Name":"p-db-1","Service":"db","State":"running","Health":"healthy","Labels":"forge.resource=db,x=y","Publishers":[{"URL":"127.0.0.1","TargetPort":5432,"PublishedPort":49153,"Protocol":"tcp"},{"URL":"","TargetPort":9999,"PublishedPort":0,"Protocol":"tcp"}]}"#;
        let a = parse_ps(&format!("{line}\n{line}\n"));
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].ports, vec![Published { host_ip: "127.0.0.1".into(), host_port: 49153, container_port: 5432 }]);
        assert_eq!(a[0].resource.as_deref(), Some("db"));
        assert!(a[0].ready());
        assert_eq!(parse_ps(&format!("[{line}]")).len(), 1);
        assert!(parse_ps("").is_empty());
    }

    #[test]
    fn sizes_and_scrub() {
        assert_eq!(parse_size("40.2MB"), Some(40_200_000));
        assert_eq!(parse_size("0B"), Some(0));
        assert_eq!(parse_size("1.5GiB"), Some(1_610_612_736));
        assert_eq!(parse_size("N/A"), None);
        let v: BTreeMap<String, String> = [("A".to_string(), "hunter22".to_string()), ("B".into(), "x".into())].into();
        assert_eq!(scrub("pw hunter22 x", &v), "pw [hidden] x");
    }

    #[test]
    fn buckets() {
        let v: BTreeMap<String, String> = [("EXPORT_BUCKET".to_string(), "exports-dev".to_string())].into();
        assert_eq!(bucket_name("uploads", &v).unwrap(), "uploads");
        assert_eq!(bucket_name("$EXPORT_BUCKET", &v).unwrap(), "exports-dev");
        assert_eq!(bucket_name("${EXPORT_BUCKET}", &v).unwrap(), "exports-dev");
        assert!(bucket_name("Bad_Bucket", &v).is_err());
        assert!(bucket_name("$FORGE_TEST_SURELY_UNSET_BUCKET", &v).is_err());
    }

    /// A Compose whose docker is a stand-in program (`true` answers yes with nothing, `false` answers no).
    fn fake(program: &str, root: &Path) -> Compose {
        Compose {
            engine: Engine { program: program.into(), base: vec![], cli: program.into(), windows_from_wsl: false },
            prefix: "forgetest-b5c".into(),
            root: root.to_path_buf(),
            files: vec![],
            timeouts: Timeouts::default(),
        }
    }

    #[test]
    fn owner_check_fails_closed_when_docker_ps_fails() {
        if cfg!(windows) {
            return;
        }
        let c = fake("false", Path::new("/nonexistent"));
        let t = Target::new("a", "b", None);
        let e = c.check_owner("forgetest-b5c-a-b", &t).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Refused);
        assert!(c.wipe(&t, &[]).is_err());
    }

    #[test]
    fn owner_conflicts_cover_other_targets_and_foreign_projects() {
        let t = Target::new("a", "b-c", None);
        let n = "forge-a-b-c";
        assert!(owner_conflict(n, "a|b-c||/p\n\n", &t, "/p", false).is_none());
        // Same name, another Forge target (project `a-b`, env `c`).
        assert!(owner_conflict(n, "a-b|c||/q\n", &t, "/p", false).is_some());
        // Same name, an instance of env `b`.
        assert!(owner_conflict(n, "a|b|c|/p\n", &t, "/p", false).is_some());
        // No Forge labels: your own service from this folder is fine, one from another folder is not.
        assert!(owner_conflict(n, "|||/p/\n", &t, "/p", false).is_none());
        assert!(owner_conflict(n, "|||/home/x/other\n", &t, "/p", false).is_some());
        assert!(owner_conflict(n, "|||C:\\P\\\n", &t, "c:\\p", true).is_none());
        // Nothing to compare against: left to the labels.
        assert!(owner_conflict(n, "|||\n", &t, "/p", false).is_none());
    }

    #[test]
    fn wipe_refuses_sqlite_names_that_leave_the_folder() {
        if cfg!(windows) {
            return;
        }
        let root = std::env::temp_dir().join(format!("forgetest-b5c-wipe-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let victim = root.join("victim.sqlite");
        std::fs::write(&victim, "keep").unwrap();
        let c = fake("true", &root);
        let t = Target::new("a", "local", None);
        // `<root>/.forge/data/local/../../../victim.sqlite` is `<root>/victim.sqlite`.
        let bad = ResourceSpec::recipe("../../../victim", "sqlite", None);
        assert_eq!(c.wipe(&t, std::slice::from_ref(&bad)).unwrap_err().kind, ErrorKind::Refused);
        let mut session = bad.clone();
        session.keep = Keep::Session;
        assert!(c.stop(&t, &[session]).is_err());
        assert!(victim.exists());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn service_names_never_become_options() {
        if cfg!(windows) {
            return;
        }
        let c = fake("true", &std::env::temp_dir());
        let t = Target::new("a", "b", None);
        assert_eq!(c.logs(&t, "-f", 10, &BTreeMap::new()).unwrap_err().kind, ErrorKind::Refused);
        assert_eq!(c.logs(&t, "--since=1h", 10, &BTreeMap::new()).unwrap_err().kind, ErrorKind::Refused);
        assert!(c.logs(&t, "web_1.api-x", 10, &BTreeMap::new()).is_ok());
        assert!(check_resources(&[ResourceSpec::service("x", "--build")]).is_err());
        assert!(check_resources(&[ResourceSpec::service("x", "-V")]).is_err());
        assert!(check_resources(&[ResourceSpec::service("x", "api"), ResourceSpec::recipe("db", "postgres", None)]).is_ok());
    }

    #[test]
    fn bucket_errors_never_show_a_value() {
        let v: BTreeMap<String, String> = [("FORGE_DB_PASSWORD".to_string(), "Hunter2Secret".to_string())].into();
        let e = bucket_name("$FORGE_DB_PASSWORD", &v).unwrap_err();
        assert!(!e.message.contains("Hunter2Secret"), "{}", e.message);
        assert!(e.message.contains("FORGE_DB_PASSWORD"), "{}", e.message);
    }

    #[test]
    fn timeouts_kill_the_child() {
        if cfg!(windows) {
            return;
        }
        let t = Instant::now();
        let e = run_with_timeout("sleep", &["5".into()], &[], None, Duration::from_millis(300)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::Timeout);
        assert!(t.elapsed() < Duration::from_secs(3));
        let e = run_with_timeout("forge-no-such-program-xyz", &[], &[], None, Duration::from_secs(1)).unwrap_err();
        assert_eq!(e.kind, ErrorKind::NotInstalled);
    }
}
