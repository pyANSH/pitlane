//! Package setup is done by an agent (T3 Code or Claude Code), Forge only keeps the config (PLAN-v5 §0.3).
//!
//! On install of a package that needs setup, Forge records a setup request (`packages.setup`, JSON) holding the brief,
//! and the window shows it: the brief's checklist, "Set up with T3 Code" / "Set up with Claude Code" ([`start_agent`],
//! `POST /api/packages/:name/setup/agent {tool}`), "Copy brief" as the fallback, and the agent job on it once one
//! took it (`job`, read live from the agents package's jobs).
//! [`request_agent_setup`] starts an agent on install when the agents package has a tool chosen for setups.

use super::Package;
use crate::engine::Engine;
use serde_json::{Value, json};

/// Hands a package's setup to an agent. Records the request (the window shows it as a checklist with "Copy brief"
/// meanwhile) and an event. HOOK: the T3 / Claude Code integration starts a thread with `brief` and the package's
/// tools here and stores its link with [`set_thread`].
pub fn request_agent_setup(e: &Engine, p: &dyn Package, project: Option<&crate::store::Project>, brief: &str) -> Value {
    let agent = crate::ext::setup::agent::preferred(e).map(|a| format!("{a:?}"));
    let req = json!({
        "package": p.name(),
        "project": project.map(|x| x.id.clone()),
        "brief": brief,
        "at": crate::store::now(),
        // Who could take it (nothing is started yet) and the thread once one does.
        "agent": agent,
        "thread": Value::Null,
    });
    let _ = e.store.with(|c| c.execute("UPDATE packages SET setup=? WHERE name=?", rusqlite::params![req.to_string(), p.name()]));
    e.store.add_event("package.setup-requested", project.map(|x| x.id.as_str()), Some(&format!("package:{}", p.name())), &format!("{} needs setting up", p.title()));
    e.bump();
    // The agents package starts a T3 thread / Claude Code session when one is chosen for setups (it records the
    // thread here with `set_thread`); otherwise the window shows the checklist.
    if let Some(job) = super::agents::request_setup(e, p, project, brief, None) {
        let mut r = request(e, p.name());
        if r.is_null() {
            r = req;
        }
        r["job"] = json!({"id": job["id"], "status": job["status"]});
        return r;
    }
    req
}

/// The open setup request of an installed package, with its checklist and the agent job on it (`job`: id, status,
/// tool, title, link, error, createdAt; null when no agent took it); null when there is none.
pub fn request(e: &Engine, name: &str) -> Value {
    let raw: Option<String> = e.store.with(|c| c.query_row("SELECT setup FROM packages WHERE name=?", [name], |r| r.get(0))).ok().flatten();
    let Some(mut v) = raw.and_then(|s| serde_json::from_str::<Value>(&s).ok()) else { return Value::Null };
    v["checklist"] = checklist(v["brief"].as_str().unwrap_or(""));
    let job = if super::installed(e, "agents") { super::agents::jobs::latest_for_package(e, name, v["at"].as_i64().unwrap_or(0)) } else { None };
    v["job"] = job.map(|j| json!({"id": j["id"], "status": j["status"], "tool": j["tool"], "title": j["title"], "link": j["link"], "thread": j["thread"], "error": j["error"], "createdAt": j["createdAt"], "updatedAt": j["updatedAt"]})).unwrap_or(Value::Null);
    v
}

/// "Set up with T3 Code / Claude Code" (the person's): starts an agent job with `tool` on the package's open setup.
/// An agent already on it is returned as it is.
pub fn start_agent(e: &Engine, p: &dyn Package, tool: &str) -> Result<Value, String> {
    let tool = super::agents::launch::Tool::parse(tool).ok_or("`tool` is t3 or claude-code")?;
    let req = request(e, p.name());
    if req.is_null() {
        return Err(format!("{} has no open setup.", p.title()));
    }
    if !super::installed(e, "agents") {
        return Err("Install the Agents package (Settings > Packages) to start T3 Code or Claude Code from Forge.".into());
    }
    if super::agents::jobs::ACTIVE.contains(&req["job"]["status"].as_str().unwrap_or("")) {
        return Ok(req["job"].clone());
    }
    let project = req["project"].as_str().map(|id| e.project(id)).transpose()?;
    super::agents::request_setup(e, p, project.as_ref(), req["brief"].as_str().unwrap_or(""), Some(tool)).ok_or_else(|| format!("Couldn't hand the setup to {}.", tool.label()))
}

/// Records the agent thread working on a setup (its link, for the window).
pub fn set_thread(e: &Engine, name: &str, thread: &str) -> Result<(), String> {
    let mut v = request(e, name);
    if v.is_null() {
        return Err(format!("{name} has no open setup"));
    }
    v["thread"] = json!(thread);
    if let Some(o) = v.as_object_mut() {
        o.remove("checklist");
    }
    e.store.with(|c| c.execute("UPDATE packages SET setup=? WHERE name=?", rusqlite::params![v.to_string(), name])).map(|_| ()).map_err(|x| x.to_string())?;
    e.bump();
    Ok(())
}

/// The setup is done (the package checked out ready).
pub fn close(e: &Engine, name: &str) {
    let _ = e.store.with(|c| c.execute("UPDATE packages SET setup=NULL WHERE name=?", [name]));
}

/// The `- [ ] step` lines of a brief (also `- [x]`, done), as `[{text, done}]`.
pub fn checklist(brief: &str) -> Value {
    json!(brief
        .lines()
        .filter_map(|l| {
            let t = l.trim_start();
            let (done, rest) = match t.strip_prefix("- [ ]") {
                Some(r) => (false, r),
                None => (true, t.strip_prefix("- [x]").or_else(|| t.strip_prefix("- [X]"))?),
            };
            Some(json!({"text": rest.trim(), "done": done}))
        })
        .collect::<Vec<_>>())
}
