//! Where a service runs (v2 migration 0013 `services.runner`, `projectcontainers.ts`, `devcontainers.ts`, core
//! `devcontainer.ts`): on this computer (`host`), in its own container (`container`), or inside the repo's dev
//! container (`devcontainer`). Dev mode still supervises it, so logs, ports, restarts and Diagnose work the same.
//!
//! - container: `docker create` once per start with the repo mounted, ports on 127.0.0.1, env from the vault through
//!   a temp `--env-file` written owner-only and deleted as soon as `docker create` returns; the supervised command is
//!   `docker start -a forge-<project>-<service>` (a crash restart starts the same container again, env and all).
//!   Its settings (image, ports, command, env) are the service's row in `project_containers`.
//! - devcontainer: Forge's own engine (`devcontainer.rs`) builds and runs the repo's dev container with docker, then
//!   `docker exec -e NAME ...` per service: docker takes each value from its own environment, never from an argv.
//!
//! The engine calls `wrap_spec` in `start()`, `on_stop` in `stop()` and `on_remove` when a project goes.

use super::{E, bad, conflict, not_found, work_dir};
use crate::containers;
use crate::engine::Engine;
use crate::store::{Project, Service};
use crate::supervisor::{Spec, run_capture};
use serde::{Deserialize, Serialize};
use super::devcontainer;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const RUNNERS: &[&str] = &["host", "container", "devcontainer"];
/// Where the repo is mounted in a service container.
pub const MOUNT: &str = "/workspace";

// settings --------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct PortMap {
    pub host: u16,
    pub container: u16,
}

/// A row of `project_containers` (v2 columns). Service containers use `kind = 'service'`, `source = 'runner'` and the
/// service's name.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Ctr {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub kind: String,
    pub image: String,
    /// Empty: the service's port on both sides.
    pub ports: Vec<PortMap>,
    /// Non-secret env (names to values) on top of the vault's.
    pub env: BTreeMap<String, String>,
    pub secret_env: Vec<String>,
    /// argv after the image; None: `sh -c <the service's command>`.
    pub command: Option<Vec<String>>,
    pub volume_path: Option<String>,
    pub host_network: bool,
    pub repo_mount: Option<String>,
    pub source: String,
}

pub fn row(e: &Engine, project: &str, name: &str) -> Option<Ctr> {
    e.store
        .with(|c| {
            use rusqlite::OptionalExtension;
            c.query_row(
                "SELECT id, project_id, name, kind, image, ports, env, secret_env, command, volume_path, host_network, repo_mount, source FROM project_containers WHERE project_id=? AND name=?",
                [project, name],
                |r| {
                    let js = |i: usize| -> rusqlite::Result<String> { r.get(i) };
                    Ok(Ctr {
                        id: r.get(0)?,
                        project_id: r.get(1)?,
                        name: r.get(2)?,
                        kind: r.get(3)?,
                        image: r.get(4)?,
                        ports: serde_json::from_str(&js(5)?).unwrap_or_default(),
                        env: serde_json::from_str(&js(6)?).unwrap_or_default(),
                        secret_env: serde_json::from_str(&js(7)?).unwrap_or_default(),
                        command: r.get::<_, Option<String>>(8)?.and_then(|s| serde_json::from_str(&s).ok()),
                        volume_path: r.get(9)?,
                        host_network: r.get::<_, i64>(10)? != 0,
                        repo_mount: r.get(11)?,
                        source: r.get(12)?,
                    })
                },
            )
            .optional()
        })
        .ok()
        .flatten()
}

fn save_row(e: &Engine, c: &Ctr) -> Result<(), String> {
    e.store
        .with(|x| {
            x.execute(
                "INSERT INTO project_containers(id, project_id, name, kind, image, ports, env, secret_env, command, volume_path, host_network, repo_mount, source, created_at)
                 VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)
                 ON CONFLICT(project_id, name) DO UPDATE SET image=excluded.image, ports=excluded.ports, env=excluded.env,
                   command=excluded.command, volume_path=excluded.volume_path, host_network=excluded.host_network, repo_mount=excluded.repo_mount",
                rusqlite::params![
                    c.id,
                    c.project_id,
                    c.name,
                    c.kind,
                    c.image,
                    serde_json::to_string(&c.ports).unwrap_or_default(),
                    serde_json::to_string(&c.env).unwrap_or_default(),
                    serde_json::to_string(&c.secret_env).unwrap_or_default(),
                    c.command.as_ref().map(|v| serde_json::to_string(v).unwrap_or_default()),
                    c.volume_path,
                    c.host_network as i64,
                    c.repo_mount,
                    c.source,
                    crate::store::now()
                ],
            )
        })
        .map(|_| ())
}

/// `host` unless the service was switched (the `runner` column of `services`, as v2).
pub fn runner_of(e: &Engine, service_id: &str) -> String {
    e.store
        .with(|c| {
            use rusqlite::OptionalExtension;
            c.query_row("SELECT runner FROM services WHERE id=?", [service_id], |r| r.get::<_, String>(0)).optional()
        })
        .ok()
        .flatten()
        .filter(|r| RUNNERS.contains(&r.as_str()))
        .unwrap_or_else(|| "host".into())
}

fn set_runner_col(e: &Engine, service_id: &str, r: &str) -> Result<(), String> {
    e.store.with(|c| c.execute("UPDATE services SET runner=? WHERE id=?", [r, service_id])).map(|_| ())
}

/// An image that has the service's runtime, by its stack or framework.
pub fn default_image(s: &Service) -> &'static str {
    let k = s.stack.as_deref().or(s.framework.as_deref()).unwrap_or("");
    match k {
        "node" | "expo" | "start" | "static" => "node:22",
        "bun" => "oven/bun:1",
        "deno" | "fresh" => "denoland/deno:latest",
        "python" | "django" | "fastapi" | "flask" | "gradio" | "streamlit" | "litestar" | "jupyter" => "python:3.12",
        "go" | "hugo" => "golang:1.23",
        "rust" => "rust:1",
        "ruby" | "rails" | "rack" => "ruby:3.3",
        "php" | "laravel" => "php:8.3-cli",
        "jvm" | "spring" => "eclipse-temurin:21",
        "dotnet" | "aspnet" => "mcr.microsoft.com/dotnet/sdk:8.0",
        "elixir" | "phoenix" => "elixir:1.17",
        _ => "ubuntu:24.04",
    }
}

pub fn container_name(project: &str, service: &str) -> String {
    format!("forge-{project}-{service}")
}

fn default_row(p: &Project, s: &Service) -> Ctr {
    Ctr {
        id: format!("{}:{}", p.id, s.name),
        project_id: p.id.clone(),
        name: s.name.clone(),
        kind: "service".into(),
        image: default_image(s).into(),
        ports: vec![],
        env: BTreeMap::new(),
        secret_env: vec![],
        command: None,
        volume_path: None,
        host_network: false,
        repo_mount: Some(MOUNT.into()),
        source: "runner".into(),
    }
}

// container runner: pure parts ------------------------------------------------------------------------------------------

/// Names never forwarded into a container: Forge's own and the host's shell basics.
fn never_forward(n: &str) -> bool {
    n.starts_with("INFISICAL_") || n.starts_with("FORGE_") || matches!(n, "PATH" | "HOME" | "USER" | "LOGNAME" | "SHELL" | "PWD" | "OLDPWD" | "SHLVL" | "HOSTNAME" | "TERM" | "_" | "USERPROFILE" | "APPDATA" | "LOCALAPPDATA" | "SYSTEMROOT" | "COMSPEC")
}

/// Env names safe to forward: valid, not Forge's, sorted, once each.
pub fn forwardable(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut v: Vec<String> = names.into_iter().filter(|n| crate::vault::valid_name(n) && !never_forward(n)).collect();
    v.sort();
    v.dedup();
    v
}

/// localhost on the host is `host.docker.internal` from inside a container (links, shared databases).
pub fn to_container_host(v: &str) -> String {
    if v == "localhost" || v == "127.0.0.1" {
        return "host.docker.internal".into();
    }
    v.replace("://localhost", "://host.docker.internal").replace("://127.0.0.1", "://host.docker.internal").replace("@localhost", "@host.docker.internal").replace("@127.0.0.1", "@host.docker.internal")
}

/// What the container's environment gets: the service's env (vault, links), the row's own, PORT.
pub fn container_env(spec_env: &BTreeMap<String, String>, row_env: &BTreeMap<String, String>, port: Option<u16>, host_network: bool) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in spec_env.iter().chain(row_env) {
        if !never_forward(k) {
            out.insert(k.clone(), if host_network { v.clone() } else { to_container_host(v) });
        }
    }
    if let Some(p) = port {
        out.insert("PORT".into(), p.to_string());
    }
    for (k, v) in [("FORCE_COLOR", "0"), ("NO_COLOR", "1"), ("PYTHONUNBUFFERED", "1")] {
        out.entry(k.into()).or_insert_with(|| v.into());
    }
    out
}

/// docker's env file: one NAME=value per line, so a line break in a value would add variables of its own.
pub fn env_file_text(env: &BTreeMap<String, String>) -> Result<String, String> {
    let mut s = String::new();
    for (k, v) in env {
        if !crate::vault::valid_name(k) {
            return Err(format!("{k} isn't a valid env var name"));
        }
        if v.contains(['\r', '\n']) {
            return Err(format!("{k} has a line break in its value, which a container's env can't take: change it first"));
        }
        s.push_str(&format!("{k}={v}\n"));
    }
    Ok(s)
}

/// `docker create` for a service container (argv, no shell): repo mounted, ports on 127.0.0.1, env from the file.
pub fn create_args(p: &Project, s: &Service, c: &Ctr, port: Option<u16>, env_file: &Path) -> Vec<String> {
    let name = container_name(&p.id, &s.name);
    let mut a: Vec<String> = vec!["create".into(), "--name".into(), name.clone(), "--label".into(), format!("forge.project={}", p.id), "--label".into(), format!("forge.service={}", s.name), "--init".into(), "--env-file".into(), env_file.to_string_lossy().into_owned()];
    if c.host_network {
        a.extend(["--network".into(), "host".into()]);
    } else {
        a.extend(["--add-host".into(), "host.docker.internal:host-gateway".into()]);
        let ports: Vec<PortMap> = if c.ports.is_empty() { port.map(|p| vec![PortMap { host: p, container: p }]).unwrap_or_default() } else { c.ports.clone() };
        for m in ports {
            a.extend(["-p".into(), format!("127.0.0.1:{}:{}", m.host, m.container)]);
        }
    }
    if let Some(v) = &c.volume_path {
        a.extend(["-v".into(), format!("{name}:{v}")]);
    }
    let mount = c.repo_mount.clone().unwrap_or_else(|| MOUNT.into());
    a.extend(["--mount".into(), format!("type=bind,source={},target={mount}", p.path)]);
    let wd = if s.cwd.is_empty() || s.cwd == "." { mount } else { format!("{mount}/{}", s.cwd.trim_start_matches("./").trim_end_matches('/')) };
    a.extend(["-w".into(), wd, c.image.clone()]);
    match &c.command {
        Some(argv) if !argv.is_empty() => a.extend(argv.iter().cloned()),
        _ => a.extend(["sh".into(), "-c".into(), s.command.clone()]),
    }
    a
}

/// `docker` or `podman`, by the engine's file name (the supervised line runs through the shell, PATH finds it).
pub(super) fn engine_name(bin: &str) -> String {
    Path::new(bin).file_stem().map(|s| s.to_string_lossy().into_owned()).filter(|s| s == "podman").unwrap_or_else(|| "docker".into())
}

fn docker(args: &[&str], timeout: Duration) -> Result<String, String> {
    let bin = containers::engine().ok_or("Docker is not installed (Docker Desktop on Windows/macOS, Docker Engine or Podman on Linux)")?;
    let (code, out) = run_capture(Command::new(bin).args(args), timeout)?;
    if code != 0 {
        return Err(out.trim().lines().last().unwrap_or("docker failed").to_string());
    }
    Ok(out)
}

fn env_dir(e: &Engine) -> PathBuf {
    work_dir(e).join("tmp")
}

/// Env files a crash left behind (they live only while `docker create` runs).
pub fn sweep_env_files(e: &Engine) {
    if let Ok(rd) = std::fs::read_dir(env_dir(e)) {
        for f in rd.flatten() {
            if f.file_name().to_string_lossy().starts_with("ctr-") {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

fn wrap_container(e: &Engine, p: &Project, s: &Service, spec: Spec) -> Result<Spec, String> {
    let bin = containers::engine().ok_or("This service runs in a container and Docker is not installed (Docker Desktop on Windows/macOS, Docker Engine or Podman on Linux): install it, or run it on this computer (Runner tab)")?;
    let c = row(e, &p.id, &s.name).unwrap_or_else(|| default_row(p, s));
    let name = container_name(&p.id, &s.name);
    // The folder goes into a `--mount` option list: a comma or quote would add options of its own. And Forge's own
    // data folder is never mounted.
    if p.path.contains([',', '"', '\n']) {
        return Err(format!("{}'s folder has a comma or quote in its path, which a container mount can't take: rename the folder, or run it on this computer", p.name));
    }
    if Path::new(&p.path).starts_with(&e.data) || e.data.starts_with(&p.path) {
        return Err(format!("{} is, or holds, Forge's own data folder: that is never mounted into a container", p.name));
    }
    // A fresh container each start: the env is today's vault.
    let _ = run_capture(Command::new(&bin).args(["rm", "-f", &name]), Duration::from_secs(60));
    let text = env_file_text(&container_env(&spec.env, &c.env, spec.port, c.host_network))?;
    let dir = env_dir(e);
    std::fs::create_dir_all(&dir).map_err(|x| x.to_string())?;
    let file = dir.join(format!("ctr-{}.env", super::rand_hex(8)));
    crate::vault::write_private(&file, text.as_bytes())?;
    e.logs.push(&p.id, &s.name, &format!("[forge] container {name} from {} (the first start pulls the image)", c.image), false);
    let res = run_capture(Command::new(&bin).args(create_args(p, s, &c, spec.port, &file)), Duration::from_secs(20 * 60));
    let _ = std::fs::remove_file(&file);
    let (code, out) = res?;
    if code != 0 {
        return Err(format!("docker create: {}", out.trim().lines().last().unwrap_or("failed")));
    }
    // The values are inside the container now; the docker client gets none.
    Ok(Spec { cmd: format!("{} start -a {name}", engine_name(&bin)), env: BTreeMap::new(), cwd: PathBuf::from(&p.path), ..spec })
}

// the engine hooks ----------------------------------------------------------------------------------------------------

/// How the engine starts a service: unchanged on the host, else in its container or the dev container.
/// Called by `Engine::start` right before `sup.start(spec)`.
pub fn wrap_spec(e: &Engine, p: &Project, s: &Service, spec: Spec) -> Result<Spec, String> {
    match runner_of(e, &s.id).as_str() {
        "container" => wrap_container(e, p, s, spec),
        "devcontainer" => devcontainer::wrap(e, p, s, spec),
        // On this computer: the service's pinned runtimes first on its PATH (src/runtimes.rs); no pins, no change.
        _ => crate::runtimes::apply(e, p, s, spec),
    }
}

/// After the engine stopped a service's process: stop its container, or what it left in the dev container
/// (`docker exec` being killed doesn't stop the command inside). Called by `Engine::stop` per service.
pub fn on_stop(e: &Engine, p: &Project, s: &Service) {
    match runner_of(e, &s.id).as_str() {
        "container" => {
            let _ = docker(&["stop", "-t", "10", &container_name(&p.id, &s.name)], Duration::from_secs(30));
        }
        "devcontainer" => devcontainer::on_stop(e, p, s),
        _ => {}
    }
}

/// Before the engine removes a project: its service containers and its dev container (with the images Forge built
/// for it) go too. Nothing to do, and no docker call, for a project that runs on this computer only.
pub fn on_remove(e: &Engine, p: &Project) {
    let runners: Vec<(String, String)> = e.store.services(Some(&p.id)).into_iter().map(|s| (runner_of(e, &s.id), s.name)).collect();
    for (r, name) in &runners {
        if r == "container" {
            let _ = docker(&["rm", "-f", &container_name(&p.id, name)], Duration::from_secs(60));
        }
    }
    if runners.iter().any(|(r, _)| r == "devcontainer") || e.store.setting(&format!("devcontainer.lifecycle:{}", p.id)).is_some() {
        devcontainer::remove(e, p);
    }
}

// routes --------------------------------------------------------------------------------------------------------------

/// Services that can switch: not gateways.
fn switchable(s: &Service) -> bool {
    s.kind != "gateway"
}

pub fn view(e: &Engine, id: &str) -> Result<Value, E> {
    let p = e.project(id).map_err(|_| not_found())?;
    let engine = containers::engine();
    let services: Vec<Value> = e
        .store
        .services(Some(&p.id))
        .into_iter()
        .map(|s| {
            let runner = runner_of(e, &s.id);
            let c = row(e, &p.id, &s.name);
            let name = container_name(&p.id, &s.name);
            let state = (runner == "container" && engine.is_some()).then(|| docker(&["inspect", "-f", "{{.State.Status}}", &name], Duration::from_secs(10)).map(|o| o.trim().to_string()).unwrap_or_else(|_| "missing".into()));
            json!({
                "name": s.name, "kind": s.kind, "port": s.port, "command": s.command, "switchable": switchable(&s),
                "runner": runner, "container": c.unwrap_or_else(|| default_row(&p, &s)), "containerName": name, "state": state,
            })
        })
        .collect();
    Ok(json!({"docker": engine, "devcontainer": devcontainer::state(e, &p), "services": services}))
}

fn ports_of(v: &Value) -> Result<Vec<PortMap>, String> {
    let mut out = vec![];
    for x in v.as_array().ok_or("ports is a list")? {
        let one = |k: &str| x.get(k).and_then(|n| n.as_u64()).and_then(|n| u16::try_from(n).ok()).filter(|n| *n > 0);
        match (one("host"), one("container")) {
            (Some(h), Some(c)) => out.push(PortMap { host: h, container: c }),
            _ => return Err("each port is {host, container} between 1 and 65535".into()),
        }
    }
    Ok(out)
}

/// Switches one service (or every switchable one) to a runner, with container settings; a running one restarts on it.
/// UI-only (no MCP tool): changing how a project runs is the user's call, as in v2.
pub fn set(e: &Engine, id: &str, b: &Value) -> Result<Value, E> {
    let p = e.project(id).map_err(|_| not_found())?;
    let runner = b.get("runner").and_then(|v| v.as_str()).filter(|r| RUNNERS.contains(r)).ok_or_else(|| bad("runner is host, container or devcontainer"))?;
    let all = e.store.services(Some(&p.id));
    let targets: Vec<Service> = match b.get("service").and_then(|v| v.as_str()).filter(|x| !x.is_empty()) {
        Some(n) => vec![all.iter().find(|s| s.name == n).cloned().ok_or_else(|| bad(format!("{} has no service {n}", p.name)))?],
        None => all.iter().filter(|s| switchable(s)).cloned().collect(),
    };
    if targets.is_empty() {
        return Err(bad(format!("{} has no service to switch", p.name)));
    }
    if runner == "devcontainer" {
        let st = devcontainer::state(e, &p);
        if st["file"].is_null() {
            return Err(conflict(format!("{} has no devcontainer.json yet: add .devcontainer/devcontainer.json to the repo first", p.name)));
        }
        if let Some(x) = st["problem"].as_str() {
            return Err(conflict(x.to_string()));
        }
    }
    for s in &targets {
        if runner == "container" {
            let mut c = row(e, &p.id, &s.name).unwrap_or_else(|| default_row(&p, s));
            if let Some(i) = b.get("image").and_then(|v| v.as_str()).map(str::trim).filter(|x| !x.is_empty()) {
                if i.contains(char::is_whitespace) || i.starts_with('-') {
                    return Err(bad("image is a name like node:22"));
                }
                c.image = i.into();
            }
            if let Some(v) = b.get("ports").filter(|v| !v.is_null()) {
                c.ports = ports_of(v).map_err(bad)?;
            }
            match b.get("command") {
                Some(Value::String(x)) if x.trim().is_empty() => c.command = None,
                Some(Value::String(x)) => c.command = Some(vec!["sh".into(), "-c".into(), x.trim().into()]),
                Some(Value::Null) => c.command = None,
                _ => {}
            }
            if let Some(o) = b.get("env").and_then(|v| v.as_object()) {
                let mut env = BTreeMap::new();
                for (k, v) in o {
                    let v = v.as_str().ok_or_else(|| bad(format!("env {k}: a string")))?;
                    if !crate::vault::valid_name(k) || v.contains(['\r', '\n']) {
                        return Err(bad(format!("env {k}: a valid name and a one-line value")));
                    }
                    env.insert(k.clone(), v.to_string());
                }
                c.env = env;
            }
            if let Some(h) = b.get("hostNetwork").and_then(|v| v.as_bool()) {
                c.host_network = h;
            }
            save_row(e, &c).map_err(bad)?;
        }
        let before = runner_of(e, &s.id);
        let up = e.sup.status(&p.id, &s.name).is_some_and(|x| matches!(x.state, crate::supervisor::State::Running | crate::supervisor::State::Starting));
        if up {
            let _ = e.stop(&p.id, Some(&s.name));
            on_stop(e, &p, s);
        }
        if before == "container" && runner != "container" {
            let _ = docker(&["rm", "-f", &container_name(&p.id, &s.name)], Duration::from_secs(60));
        }
        set_runner_col(e, &s.id, runner).map_err(bad)?;
        if up {
            let _ = e.start(&p.id, Some(&s.name), None);
        }
    }
    let names: Vec<&str> = targets.iter().map(|s| s.name.as_str()).collect();
    let where_ = match runner {
        "container" => "in its own container",
        "devcontainer" => "in the dev container",
        _ => "on this computer",
    };
    e.store.add_event("project.runner", Some(&p.id), None, &format!("{}: {} now run{} {where_}", p.name, names.join(", "), if names.len() == 1 { "s" } else { "" }));
    e.bump();
    view(e, &p.id)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{api, engine};
    use super::*;
    use tiny_http::Method;

    fn proj() -> Project {
        Project { id: "shop".into(), name: "shop".into(), path: "/home/me/shop".into(), stack: "node".into(), stacks: vec![], kind: "app".into(), group_id: None, run_env: "dev".into(), folder: "personal".into(), created_at: 0 }
    }
    fn svc(cwd: &str) -> Service {
        Service { id: "shop:api".into(), project_id: "shop".into(), name: "api".into(), kind: "app".into(), command: "npm run dev -- --host 0.0.0.0".into(), cwd: cwd.into(), port: Some(3000), framework: Some("express".into()), stack: Some("node".into()), internal_only: false }
    }

    #[test]
    fn docker_create_args() {
        let (p, s) = (proj(), svc("api"));
        let c = default_row(&p, &s);
        assert_eq!(c.image, "node:22");
        let a = create_args(&p, &s, &c, Some(3001), Path::new("envfile"));
        let line = a.join(" ");
        assert!(line.starts_with("create --name forge-shop-api --label forge.project=shop --label forge.service=api --init --env-file envfile"), "{line}");
        assert!(line.contains("--add-host host.docker.internal:host-gateway -p 127.0.0.1:3001:3001"), "{line}");
        assert!(line.contains("--mount type=bind,source=/home/me/shop,target=/workspace -w /workspace/api node:22"), "{line}");
        assert_eq!(&a[a.len() - 3..], ["sh", "-c", "npm run dev -- --host 0.0.0.0"]);
        let c2 = Ctr { ports: vec![PortMap { host: 8080, container: 80 }], command: Some(vec!["nginx".into(), "-g".into(), "daemon off;".into()]), volume_path: Some("/data".into()), ..c.clone() };
        let a2 = create_args(&p, &svc("."), &c2, Some(3000), Path::new("f"));
        let l2 = a2.join(" ");
        assert!(l2.contains("-p 127.0.0.1:8080:80 -v forge-shop-api:/data") && l2.contains("-w /workspace node:22 nginx -g daemon off;"), "{l2}");
        let c3 = Ctr { host_network: true, ..c };
        let l3 = create_args(&p, &s, &c3, Some(3000), Path::new("f")).join(" ");
        assert!(l3.contains("--network host") && !l3.contains("-p ") && !l3.contains("--add-host"), "{l3}");
        assert_eq!(engine_name("/usr/bin/docker"), "docker");
        assert_eq!(engine_name(r"C:\Program Files\Docker\docker.exe"), "docker");
        assert_eq!(engine_name("/usr/bin/podman"), "podman");
    }

    #[test]
    fn container_env_and_file() {
        let spec: BTreeMap<String, String> = [("DATABASE_URL", "postgres://u:p@localhost:5432/db"), ("API_URL", "http://127.0.0.1:4000/v1"), ("FORGE_TOKEN", "x"), ("PATH", "/bin"), ("HOST", "localhost")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let own: BTreeMap<String, String> = [("NODE_ENV".to_string(), "development".to_string())].into();
        let env = container_env(&spec, &own, Some(3001), false);
        assert_eq!(env["DATABASE_URL"], "postgres://u:p@host.docker.internal:5432/db");
        assert_eq!(env["API_URL"], "http://host.docker.internal:4000/v1");
        assert_eq!(env["HOST"], "host.docker.internal");
        assert_eq!((env["PORT"].as_str(), env["NODE_ENV"].as_str()), ("3001", "development"));
        assert!(!env.contains_key("FORGE_TOKEN") && !env.contains_key("PATH"));
        assert_eq!(container_env(&spec, &own, None, true)["API_URL"], "http://127.0.0.1:4000/v1");
        let t = env_file_text(&[("A".to_string(), "1".to_string()), ("B".to_string(), "x=y".to_string())].into()).unwrap();
        assert_eq!(t, "A=1\nB=x=y\n");
        assert!(env_file_text(&[("A".to_string(), "1\n2".to_string())].into()).unwrap_err().contains("line break"));
        assert!(env_file_text(&[("1A".to_string(), "1".to_string())].into()).is_err());
        assert_eq!(forwardable(["B".to_string(), "A".into(), "A".into(), "FORGE_X".into(), "HOME".into(), "bad-name".into()]), ["A", "B"]);
    }

    #[test]
    fn a_container_mount_path_with_a_comma_or_quote_is_refused() {
        let (e, tmp, pid) = engine();
        let mut p = e.project(&pid).unwrap();
        let s = e.store.services(Some(&pid)).remove(0);
        p.path = format!("{},readonly=false", p.path);
        let spec = Spec { project: pid.clone(), service: "app".into(), cmd: "x".into(), cwd: tmp.clone(), env: BTreeMap::new(), port: None, restart_on_crash: true };
        if containers::engine().is_some() {
            assert!(wrap_container(&e, &p, &s, spec).unwrap_err().contains("comma or quote"));
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn switching_runners_through_the_api() {
        let (e, tmp, pid) = engine();
        let v = api(&e, Method::Get, &format!("/api/projects/{pid}/runner"), json!({})).unwrap();
        assert_eq!(v["services"][0]["runner"], "host");
        assert_eq!(v["devcontainer"]["file"], Value::Null);
        assert_eq!(api(&e, Method::Put, &format!("/api/projects/{pid}/runner"), json!({"runner": "vm"})).unwrap_err().0, 400);
        assert_eq!(api(&e, Method::Put, &format!("/api/projects/{pid}/runner"), json!({"runner": "devcontainer"})).unwrap_err().0, 409);
        assert_eq!(api(&e, Method::Put, &format!("/api/projects/{pid}/runner"), json!({"runner": "container", "image": "-x"})).unwrap_err().0, 400);
        assert_eq!(api(&e, Method::Put, &format!("/api/projects/{pid}/runner"), json!({"runner": "container", "ports": [{"host": 0, "container": 1}]})).unwrap_err().0, 400);
        let v = api(&e, Method::Put, &format!("/api/projects/{pid}/runner"), json!({"runner": "container", "service": "app", "image": "node:20", "ports": [{"host": 3005, "container": 3000}], "command": "node server.js", "env": {"NODE_ENV": "development"}})).unwrap();
        assert_eq!(v["services"][0]["runner"], "container");
        let c = row(&e, &pid, "app").unwrap();
        assert_eq!((c.image.as_str(), c.ports[0].host, c.command.clone().unwrap()[2].as_str(), c.source.as_str()), ("node:20", 3005, "node server.js", "runner"));
        // A broken devcontainer.json is refused with why.
        let dc = tmp.join("toolbox").join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(dc.join("devcontainer.json"), "{\"dockerComposeFile\": \"x.yml\"}").unwrap();
        assert!(api(&e, Method::Put, &format!("/api/projects/{pid}/runner"), json!({"runner": "devcontainer"})).unwrap_err().1.contains("names its service"));
        std::fs::write(dc.join("devcontainer.json"), "{\"image\": \"mcr.microsoft.com/devcontainers/base:ubuntu\", // ok\n}").unwrap();
        api(&e, Method::Put, &format!("/api/projects/{pid}/runner"), json!({"runner": "devcontainer"})).unwrap();
        let s = e.store.services(Some(&pid)).remove(0);
        assert_eq!(runner_of(&e, &s.id), "devcontainer");
        let prep = devcontainer::prepare(&e, &e.project(&pid).unwrap(), "docker").ok().unwrap();
        let args = devcontainer::run_args(&prep.plan, &pid, "img", "c", None).join(" ");
        assert!(!args.contains("--network") && args.contains("host.docker.internal"), "{args}");
        let v = api(&e, Method::Get, &format!("/api/projects/{pid}/runner"), json!({})).unwrap();
        assert_eq!((v["devcontainer"]["problem"].clone(), v["devcontainer"]["skipped"].clone()), (Value::Null, json!([])));
        api(&e, Method::Put, &format!("/api/projects/{pid}/runner"), json!({"runner": "host"})).unwrap();
        assert_eq!(runner_of(&e, &s.id), "host");
        // Host: the spec goes through untouched.
        let spec = Spec { project: pid.clone(), service: "app".into(), cmd: "node server.js".into(), cwd: tmp.clone(), env: BTreeMap::new(), port: Some(3000), restart_on_crash: true };
        assert_eq!(wrap_spec(&e, &e.project(&pid).unwrap(), &s, spec.clone()).unwrap().cmd, "node server.js");
        assert!(e.store.events(Some(&pid), 10).iter().any(|ev| ev.kind == "project.runner"));
        // Leftover env files are swept.
        std::fs::create_dir_all(env_dir(&e)).unwrap();
        std::fs::write(env_dir(&e).join("ctr-x.env"), "A=1").unwrap();
        sweep_env_files(&e);
        assert!(!env_dir(&e).join("ctr-x.env").exists());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
