//! Deploys to the user's own machines (v2 V5: `deploys.ts`, `deploysmcp.ts`, core `deploy.ts`, migration 0017). Only
//! when the user asks: the Deploy button (with a confirm) or the `deploy` MCP tool, which Claude is told to call only
//! when the user asked in so many words. Kamal is not needed any more: Forge runs the same steps itself with `ssh`,
//! `scp` and `docker` (pipeline.rs, remote.rs). Coolify (v2's fourth kind) is left out of Forge native.
//!
//!   GET    /api/deploy-targets                      {targets}
//!   POST   /api/deploy-targets                      {name, kind, host, sshUser, sshPort, sshKey, domain, httpPort, url, registry, arch}
//!   DELETE /api/deploy-targets/:id                  POST /api/deploy-targets/:id/test -> {ok, output}
//!   GET    /api/projects/:id/deploys                {deploys, running, url}
//!   POST   /api/projects/:id/deploys                {targetId, service?, platform?, healthPath?} -> {deploy}
//!   GET/PUT /api/projects/:id/deploy-settings       {targetId} (defaults.rs)
//!   POST   /api/projects/:id/deploys/cancel         POST /api/projects/:id/rollback {deployId?} -> {deploy}
//!   GET    /api/deploys/:id                         GET /api/deploys/:id/log?tail=400 -> {lines, running}
//!   GET    /api/artefacts/:projectId/:deployId/:name   -> {name, bytes, path}   POST .../open shows it in the file manager

pub mod db;
pub mod defaults;
pub mod pipeline;
pub mod plan;
pub mod remote;

use super::Routed;
use crate::engine::Engine;
use crate::mcp::{n, s, tool};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tiny_http::Method;

pub const SCHEMA: &str = r#"
CREATE TABLE deploy_targets (
  id TEXT PRIMARY KEY, name TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('kamal','static','coolify','artefact')),
  host TEXT, ssh_user TEXT NOT NULL DEFAULT 'root',
  ssh_port INTEGER NOT NULL DEFAULT 22 CHECK (ssh_port BETWEEN 1 AND 65535),
  ssh_key TEXT, machine_id TEXT, domain TEXT,
  http_port INTEGER NOT NULL DEFAULT 80 CHECK (http_port BETWEEN 1 AND 65535),
  url TEXT, coolify_server TEXT, registry TEXT, arch TEXT NOT NULL DEFAULT 'amd64',
  created_at INTEGER NOT NULL);
CREATE TABLE deploys (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, service TEXT NOT NULL,
  target_id TEXT REFERENCES deploy_targets(id) ON DELETE SET NULL, target_name TEXT NOT NULL, kind TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('running','healthy','failed','rolled-back')), step TEXT NOT NULL,
  image TEXT, version TEXT, sha TEXT, url TEXT, port INTEGER, who TEXT NOT NULL, error TEXT, rollback_of TEXT,
  artefacts TEXT NOT NULL DEFAULT '[]', coolify_app TEXT, started_at INTEGER NOT NULL, finished_at INTEGER);
CREATE INDEX deploys_project_idx ON deploys(project_id, started_at DESC);
"#;

/// How many deploys run now (REVIEW-2 N4: an engine restart would cut them off, so the window counts them as busy).
pub fn running_count(e: &Engine) -> usize {
    e.store.projects().iter().filter(|p| pipeline::is_running(e, &p.id)).count()
}

type E = (u16, String);

fn bad(m: impl Into<String>) -> E {
    (400, m.into())
}
fn not_found() -> E {
    (404, "not found".into())
}
fn conflict(m: impl Into<String>) -> E {
    (409, m.into())
}

fn project_deploys(e: &Engine, project: &str) -> Result<Value, E> {
    let p = e.project(project).map_err(|_| not_found())?;
    let list = db::list(e, &p.id, 30);
    let shown: Vec<Value> = list.iter().map(deploy_view).collect();
    Ok(json!({"url": db::prod_url(&list), "current": db::current(&list).map(|d| d.id.clone()), "running": pipeline::is_running(e, &p.id), "deploys": shown}))
}

/// A deploy as the caller may read it: the person gets the error itself, anyone else Forge's own sentence (the
/// error can carry what the built code printed, M10).
fn deploy_view(d: &db::Deploy) -> Value {
    let mut v = json!(d);
    if !crate::authority::is_person() && d.error.is_some() {
        v["error"] = json!(pipeline::agent_error(d));
    }
    v
}

/// A deploy's log lines: all of them for the person, Forge's own for anyone else (M10).
fn log_for_caller(e: &Engine, d: &db::Deploy, tail: usize) -> Vec<String> {
    if crate::authority::is_person() { pipeline::read_log(e, d, tail) } else { pipeline::read_log_own(e, d, tail) }
}

/// The deploy's approval held the commit, the dirty flag and (dirty) the changes' fingerprint the person saw: refused
/// when the tree differs now (M10, REVIEW-2 N6).
fn same_tree(p: &crate::store::Project, a: &Value) -> Result<(), String> {
    let Some(want) = a.get("commit").and_then(|v| v.as_str()) else { return Ok(()) };
    let dir = std::path::Path::new(&p.path);
    let (commit, dirty) = crate::authority::git_state(dir);
    let want_dirty = a.get("dirty").and_then(|v| v.as_bool());
    let changed = match a.get("changes").and_then(|v| v.as_str()) {
        Some(c) => crate::authority::changes_fingerprint(dir).as_deref() != Some(c),
        None => false,
    };
    if commit != want || dirty != want_dirty || changed {
        return Err(format!("{} changed since the person allowed this deploy (commit or uncommitted changes): Forge deployed nothing. Ask again.", p.name));
    }
    Ok(())
}

fn start_input(b: &Value, who: &str) -> pipeline::StartInput {
    let s = |k: &str| b.get(k).and_then(|v| v.as_str()).map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
    pipeline::StartInput { target: s("targetId").or_else(|| s("target")).unwrap_or_default(), service: s("service"), platform: s("platform"), health_path: s("healthPath"), who: who.into() }
}

/// What a deploy with these arguments would use, resolved as `pipeline::start` resolves it (`start_input`'s
/// precedence: `targetId`, then `target`), for the person's card (H4).
pub struct Resolved {
    pub target: db::Target,
    pub service: String,
    pub platform: Option<String>,
    pub health_path: Option<String>,
    /// The same deploy, with the target's id and the service spelled out (what the approval runs).
    pub args: Value,
}

/// The deploy's arguments with the project's default target filled in when none was given (the Deploy defaults card
/// says it applies "whether you press Deploy or Claude does"; Phase 4: an agent got "`target` is required" instead).
pub fn with_default_target(e: &Engine, project: &str, a: &Value) -> Value {
    let given = ["targetId", "target"].iter().any(|k| a.get(*k).and_then(|v| v.as_str()).is_some_and(|x| !x.trim().is_empty()));
    let mut out = a.clone();
    if !given
        && out.is_object()
        && let Some(t) = defaults::get(e, project).target
    {
        out["target"] = json!(t);
    }
    out
}

/// "`target` is required: deploy_targets lists them (test-box: SSH machine with Docker); or the person sets a default
/// target on the project's Deploy tab."
fn target_needed(e: &Engine) -> String {
    let list: Vec<String> = db::targets(e).iter().map(|t| format!("{}: {}", t.id, plan::kind_label(&t.kind))).collect();
    format!("`target` is required: one of {}; or the person sets a default target on the project's Deploy tab", if list.is_empty() { "none yet".to_string() } else { list.join(", ") })
}

pub fn resolve(e: &Engine, p: &crate::store::Project, a: &Value) -> Result<Resolved, String> {
    let a = &with_default_target(e, &p.id, a);
    let i = start_input(a, "mcp");
    if i.target.is_empty() {
        return Err(target_needed(e));
    }
    if db::targets(e).is_empty() {
        return Err(pipeline::NO_TARGET.into());
    }
    let target = db::find_target(e, &i.target).ok_or_else(|| format!("no deploy target `{}` (deploy_targets lists them)", i.target))?;
    let services = e.store.services(Some(&p.id));
    let service = pipeline::pick_service(&services, i.service.as_deref()).map(|s| s.name).ok_or_else(|| match &i.service {
        Some(n) => format!("no service {n} in {}", p.name),
        None => format!("{} has no service to deploy", p.name),
    })?;
    let mut args = json!({"projectId": p.id, "target": target.id, "targetId": target.id, "service": service});
    if let Some(pl) = &i.platform {
        args["platform"] = json!(pl);
    }
    if let Some(h) = &i.health_path {
        args["healthPath"] = json!(h);
    }
    Ok(Resolved { target, service, platform: i.platform, health_path: i.health_path, args })
}

// HTTP ----------------------------------------------------------------------------------------------------------------

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    use Method::*;
    let r = match (m, seg) {
        (Get, ["api", "deploy-targets"]) => Ok(json!({"targets": db::targets(e)})),
        (Post, ["api", "deploy-targets"]) => (|| {
            let t = plan::parse_target(b).map_err(bad)?;
            let t = db::add_target(e, &t).map_err(bad)?;
            let at = t.host.as_deref().map(|h| format!(", {}@{h}", t.ssh_user)).unwrap_or_default();
            e.store.add_event("deploy.target.added", None, Some(&format!("deploy-target:{}", t.id)), &format!("Deploy target {} ({}{at}) added", t.name, plan::kind_label(&t.kind)));
            e.bump();
            Ok(json!({"target": t}))
        })(),
        (Delete, ["api", "deploy-targets", id]) => match db::target(e, id) {
            None => Err(not_found()),
            Some(t) => db::remove_target(e, &t.id).map_err(bad).map(|_| {
                e.store.add_event("deploy.target.removed", None, Some(&format!("deploy-target:{}", t.id)), &format!("Deploy target {} removed (what runs there keeps running)", t.name));
                e.bump();
                json!({"ok": true})
            }),
        },
        (Post, ["api", "deploy-targets", id, "test"]) => pipeline::test_target(e, id).map(|(ok, output)| json!({"ok": ok, "output": output})).map_err(conflict),
        (Get, ["api", "projects", id, "deploys"]) => project_deploys(e, id),
        (Post, ["api", "projects", id, "deploys"]) => {
            let i = start_input(b, "dashboard");
            if i.target.is_empty() {
                Err(bad("targetId is needed"))
            } else {
                pipeline::start(e, id, i).map(|d| json!({"deploy": d})).map_err(conflict)
            }
        }
        (Get, ["api", "projects", id, "deploy-settings"]) => e.project(id).map_err(|_| not_found()).map(|p| defaults::view(e, &p.id)),
        (Put, ["api", "projects", id, "deploy-settings"]) => defaults::put(e, id, b).map_err(bad),
        (Post, ["api", "projects", id, "deploys", "cancel"]) => Ok(json!({"stopped": pipeline::cancel(e, id)})),
        (Post, ["api", "projects", id, "rollback"]) => {
            pipeline::rollback(e, id, b.get("deployId").and_then(|v| v.as_str()).filter(|x| !x.is_empty()), "dashboard").map(|d| json!({"deploy": d})).map_err(conflict)
        }
        (Get, ["api", "deploys", id]) => db::get(e, id).map(|d| json!({"deploy": deploy_view(&d)})).ok_or_else(not_found),
        (Get, ["api", "deploys", id, "log"]) => match db::get(e, id) {
            None => Err(not_found()),
            Some(d) => {
                let tail = q.get("tail").and_then(|t| t.parse().ok()).unwrap_or(400usize).clamp(1, 5000);
                Ok(json!({"lines": log_for_caller(e, &d, tail), "running": d.status == "running", "status": d.status, "step": d.step}))
            }
        },
        (Get, ["api", "artefacts", p, d, name]) => pipeline::artefact_path(e, p, d, name)
            .map(|path| json!({"name": name, "bytes": std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0), "path": path.to_string_lossy()}))
            .ok_or_else(not_found),
        (Post, ["api", "artefacts", p, d, name, "open"]) => match pipeline::artefact_path(e, p, d, name) {
            None => Err(not_found()),
            Some(path) => {
                let dir = path.parent().map(|x| x.to_string_lossy().into_owned()).unwrap_or_default();
                crate::platform::open(&dir).map(|_| json!({"ok": true, "path": path.to_string_lossy()})).map_err(|x| bad(x.to_string()))
            }
        },
        _ => return None,
    };
    Some(r)
}

// MCP -----------------------------------------------------------------------------------------------------------------

fn brief(d: &db::Deploy) -> Value {
    let names: Vec<&str> = d.artefacts.as_array().into_iter().flatten().filter_map(|a| a["name"].as_str()).collect();
    json!({
        "id": d.id, "service": d.service, "target": d.target_name, "status": d.status, "step": d.step, "version": d.version,
        "url": d.url, "who": d.who, "error": if crate::authority::is_person() { d.error.clone() } else { pipeline::agent_error(d) }, "rollbackOf": d.rollback_of,
        "fromUncommitted": pipeline::built_from_uncommitted(d),
        "artefacts": if names.is_empty() { Value::Null } else { json!(names) },
        "started": plan::iso(d.started_at.max(0) as u64), "seconds": d.duration_ms.map(|m| m / 1000),
    })
}

fn target_brief(t: &db::Target) -> Value {
    json!({
        "id": t.id, "name": t.name, "kind": t.kind, "what": plan::kind_label(&t.kind), "host": t.host,
        "ssh": t.host.as_ref().map(|h| format!("{}@{h}:{}", t.ssh_user, t.ssh_port)), "domain": t.domain, "url": t.url,
    })
}

pub fn tools() -> Vec<Value> {
    let pid = s("Forge project id (list_projects shows them)");
    vec![
        tool(
            "deploy_targets",
            "Where Forge can deploy: kamal (a machine reached over SSH with Docker: a tailnet PC, an EC2 box), static (the same, a frontend's files served by Caddy), artefact (mobile/desktop builds kept as files). Targets are added by the user in Forge (Deploy targets page).",
            json!({}),
            &[],
        ),
        tool(
            "deploy",
            "Deploy a project to one of Forge's deploy targets: build the image here (the repo's Dockerfile, or one Forge writes) -> copy it to the machine over SSH -> prod databases next to it -> start the new version, switch once it answers -> health check from this computer -> automatic rollback if unhealthy. ONLY call this when the user explicitly asked to deploy, publish or ship (never as a side effect of other work). Refuses when no target is configured. Starts in the background and returns the deploy id: follow it with deploy_status. Env values go from the vault's prod environment to the target and are never shown.",
            json!({
                "projectId": pid.clone(),
                "target": s("target id or name (deploy_targets); omitted: the project's default target (Deploy tab)"),
                "service": s("service name; omitted: the project's frontend or main service"),
                "platform": s("artefact targets only: android | ios | linux | windows | macos | web"),
                "healthPath": s("path the health check asks (default /)"),
            }),
            &["projectId"],
        ),
        tool(
            "deploy_status",
            "A project's deploys, newest first (status: running | healthy | failed | rolled-back, step, version, URL), with the last log lines of one deploy (deployId, else the newest; secrets redacted).",
            json!({"projectId": pid.clone(), "deployId": s("one deploy (default: the newest)"), "lines": n("log lines, 0-300 (default 40)")}),
            &["projectId"],
        ),
        tool(
            "rollback",
            "Put an earlier healthy deploy's version back on its target (deployId), or the last healthy one before what serves now. Only when the user asks.",
            json!({"projectId": pid, "deployId": s("the healthy deploy to go back to (default: the one before the current)")}),
            &["projectId"],
        ),
    ]
}

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    let req = |k: &str| crate::mcp::req(a, k).map(String::from);
    let r = match name {
        "deploy_targets" => {
            let ts: Vec<Value> = db::targets(e).iter().filter(|t| t.kind != "coolify").map(target_brief).collect();
            Ok(if ts.is_empty() { json!(pipeline::NO_TARGET) } else { json!(ts) })
        }
        "deploy" => (|| {
            let p = req("projectId")?;
            if db::targets(e).is_empty() {
                return Err(pipeline::NO_TARGET.to_string());
            }
            let pid = e.project(&p)?.id;
            let a = &with_default_target(e, &pid, a);
            if start_input(a, "mcp").target.is_empty() {
                return Err(target_needed(e));
            }
            same_tree(&e.project(&p)?, a)?;
            let d = pipeline::start(e, &p, start_input(a, "mcp"))?;
            Ok(json!({"started": brief(&d), "next": format!("Call deploy_status with projectId \"{}\" (it takes a few minutes). The user sees the live log on the project's Deploy tab.", d.project_id)}))
        })(),
        "deploy_status" => (|| {
            let p = e.project(&req("projectId")?)?;
            let list = db::list(e, &p.id, 30);
            if list.is_empty() {
                return Ok(json!(format!("{} hasn't been deployed yet.", p.id)));
            }
            let one = match crate::mcp::arg(a, "deployId") {
                Some(id) => list.iter().find(|d| d.id == id).ok_or_else(|| format!("no deploy {id} of {}", p.id))?,
                None => &list[0],
            };
            let lines = a.get("lines").and_then(|v| v.as_u64()).unwrap_or(40).min(300) as usize;
            let secrets = crate::redact::known_secrets(e);
            // Forge's own summary lines only for anyone but the person, never the build's or the container's output
            // (the code may have printed anything, M10).
            let log: Vec<String> = if lines == 0 { vec![] } else { log_for_caller(e, one, lines).iter().map(|l| crate::redact::redact(l, &secrets)).collect() };
            let mut deploys: Vec<Value> = list.iter().take(10).map(brief).collect();
            for d in deploys.iter_mut() {
                if let Some(x) = d["error"].as_str() {
                    d["error"] = json!(crate::redact::redact(x, &secrets));
                }
            }
            Ok(json!({"running": pipeline::is_running(e, &p.id), "prodUrl": db::prod_url(&list), "deploys": deploys, "log": {"deploy": one.id, "lines": log}}))
        })(),
        "rollback" => (|| {
            let p = req("projectId")?;
            let d = pipeline::rollback(e, &p, crate::mcp::arg(a, "deployId"), "mcp")?;
            Ok(json!({"started": brief(&d), "next": "Follow it with deploy_status."}))
        })(),
        _ => return None,
    };
    Some(r)
}

// background ----------------------------------------------------------------------------------------------------------

/// Nothing ticks: a deploy runs on its own thread while it lasts. At start, a deploy left `running` by a Forge that
/// stopped mid-way is marked failed.
pub fn background(e: &Engine) {
    if db::recover(e) > 0 {
        e.bump();
    }
}

// CLI -----------------------------------------------------------------------------------------------------------------

/// `forge deploys [project]`: the deploy targets, or a project's deploys.
pub fn cli(cmd: &str, rest: &[&str]) -> Option<i32> {
    if cmd != "deploys" {
        return None;
    }
    let port = std::env::var("FORGE_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(crate::api::PORT);
    let c = crate::client::Client::new(port);
    if let Err(x) = c.ensure(port) {
        eprintln!("{x}");
        return Some(1);
    }
    let r = match rest.first() {
        Some(p) => c.get(&format!("/api/projects/{p}/deploys")).map(|v| {
            if let Some(u) = v["url"].as_str() {
                println!("prod: {u}");
            }
            for d in v["deploys"].as_array().into_iter().flatten() {
                println!(
                    "{:<12} {:<11} {:<24} {:<14} {}  {}",
                    d["status"].as_str().unwrap_or(""),
                    d["step"].as_str().unwrap_or(""),
                    d["version"].as_str().unwrap_or("-"),
                    d["targetName"].as_str().unwrap_or(""),
                    d["id"].as_str().unwrap_or(""),
                    d["error"].as_str().unwrap_or("")
                );
            }
            if v["deploys"].as_array().is_none_or(|x| x.is_empty()) {
                println!("Not deployed yet: Forge > the project's Deploy tab.");
            }
        }),
        None => c.get("/api/deploy-targets").map(|v| {
            for t in v["targets"].as_array().into_iter().flatten() {
                println!("{:<20} {:<24} {}", t["id"].as_str().unwrap_or(""), plan::kind_label(t["kind"].as_str().unwrap_or("")), t["host"].as_str().map(|h| format!("{}@{h}:{}", t["sshUser"].as_str().unwrap_or(""), t["sshPort"])).unwrap_or_default());
            }
            if v["targets"].as_array().is_none_or(|x| x.is_empty()) {
                println!("No deploy target yet: Forge > Deploy targets (g y).");
            }
        }),
    };
    match r {
        Ok(()) => Some(0),
        Err(x) => {
            eprintln!("{x}");
            Some(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn engine() -> (Engine, std::path::PathBuf, String) {
        let tmp = std::env::temp_dir().join(format!("forge-depx-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("shop");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("package.json"), r#"{"scripts":{"dev":"node server.js"}}"#).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        (e, tmp, p.id)
    }

    fn api(e: &Engine, m: Method, path: &str, b: Value) -> Result<Value, E> {
        let (path, q) = path.split_once('?').unwrap_or((path, ""));
        let q: BTreeMap<String, String> = q.split('&').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.into(), v.into())).collect();
        let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        route(e, &m, &seg, &q, &b).unwrap()
    }

    fn mcp(e: &Engine, name: &str, a: Value) -> Result<Value, String> {
        call(e, name, &a).unwrap()
    }

    fn wait_done(e: &Engine, id: &str) -> db::Deploy {
        let t0 = Instant::now();
        loop {
            let d = db::get(e, id).unwrap();
            if d.status != "running" || t0.elapsed() > Duration::from_secs(20) {
                return d;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// REVIEW-2 N6: a deploy allowed from a dirty tree is refused when the tree is dirty differently at its start, not
    /// only when the dirty flag changed.
    #[test]
    fn a_dirty_deploy_binds_which_changes_not_only_the_flag() {
        let (e, tmp, pid) = engine();
        let p = e.project(&pid).unwrap();
        let dir = std::path::Path::new(&p.path);
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"]).args(args).output().unwrap().status.success(), "git {args:?}");
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "one"]);
        std::fs::write(dir.join("server.js"), "console.log('a')").unwrap();
        let (commit, dirty) = crate::authority::git_state(dir);
        assert_eq!(dirty, Some(true));
        let seen = crate::authority::changes_fingerprint(dir).unwrap();
        let allowed = json!({"commit": commit, "dirty": true, "changes": seen});
        same_tree(&p, &allowed).unwrap();
        // Still dirty, other changes: an untracked file's bytes, then a tracked file's.
        std::fs::write(dir.join("server.js"), "console.log('b')").unwrap();
        assert!(same_tree(&p, &allowed).unwrap_err().contains("changed since the person allowed"));
        std::fs::write(dir.join("server.js"), "console.log('a')").unwrap();
        same_tree(&p, &allowed).unwrap();
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        assert!(same_tree(&p, &allowed).is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn an_agent_deploy_uses_the_default_target() {
        let (e, tmp, pid) = engine();
        crate::authority::set_caller(crate::authority::Caller::Window);
        api(&e, Method::Post, "/api/deploy-targets", json!({"name": "Home PC", "host": "pc.tail.ts.net"})).unwrap();
        let p = e.project(&pid).unwrap();
        let none = resolve(&e, &p, &json!({"projectId": pid})).err().unwrap();
        assert!(none.contains("home-pc") && none.contains("default target"), "{none}");
        api(&e, Method::Put, &format!("/api/projects/{pid}/deploy-settings"), json!({"targetId": "home-pc"})).unwrap();
        let r = resolve(&e, &p, &json!({"projectId": pid})).unwrap();
        assert_eq!(r.args["target"], "home-pc", "the card names the target it will use");
        assert_eq!(with_default_target(&e, &pid, &json!({"projectId": pid, "target": "other"}))["target"], "other", "a named target wins");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn targets_crud_and_refusals() {
        let (e, tmp, pid) = engine();
        assert!(route(&e, &Method::Get, &["api", "nope"], &BTreeMap::new(), &json!({})).is_none());
        assert!(call(&e, "other", &json!({})).is_none());
        assert_eq!(mcp(&e, "deploy_targets", json!({})).unwrap(), json!(pipeline::NO_TARGET));
        assert!(mcp(&e, "deploy", json!({"projectId": pid, "target": "x"})).unwrap_err().contains("No deploy target"));
        assert_eq!(api(&e, Method::Post, "/api/deploy-targets", json!({"name": "pc", "host": "-x"})).unwrap_err().0, 400);
        assert!(api(&e, Method::Post, "/api/deploy-targets", json!({"name": "c", "kind": "coolify"})).unwrap_err().1.contains("Coolify"));
        let t = api(&e, Method::Post, "/api/deploy-targets", json!({"name": "Home PC", "host": "pc.tail.ts.net", "sshUser": "ada", "domain": "apps.example.com"})).unwrap();
        assert_eq!(t["target"]["id"], "home-pc");
        let t2 = api(&e, Method::Post, "/api/deploy-targets", json!({"name": "Home PC", "kind": "artefact"})).unwrap();
        assert_eq!(t2["target"]["id"], "home-pc-2");
        let list = mcp(&e, "deploy_targets", json!({})).unwrap();
        assert_eq!(list[0]["ssh"], "ada@pc.tail.ts.net:22");
        assert_eq!(api(&e, Method::Post, "/api/deploy-targets/home-pc-2/test", json!({})).unwrap()["ok"], true);
        assert_eq!(api(&e, Method::Get, "/api/deploy-targets", json!({})).unwrap()["targets"].as_array().unwrap().len(), 2);
        // Wrong target, bad health path, unknown service: refused before anything runs.
        assert!(api(&e, Method::Post, &format!("/api/projects/{pid}/deploys"), json!({"targetId": "nope"})).unwrap_err().1.contains("no deploy target"));
        assert_eq!(api(&e, Method::Post, &format!("/api/projects/{pid}/deploys"), json!({})).unwrap_err().0, 400);
        assert!(api(&e, Method::Post, &format!("/api/projects/{pid}/deploys"), json!({"targetId": "home-pc", "healthPath": "x y"})).is_err());
        assert!(api(&e, Method::Post, &format!("/api/projects/{pid}/deploys"), json!({"targetId": "home-pc", "service": "zzz"})).unwrap_err().1.contains("no service zzz"));
        assert!(api(&e, Method::Post, &format!("/api/projects/{pid}/rollback"), json!({})).unwrap_err().1.contains("No earlier healthy"));
        assert_eq!(api(&e, Method::Get, "/api/projects/nope/deploys", json!({})).unwrap_err().0, 404);
        api(&e, Method::Delete, "/api/deploy-targets/home-pc-2", json!({})).unwrap();
        assert_eq!(api(&e, Method::Delete, "/api/deploy-targets/home-pc-2", json!({})).unwrap_err().0, 404);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn artefact_deploy_runs_fails_plainly_and_logs() {
        let (e, tmp, pid) = engine();
        api(&e, Method::Post, "/api/deploy-targets", json!({"name": "files", "kind": "artefact"})).unwrap();
        // A web app isn't a mobile/desktop app: the build is refused before any command runs.
        let r = mcp(&e, "deploy", json!({"projectId": pid, "target": "Files"})).unwrap();
        let id = r["started"]["id"].as_str().unwrap().to_string();
        assert_eq!(r["started"]["who"], "mcp");
        let d = wait_done(&e, &id);
        assert_eq!((d.status.as_str(), d.step.as_str()), ("failed", "done"));
        assert!(d.error.as_deref().unwrap().contains("no Expo, Flutter, Tauri or Electron"), "{:?}", d.error);
        let log = api(&e, Method::Get, &format!("/api/deploys/{id}/log?tail=50"), json!({})).unwrap();
        assert!(log["lines"].as_array().unwrap().iter().any(|l| l.as_str().unwrap().contains("Failed in")));
        assert_eq!(log["running"], false);
        let st = mcp(&e, "deploy_status", json!({"projectId": pid})).unwrap();
        assert_eq!(st["deploys"][0]["status"], "failed");
        assert_eq!(st["log"]["deploy"], id.as_str());
        assert!(!pipeline::is_running(&e, &pid), "the project is free again");
        assert!(e.store.events(Some(&pid), 10).iter().any(|ev| ev.kind == "deploy.failed"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn history_rollback_choice_and_redacted_status() {
        let (e, tmp, pid) = engine();
        let t = db::add_target(&e, &plan::parse_target(&json!({"name": "pc", "host": "pc"})).unwrap()).unwrap();
        let mk = |status: &str, version: &str, at: i64| {
            let id = db::new_id("dep");
            db::insert(&e, &db::NewDeploy { id: &id, project: &pid, service: "app", target: &t, step: "build", who: "dashboard", rollback_of: None }).unwrap();
            db::set_build(&e, &id, Some(&format!("shop-app:{version}")), version, None, Some("http://pc"), Some(3000));
            db::finish(&e, &id, status, None);
            e.store.with(|c| c.execute("UPDATE deploys SET started_at=? WHERE id=?", rusqlite::params![at, id])).unwrap();
            id
        };
        let a = mk("healthy", "aaa", 1000);
        let _b = mk("rolled-back", "bbb", 2000); // rolled itself back: aaa still serves
        let c = mk("healthy", "ccc", 3000);
        let list = db::list(&e, &pid, 10);
        assert_eq!(db::current(&list).unwrap().id, c);
        assert_eq!(db::healthy_before(&e, &pid, "app", &t.id, Some("ccc")).unwrap().id, a);
        let v = api(&e, Method::Get, &format!("/api/projects/{pid}/deploys"), json!({})).unwrap();
        assert_eq!((v["url"].as_str(), v["current"].as_str(), v["running"].as_bool()), (Some("http://pc"), Some(c.as_str()), Some(false)));
        // Only healthy server deploys can be gone back to.
        let failed = mk("failed", "ddd", 4000);
        assert!(api(&e, Method::Post, &format!("/api/projects/{pid}/rollback"), json!({"deployId": failed})).unwrap_err().1.contains("Only a healthy"));
        // The log an agent reads is redacted, even if a raw value reached the file.
        e.vault.set(&format!("project:{pid}"), "prod", "API_KEY", "sk-live-very-secret-1").unwrap();
        let f = pipeline::log_path(&e, &pid, &failed);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "t1 key is sk-live-very-secret-1\n").unwrap();
        let st = mcp(&e, "deploy_status", json!({"projectId": pid, "deployId": failed, "lines": 5})).unwrap();
        assert_eq!(st["log"]["lines"][0], "t1 key is [API_KEY]");
        assert_eq!(st["prodUrl"], "http://pc");
        // Built from uncommitted changes: Forge's own lines only, never what a program printed.
        let dirty = mk("failed", "aaaaaaaaaaaa-dirty-20261116-0102", 5000);
        let f = pipeline::log_path(&e, &pid, &dirty);
        std::fs::write(&f, "t1 Building the image\nt2 \u{2063}container said: planted-output-line\nt3 The build failed\n").unwrap();
        let st = mcp(&e, "deploy_status", json!({"projectId": pid, "deployId": dirty, "lines": 10})).unwrap();
        let shown = st["log"]["lines"].to_string();
        assert!(shown.contains("Building the image") && shown.contains("The build failed") && !shown.contains("planted-output-line"), "{shown}");
        // The same file through the dashboard's own route: everything for the person (marker removed), Forge's own
        // lines for anyone else; an agent never gets the raw error either (M10).
        let all = crate::api::as_window(|| api(&e, Method::Get, &format!("/api/deploys/{dirty}/log?tail=10"), json!({}))).unwrap();
        assert!(all["lines"].to_string().contains("planted-output-line") && !all["lines"].to_string().contains('\u{2063}'));
        let own = api(&e, Method::Get, &format!("/api/deploys/{dirty}/log?tail=10"), json!({})).unwrap();
        assert!(!own["lines"].to_string().contains("planted-output-line"), "{own}");
        e.store.with(|c| c.execute("UPDATE deploys SET error='planted-error-text' WHERE id=?", [&dirty])).unwrap();
        let v = api(&e, Method::Get, &format!("/api/deploys/{dirty}"), json!({})).unwrap();
        assert!(!v.to_string().contains("planted-error-text") && v["deploy"]["error"].as_str().unwrap().contains("Deploy tab"), "{v}");
        let v = crate::api::as_window(|| api(&e, Method::Get, &format!("/api/deploys/{dirty}"), json!({}))).unwrap();
        assert!(v.to_string().contains("planted-error-text"));
        assert!(!api(&e, Method::Get, &format!("/api/projects/{pid}/deploys"), json!({})).unwrap().to_string().contains("planted-error-text"));
        // Removing a target keeps the history readable.
        api(&e, Method::Delete, &format!("/api/deploy-targets/{}", t.id), json!({})).unwrap();
        let d = db::get(&e, &a).unwrap();
        assert_eq!((d.target_id, d.target_name.as_str()), (None, "pc"));
        assert!(api(&e, Method::Post, &format!("/api/projects/{pid}/rollback"), json!({"deployId": a})).unwrap_err().1.contains("removed"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn plain_html_static_site_checks_ssh_before_anything() {
        let (e, tmp, pid) = engine();
        let proj = tmp.join("shop");
        std::fs::write(proj.join("index.html"), "<h1>hi</h1>").unwrap();
        // `.invalid` never resolves (RFC 2606): ssh fails at once, no network needed.
        api(&e, Method::Post, "/api/deploy-targets", json!({"name": "site", "kind": "static", "host": "forge-test.invalid", "sshUser": "deploy"})).unwrap();
        let r = api(&e, Method::Post, &format!("/api/projects/{pid}/deploys"), json!({"targetId": "site"})).unwrap();
        let d = wait_done(&e, r["deploy"]["id"].as_str().unwrap());
        assert_eq!(d.status, "failed");
        let err = d.error.unwrap_or_default();
        if remote::ssh_bin().is_ok() {
            assert!(err.contains("deploy@forge-test.invalid:22 failed") && !err.contains("this is not one"), "{err}");
            assert!(!err.contains("authorized_keys"), "an unreachable host isn't a key problem: {err}");
            assert_eq!(d.version, None, "nothing was built or staged before SSH answered");
        }
        // The status is written a moment before the pipeline's thread lets go of the project.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while pipeline::is_running(&e, &pid) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!pipeline::is_running(&e, &pid));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn artefact_files_only_by_plain_name() {
        let (e, tmp, pid) = engine();
        let dir = pipeline::artefacts_dir(&e, &pid, "dep-1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("app.apk"), b"apk").unwrap();
        let v = api(&e, Method::Get, &format!("/api/artefacts/{pid}/dep-1/app.apk"), json!({})).unwrap();
        assert_eq!((v["name"].as_str(), v["bytes"].as_u64()), (Some("app.apk"), Some(3)));
        assert_eq!(api(&e, Method::Get, &format!("/api/artefacts/{pid}/dep-1/..%2F..%2Fforge.db"), json!({})).unwrap_err().0, 404);
        assert_eq!(api(&e, Method::Get, &format!("/api/artefacts/{pid}/../app.apk"), json!({})).unwrap_err().0, 404);
        assert!(pipeline::artefact_path(&e, &pid, "dep-1", "missing.apk").is_none());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn tools_listed_with_v2_names() {
        let names: Vec<String> = tools().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["deploy_targets", "deploy", "deploy_status", "rollback"]);
        assert!(tools()[1]["description"].as_str().unwrap().contains("ONLY call this when the user explicitly asked"));
        assert!(cli("other", &[]).is_none());
        let svc = |name: &str, fw: Option<&str>, port: Option<u16>| crate::store::Service { id: name.into(), project_id: "p".into(), name: name.into(), kind: "app".into(), command: String::new(), cwd: ".".into(), port, framework: fw.map(String::from), stack: None, internal_only: false };
        let all = vec![svc("worker", None, None), svc("api", Some("express"), Some(3000)), svc("web", Some("vite"), Some(5173))];
        assert_eq!(pipeline::pick_service(&all, None).unwrap().name, "web");
        assert_eq!(pipeline::pick_service(&all[..2], None).unwrap().name, "api");
        assert_eq!(pipeline::pick_service(&all, Some("worker")).unwrap().name, "worker");
    }
}
