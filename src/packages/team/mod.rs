//! Package `team` (PLAN-v5 §11 "Easy to join", "Keys safe"): `.forge/project.yml` (services, databases, env names,
//! base branches, pipeline: names only) written from the project and read on clone/import, join links, key sharing
//! between teammates (sealed to each Forge's X25519 key) and key expiry reminders.
//!
//!   GET  /api/team                                  this Forge's public key, expiring keys
//!   POST /api/team/join {link}                      clone, import, apply the project file
//!   POST /api/team/keys/open {blob}                 what a key share holds (names only)
//!   POST /api/team/keys/import {blob, projectId, env?}   its values into the vault
//!   PUT  /api/team/expiry {projectId, env, name, expires|null, note?}
//!   GET  /api/projects/:id/team                     project file status, expiries, environments' names
//!   POST /api/projects/:id/team/project-file        write it
//!   POST /api/projects/:id/team/apply               read it: services added, missing keys asked for
//!   GET  /api/projects/:id/team/link                its join link
//!   POST /api/projects/:id/team/share {env, to, names?}  an environment's values sealed to a teammate's key
//!
//! All routes are the person's (the window). MCP: `team_project_file`, `team_join_link`, `team_missing_keys`,
//! `team_key_expiry` (names, dates and paths only; values never reach an agent).

pub mod expiry;
pub mod join;
pub mod keys;
pub mod projectfile;
#[cfg(test)]
mod tests;

use super::{Check, Field, Kind, Migration, Package, PageHook, Routed, UiHooks};
use crate::engine::Engine;
use crate::mcp::{arg, b, s, tool};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tiny_http::Method;

pub struct Team;

/// `key_expiry_days` of the global config (default 14).
pub fn warn_days(e: &Engine) -> i64 {
    super::config::read(&super::config::global_path(e, "team")).ok().flatten().and_then(|d| d.front.get("key_expiry_days").and_then(|v| v.as_i64())).unwrap_or(14).clamp(0, 3650)
}

impl Package for Team {
    fn name(&self) -> &'static str {
        "team"
    }
    fn title(&self) -> &'static str {
        "Team"
    }
    fn summary(&self) -> &'static str {
        "`.forge/project.yml`, join links, key sharing between teammates and key expiry reminders."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn needs(&self) -> &'static [&'static str] {
        &["git"]
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "project_file", kind: Kind::Text, default: ".forge/project.yml", about: "the committed file teammates join from (relative to the repo)" },
            Field { key: "key_expiry_days", kind: Kind::Int, default: "14", about: "warn this many days before a key's expiry date" },
            Field { key: "share_keys", kind: Kind::Bool, default: "false", about: "share vault keys with teammates (sealed per person)" },
        ]
    }
    fn needs_setup(&self) -> bool {
        true
    }
    fn setup_brief(&self) -> &'static str {
        "- [ ] For each project the person works on with others, write the project file: team_project_file {projectId, write: true} (names only; it refuses anything that looks like a value).\n\
         - [ ] Ask the person whether keys are shared with teammates; save share_keys. Sharing itself is done by the person in the window (Team tab), never through you.\n\
         - [ ] Finish with package_config_set {done: true}: done means this Forge has its team key and the config validates."
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration {
            id: "1",
            sql: "CREATE TABLE IF NOT EXISTS team_imports (project_id TEXT PRIMARY KEY, hash TEXT NOT NULL, applied_at INTEGER NOT NULL);
                  CREATE TABLE IF NOT EXISTS team_key_expiry (owner TEXT NOT NULL, env TEXT NOT NULL, name TEXT NOT NULL, expires_at INTEGER NOT NULL, note TEXT, warned INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(owner, env, name));",
        }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["team_imports", "team_key_expiry"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["team_project_file", "team_join_link", "team_missing_keys", "team_key_expiry"]
    }
    fn tools(&self) -> Vec<Value> {
        let pid = s("Forge project id");
        vec![
            tool("team_project_file", "The project's .forge/project.yml (services, databases, env names per environment, base branches, pipeline: names only, never values): what is on disk vs what Forge would write now. write: true writes it from Forge's state (refused when something looks like a secret value). Commit it so teammates' Forge can run the project.", json!({"projectId": pid.clone(), "write": b("write the file now")}), &["projectId"]),
            tool("team_join_link", "A forge://join/... link for the project (its git remote, branch, project file hash and this Forge's public key). A teammate pastes it into Forge > Team > Join a project. Needs a remote and a written project file.", json!({"projectId": pid.clone()}), &["projectId"]),
            tool("team_missing_keys", "Env names the project file lists that this Forge's vault does not have yet, per environment (names only). ask: true queues them for the person (the environment the project runs in), like set_env_from_user.", json!({"projectId": pid.clone(), "ask": b("ask the person for the missing ones")}), &["projectId"]),
            tool("team_key_expiry", "Key expiry dates (rotation reminders). With name and expires (YYYY-MM-DD) sets one; expires: null clears it; without name lists the project's. Forge warns before the date and when it passes.", json!({"projectId": pid, "env": s("environment slug (default: the one the project runs in)"), "name": s("env var name"), "expires": {"type": ["string", "null"], "description": "YYYY-MM-DD, or null to clear"}, "note": s("one line: where to rotate it (never a value)")}), &["projectId"]),
        ]
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        let project = || arg(a, "projectId").ok_or_else(|| "`projectId` is required".to_string()).and_then(|id| e.project(id));
        Some(match name {
            "team_project_file" => project().and_then(|p| if a.get("write").and_then(|v| v.as_bool()) == Some(true) { projectfile::write(e, &p) } else { Ok(projectfile::status(e, &p)) }),
            "team_join_link" => project().and_then(|p| join::link_for(e, &p.id)),
            "team_missing_keys" => project().and_then(|p| match projectfile::read(e, &p) {
                None => Err(format!("{} has no project file", p.name)),
                Some((r, _)) => {
                    let m = r?;
                    let miss = projectfile::missing(e, &p, &m);
                    let mut asked = vec![];
                    if a.get("ask").and_then(|v| v.as_bool()) == Some(true) {
                        for n in miss.get(&p.run_env).and_then(|v| v.as_array()).into_iter().flatten().filter_map(|n| n.as_str()) {
                            e.ask_secret(&p.id, n, Some("Listed in the project file: a teammate has this key."));
                            asked.push(n.to_string());
                        }
                    }
                    Ok(json!({"missing": miss, "asked": asked, "runsIn": p.run_env}))
                }
            }),
            "team_key_expiry" => project().and_then(|p| {
                let env = arg(a, "env").unwrap_or(&p.run_env).to_string();
                match arg(a, "name") {
                    None => Ok(json!({"expiries": expiry::of_project(e, &p.id)})),
                    Some(n) => match a.get("expires") {
                        Some(Value::Null) => expiry::set(e, &p.id, &env, n, None, None),
                        _ => match arg(a, "expires") {
                            Some(d) => expiry::set(e, &p.id, &env, n, Some(d), arg(a, "note")),
                            None => Err("`expires` (YYYY-MM-DD, or null to clear) is required with name".into()),
                        },
                    },
                }
            }),
            _ => return None,
        })
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "team", ..] | ["api", "projects", _, "team", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, body: &Value) -> Routed {
        use Method::*;
        let st = |k: &str| body.get(k).and_then(|v| v.as_str()).filter(|x| !x.is_empty());
        let bad = |x: String| (400, x);
        let need = |k: &str| st(k).ok_or_else(|| (400, format!("`{k}` is required")));
        Some(match (m, seg) {
            (Get, ["api", "team"]) => Ok(json!({"identity": keys::identity(e), "expiring": expiry::expiring(e, warn_days(e)), "warnDays": warn_days(e)})),
            (Post, ["api", "team", "join"]) => need("link").and_then(|l| join::join(e, l, &join::git_clone).map_err(bad)),
            (Post, ["api", "team", "keys", "open"]) => need("blob").and_then(|x| keys::peek(e, x).map_err(bad)),
            (Post, ["api", "team", "keys", "import"]) => need("blob").and_then(|x| keys::import(e, x, need("projectId")?, st("env")).map_err(bad)),
            (Put, ["api", "team", "expiry"]) => (|| {
                let (p, env, n) = (need("projectId")?, need("env")?, need("name")?);
                expiry::set(e, p, env, n, st("expires"), st("note")).map_err(bad)
            })(),
            (Get, ["api", "projects", id, "team"]) => e.project(id).map_err(|x| (404, x)).map(|p| {
                let owner = e.vault_owner(&p.id);
                let envs: Vec<Value> = e.vault.envs(&owner).into_iter().map(|env| json!({"slug": env, "names": e.vault.names(&owner, &env).unwrap_or_default().into_iter().map(|n| n.name).collect::<Vec<_>>()})).collect();
                json!({"file": projectfile::status(e, &p), "expiries": expiry::of_project(e, &p.id), "envs": envs, "runsIn": p.run_env, "link": join::link_for(e, &p.id).map(|v| v["link"].clone()).unwrap_or(Value::Null), "linkProblem": join::link_for(e, &p.id).err()})
            }),
            (Post, ["api", "projects", id, "team", "project-file"]) => e.project(id).map_err(|x| (404, x)).and_then(|p| projectfile::write(e, &p).map_err(bad)),
            (Post, ["api", "projects", id, "team", "apply"]) => e.project(id).map_err(|x| (404, x)).and_then(|p| projectfile::apply(e, &p, true).map_err(bad)),
            (Get, ["api", "projects", id, "team", "link"]) => join::link_for(e, id).map_err(bad),
            (Post, ["api", "projects", id, "team", "share"]) => (|| {
                let names: Option<Vec<String>> = body.get("names").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect());
                keys::share(e, id, need("env")?, need("to")?, names.as_deref()).map_err(bad)
            })(),
            _ => return None,
        })
    }
    fn background(&self, e: &Engine) {
        let (e, job) = (e.clone(), super::job(e, "team"));
        std::thread::spawn(move || {
            let mut last_warn = 0i64;
            while job.sleep(Duration::from_secs(60)) {
                projectfile::sweep(&e);
                let now = crate::store::now();
                if now - last_warn >= 6 * 3_600_000 {
                    last_warn = now;
                    expiry::warn(&e, warn_days(&e), now);
                }
            }
        });
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[PageHook { id: "team", title: "Team" }], project_tab: Some("Team"), settings: None }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["expiring-keys"]
    }
    fn checks(&self, e: &Engine, config: &Map<String, Value>) -> Vec<Check> {
        let mut v = vec![match keys::public(e) {
            Ok(_) => Check::ok("this Forge has its team key"),
            Err(x) => Check::fail("team key", x),
        }];
        let f = config.get("project_file").and_then(|v| v.as_str()).unwrap_or("");
        v.push(if !f.is_empty() && !f.starts_with('/') && !f.contains("..") && !f.contains('\\') { Check::ok("project_file is inside the repo") } else { Check::fail("project_file", "a path inside the repo, such as .forge/project.yml") });
        v
    }
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::team::page(app, ui);
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::team::project_tab(app, ui, p);
    }
}
