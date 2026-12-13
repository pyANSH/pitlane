//! Package `automation` (PLAN-v5 §5, §11 "agent dependency updates"): Forge reacts to events on its own, through the
//! agents package. Off by default: `enabled` in the global config, or in a project's `.forge/automation.md` (which
//! wins for that project). Each event is `agent` (do it), `ask` (an offer on the project's Activity tab, done on
//! the person's click) or `off`.
//!
//! | Event | What happens |
//! | --- | --- |
//! | new project | scan; checkpoint; dotenv / secret files into the vault (envplus move); git identity per profile; a setup brief; a `setup` agent job; Make it work |
//! | service crash (core `health::subscribe`, event `crashed`) | crash report (hook) -> a `crash_fix` job on its own branch, one per service per hour; the person merges |
//! | agent finished on its branch | the worktree's checks (hook), marked ready to merge |
//! | dotenv file appears later | checkpoint, then the move into the vault |
//! | weekly (dep_updates: weekly) | a `dep_update` job on its own branch |
//!
//! Limits: agents never see secret values (briefs are scrubbed; values move into the vault without passing an
//! agent), never merge into a base branch, never deploy to production (agents' RULES). Every action is on the
//! project's timeline (`agents::record`), with its checkpoint when it has one.
//!
//!   GET  /api/automation                      settings and open offers
//!   GET  /api/automation/offers[?project=]
//!   POST /api/automation/offers/:id/do | /dismiss   (the person's)
//!   POST /api/automation/run {projectId, event: new_project | dotenv | dep_update}   (the person's)

#[cfg(test)]
mod tests;

use super::agents::{self, Actor, AgentJob, JobKind, hooks};
use super::{Field, Kind, Migration, Package, Routed, UiHooks, config};
use crate::engine::Engine;
use crate::store::Project;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tiny_http::Method;

pub struct Automation;

pub const EVENTS: &[&str] = &["new_project", "crash", "dotenv", "worktree_done", "dep_update"];
const WEEK_MS: i64 = 7 * 24 * 3600 * 1000;
/// One crash_fix job per service per hour at most.
const CRASH_COOLDOWN_MS: i64 = 3600 * 1000;

/// When each (engine data, project, service) crash was last acted on: the hour's limit holds even when two crash
/// events arrive at once (before the first job is recorded).
type Seen = std::sync::Mutex<std::collections::HashMap<(std::path::PathBuf, String, String), i64>>;
static CRASHES_SEEN: std::sync::OnceLock<Seen> = std::sync::OnceLock::new();

/// True when this crash may be acted on now (none for this service in the last hour); notes it.
fn crash_due(e: &Engine, project: &str, service: &str, now: i64) -> bool {
    let mut g = CRASHES_SEEN.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    let key = (e.data.clone(), project.to_string(), service.to_string());
    if g.get(&key).is_some_and(|t| now - t < CRASH_COOLDOWN_MS) {
        return false;
    }
    g.insert(key, now);
    true
}

/// The core health event (`health::subscribe`): a service crashed. Acted on as `on_crash` says, at most once per
/// service per hour; in a thread of its own (inline in tests).
pub fn on_health(e: &Engine, ev: &crate::health::HealthEvent) {
    if ev.kind != "crashed" || !super::installed(e, "automation") {
        return;
    }
    let Ok(p) = e.project(&ev.project) else { return };
    if mode(e, Some(&p), "crash") == "off" || !crash_due(e, &p.id, &ev.service, crate::store::now()) {
        return;
    }
    let (me, svc) = (e.clone(), ev.service.clone());
    let run = move || on_event(&me, &p, "crash", &svc, &format!("send the crash of {svc} to an agent"));
    if cfg!(test) {
        run();
    } else {
        std::thread::spawn(run);
    }
}

/// The config in effect for a project (global, the project's file on top); `None`: Forge-wide.
pub fn settings(e: &Engine, project: Option<&Project>) -> Map<String, Value> {
    let mut m = config::defaults(&Automation, "ready");
    if let Ok(Some(d)) = config::read(&config::global_path(e, "automation")) {
        m.extend(d.front);
    }
    if let Some(p) = project
        && let Ok(Some(d)) = config::read(&config::project_path(std::path::Path::new(&p.path), "automation"))
    {
        m.extend(d.front);
    }
    m
}

/// `agent`, `ask` or `off` for an event in a project (off whenever automation is off there).
pub fn mode(e: &Engine, project: Option<&Project>, event: &str) -> &'static str {
    if !super::installed(e, "automation") {
        return "off";
    }
    let s = settings(e, project);
    if s.get("enabled") != Some(&json!(true)) {
        return "off";
    }
    let key = match event {
        "new_project" => "on_new_project",
        "crash" => "on_crash",
        "dotenv" => "on_dotenv",
        "worktree_done" => "on_worktree_done",
        "dep_update" => return if s.get("dep_updates").and_then(|v| v.as_str()) == Some("weekly") { "agent" } else { "off" },
        _ => return "off",
    };
    match s.get(key).and_then(|v| v.as_str()) {
        Some("agent") => "agent",
        Some("ask") => "ask",
        _ => "off",
    }
}

fn rec(e: &Engine, p: &str, what: &str, checkpoint: Option<&str>) {
    agents::record(e, Some(p), Actor::Automation, what, checkpoint);
}

// offers ("ask") ----------------------------------------------------------------------------------------------------------

/// Records an offer (once per project, event and subject while open).
pub fn offer(e: &Engine, p: &Project, event: &str, subject: &str, what: &str) -> i64 {
    use rusqlite::OptionalExtension;
    let open: Option<i64> = e.store.with(|c| c.query_row("SELECT id FROM automation_offers WHERE project_id=? AND event=? AND subject=? AND state='open'", rusqlite::params![p.id, event, subject], |r| r.get(0)).optional()).ok().flatten();
    if let Some(id) = open {
        return id;
    }
    let id = e
        .store
        .with(|c| {
            c.execute("INSERT INTO automation_offers(project_id,event,subject,what,at,state) VALUES(?,?,?,?,?,'open')", rusqlite::params![p.id, event, subject, what, crate::store::now()])?;
            Ok(c.last_insert_rowid())
        })
        .unwrap_or(0);
    rec(e, &p.id, &format!("Offered: {what}"), None);
    id
}

pub fn offers(e: &Engine, project: Option<&str>) -> Vec<Value> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT id,project_id,event,subject,what,at FROM automation_offers WHERE state='open' AND (?1 IS NULL OR project_id=?1) ORDER BY id DESC LIMIT 200")?;
            st.query_map([project], |r| Ok(json!({"id": r.get::<_, i64>(0)?, "projectId": r.get::<_, String>(1)?, "event": r.get::<_, String>(2)?, "subject": r.get::<_, String>(3)?, "what": r.get::<_, String>(4)?, "at": r.get::<_, i64>(5)?})))?
                .collect()
        })
        .unwrap_or_default()
}

fn offer_row(e: &Engine, id: i64) -> Option<(String, String, String)> {
    use rusqlite::OptionalExtension;
    e.store.with(|c| c.query_row("SELECT project_id,event,subject FROM automation_offers WHERE id=? AND state='open'", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()).ok().flatten()
}

fn close_offer(e: &Engine, id: i64, state: &str) {
    let _ = e.store.with(|c| c.execute("UPDATE automation_offers SET state=? WHERE id=?", rusqlite::params![state, id]));
    e.bump();
}

/// The person's "Do it" on an offer.
pub fn do_offer(e: &Engine, id: i64) -> Result<Value, String> {
    let (pid, event, subject) = offer_row(e, id).ok_or("That offer is no longer open.")?;
    let p = e.project(&pid)?;
    let r = run(e, &p, &event, &subject, true)?;
    close_offer(e, id, "done");
    Ok(r)
}

pub fn dismiss_offer(e: &Engine, id: i64) -> Result<Value, String> {
    let (pid, _, _) = offer_row(e, id).ok_or("That offer is no longer open.")?;
    close_offer(e, id, "dismissed");
    agents::record(e, Some(&pid), Actor::Person, "Dismissed an automation offer", None);
    Ok(json!({"dismissed": id}))
}

// the actions -------------------------------------------------------------------------------------------------------------

/// Runs one event's action now. `person`: the person asked (from an offer or "Run now"), else automation did.
pub fn run(e: &Engine, p: &Project, event: &str, subject: &str, person: bool) -> Result<Value, String> {
    let who = if person { "person" } else { "automation" };
    match event {
        "new_project" => new_project(e, p, who),
        "dotenv" => move_env_files(e, p, if subject.is_empty() { None } else { Some(subject.split('\n').map(String::from).collect()) }).map(|(n, cp)| json!({"moved": n, "checkpoint": cp})),
        "crash" => crash(e, p, subject, who),
        "dep_update" => dep_update(e, p, who),
        _ => Err(format!("Automation has no event `{event}`.")),
    }
}

/// A checkpoint before a change (None without the checkpoints package).
fn checkpoint(e: &Engine, p: &Project, why: &str) -> Option<String> {
    hooks::checkpoints().take(e, &p.id, why).ok()
}

/// Env files on disk that can move into the vault (paths only).
pub fn movable_env_files(e: &Engine, p: &Project) -> Vec<String> {
    crate::ext::envplus::files::reqs_from(e, p, &json!("all")).into_iter().map(|r| r.rel).collect()
}

/// Moves env files into the vault after a checkpoint; the timeline line undoes it (the checkpoint, else Forge's own
/// undo of the move). Values never pass through an agent.
fn move_env_files(e: &Engine, p: &Project, only: Option<Vec<String>>) -> Result<(usize, Option<String>), String> {
    use crate::ext::envplus::files;
    let list = match only {
        Some(v) => json!(v),
        None => json!("all"),
    };
    let reqs = files::reqs_from(e, p, &list);
    if reqs.is_empty() {
        return Ok((0, None));
    }
    let cp = checkpoint(e, p, "before moving env files into the vault");
    let r = files::move_files(e, p, &reqs, &files::MoveOpts { conflicts: files::Conflicts::KeepForge, gitignore: true, source: "automation" });
    let moved: Vec<String> = r["files"].as_array().into_iter().flatten().filter(|f| f["moved"] == true).filter_map(|f| f["file"].as_str().or(f["rel"].as_str()).map(String::from)).collect();
    let n = r["files"].as_array().map(|a| a.iter().filter(|f| f["moved"] == true).count()).unwrap_or(0);
    let undo = cp.clone().or_else(|| r["op"].as_str().map(|o| format!("envmove:{o}")));
    if n > 0 {
        let names = if moved.is_empty() { String::new() } else { format!(": {}", moved.join(", ")) };
        rec(e, &p.id, &format!("Moved {n} env file{} into the vault{names}", if n == 1 { "" } else { "s" }), undo.as_deref());
    }
    Ok((n, undo))
}

/// The setup brief for a new project: what Forge found and what is left for the agent.
pub fn setup_brief(e: &Engine, p: &Project) -> String {
    let services = e.store.services(Some(&p.id));
    let mut b = format!("Forge just added the project **{}** ({}) at `{}`.\n\n", p.name, if p.stack.is_empty() { "stack not detected" } else { &p.stack }, p.path);
    if services.is_empty() {
        b.push_str("Forge's scan found nothing to run here.\n");
    } else {
        b.push_str("Forge's scan found these apps:\n");
        for s in &services {
            b.push_str(&format!("- {}: `{}`{}\n", s.name, s.command, s.port.map(|x| format!(" on port {x}")).unwrap_or_default()));
        }
    }
    b.push_str(
        "\n## What to do\n\
         - [ ] Read the repo and check the apps, commands and ports Forge found (get_manifest); fix them with propose_manifest (the person approves).\n\
         - [ ] Give apps the databases / caches they need with connect (never write a URL into a file).\n\
         - [ ] Find the env names the apps read; ask the person for missing values with set_env_from_user.\n\
         - [ ] Start the project with start and read service_logs / diagnose until every app runs.\n\
         \nDone looks like: every app running in Forge, no env file left in the folder.\n",
    );
    b
}

fn new_project(e: &Engine, p: &Project, who: &str) -> Result<Value, String> {
    // Scan and move secrets first, so nothing an agent reads later holds a value.
    let (moved, _) = move_env_files(e, p, None)?;
    crate::ext::git::fix_identity_if_wrong(e, &p.path);
    rec(e, &p.id, "Checked the git identity against your git profiles", None);
    let mut job = AgentJob::new(JobKind::Setup, Some(&p.id), &format!("Set up {}", p.name), &setup_brief(e, p));
    job.source = who.into();
    let j = agents::request_agent(e, job);
    let miw = if cfg!(test) {
        None
    } else {
        let r = crate::ext::setup::makeitwork::start(e, &p.id).ok();
        if r.is_some() {
            rec(e, &p.id, "Started Make it work", None);
        }
        r.map(|_| true)
    };
    Ok(json!({"moved": moved, "job": j.as_ref().ok().map(|j| j["id"].clone()), "jobError": j.err(), "makeItWork": miw}))
}

fn crash(e: &Engine, p: &Project, service: &str, who: &str) -> Result<Value, String> {
    let recent = agents::jobs::list(e, Some(&p.id), None, 50).into_iter().any(|j| {
        j["kind"] == "crash_fix" && j["title"].as_str().is_some_and(|t| t.contains(&format!("`{service}`"))) && (agents::jobs::ACTIVE.contains(&j["status"].as_str().unwrap_or("")) || j["status"] == "queued" || crate::store::now() - j["createdAt"].as_i64().unwrap_or(0) < CRASH_COOLDOWN_MS)
    });
    if recent {
        return Ok(json!({"skipped": "an agent already works on this crash"}));
    }
    let report = hooks::crash_reports().report(e, &p.id, service);
    let brief = format!(
        "The app `{service}` of {} crashed. Find the cause and fix it on your own branch (Forge made it for you), then restart it with Forge (restart) and check service_logs until it runs. Leave the branch ready for the person to merge.\n\n## Crash report (from Forge, secrets redacted)\n```json\n{}\n```\n",
        p.name,
        serde_json::to_string_pretty(&report).unwrap_or_default()
    );
    let mut job = AgentJob::new(JobKind::CrashFix, Some(&p.id), &format!("Fix the crash of `{service}`"), &brief);
    job.source = who.into();
    agents::request_agent(e, job)
}

fn dep_update(e: &Engine, p: &Project, who: &str) -> Result<Value, String> {
    let brief = format!(
        "Update the dependencies of {} on your own branch: patch and minor versions first, then majors one at a time where the changelog allows. Run the project's tests and start it with Forge (start, service_logs) after each step; keep what passes. Leave the branch ready with a short summary of what changed and what you left out.",
        p.name
    );
    let mut job = AgentJob::new(JobKind::DepUpdate, Some(&p.id), &format!("Update dependencies of {}", p.name), &brief);
    job.source = who.into();
    let r = agents::request_agent(e, job);
    let _ = e.store.set_setting(&format!("automation.depUpdate.{}", p.id), &json!(crate::store::now()));
    r
}

/// An agent finished on its own branch: run the worktree's checks and mark it ready to merge.
pub fn worktree_done(e: &Engine, job: &Value) {
    let (Some(pid), Some(branch)) = (job["projectId"].as_str(), job["branch"].as_str()) else { return };
    let w = hooks::worktrees();
    match w.run_checks(e, pid, branch) {
        Ok(true) => {
            let _ = w.mark_ready(e, pid, branch);
            rec(e, pid, &format!("Checks passed on {branch}: ready for you to merge"), None);
        }
        Ok(false) => rec(e, pid, &format!("Checks failed on {branch}: not ready to merge"), None),
        Err(x) => rec(e, pid, &format!("Couldn't run the checks on {branch}: {x}"), None),
    }
    agents::jobs::mark_followed_up(e, job["id"].as_str().unwrap_or(""));
}

/// Acts on an event in a project as its mode says.
fn on_event(e: &Engine, p: &Project, event: &str, subject: &str, offer_text: &str) {
    match mode(e, Some(p), event) {
        "agent" => {
            if let Err(x) = run(e, p, event, subject, false) {
                rec(e, &p.id, &format!("Automation couldn't {offer_text}: {x}"), None);
            }
        }
        "ask" => {
            offer(e, p, event, subject, offer_text);
        }
        _ => {}
    }
}

// the watch -----------------------------------------------------------------------------------------------------------------

fn setting_i64(e: &Engine, k: &str) -> Option<i64> {
    e.store.setting(k).and_then(|v| v.as_i64())
}

/// One round of the watch: new projects, env files that appeared, finished agent branches, weekly dependency
/// updates. Crashes don't wait for it: they come from the core health event ([`on_health`]).
pub fn tick(e: &Engine) {
    // New projects (the first round only notes which there are).
    let projects = e.store.projects();
    let seen: Option<Vec<String>> = e.store.setting("automation.seenProjects").and_then(|v| serde_json::from_value(v).ok());
    let ids: Vec<String> = projects.iter().map(|p| p.id.clone()).collect();
    if let Some(seen) = &seen {
        for p in projects.iter().filter(|p| !seen.contains(&p.id)) {
            on_event(e, p, "new_project", "", "set up the new project (env files into the vault, git identity, an agent, Make it work)");
        }
    }
    if seen.as_ref() != Some(&ids) {
        let _ = e.store.set_setting("automation.seenProjects", &json!(ids));
    }
    for p in &projects {
        // Env files that appeared later (each offered or moved once).
        if mode(e, Some(p), "dotenv") != "off" {
            let key = format!("automation.envSeen.{}", p.id);
            let before: Vec<String> = e.store.setting(&key).and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default();
            let now = movable_env_files(e, p);
            let fresh: Vec<String> = now.iter().filter(|f| !before.contains(f)).cloned().collect();
            if !fresh.is_empty() && seen.as_ref().is_some_and(|s| s.contains(&p.id)) {
                on_event(e, p, "dotenv", &fresh.join("\n"), &format!("move {} into the vault", fresh.join(", ")));
            }
            if now != before {
                let _ = e.store.set_setting(&key, &json!(now));
            }
        }
        // Weekly dependency updates.
        if mode(e, Some(p), "dep_update") == "agent" {
            let key = format!("automation.depUpdate.{}", p.id);
            match setting_i64(e, &key) {
                None => {
                    let _ = e.store.set_setting(&key, &json!(crate::store::now()));
                }
                Some(t) if crate::store::now() - t >= WEEK_MS => {
                    if let Err(x) = dep_update(e, p, "automation") {
                        rec(e, &p.id, &format!("Couldn't start the weekly dependency update: {x}"), None);
                    }
                }
                _ => {}
            }
        }
    }
    // Agents that finished on their own branch.
    if super::installed(e, "agents") {
        for j in agents::jobs::list(e, None, Some("done"), 100) {
            if j["followedUp"] == true || j["branch"].is_null() {
                continue;
            }
            let Some(p) = j["projectId"].as_str().and_then(|x| e.project(x).ok()) else { continue };
            match mode(e, Some(&p), "worktree_done") {
                "agent" => worktree_done(e, &j),
                "ask" => {
                    offer(e, &p, "worktree_done", j["id"].as_str().unwrap_or(""), &format!("run the checks on {} and mark it ready", j["branch"].as_str().unwrap_or("")));
                    agents::jobs::mark_followed_up(e, j["id"].as_str().unwrap_or(""));
                }
                _ => agents::jobs::mark_followed_up(e, j["id"].as_str().unwrap_or("")),
            }
        }
    }
}

impl Package for Automation {
    fn name(&self) -> &'static str {
        "automation"
    }
    fn title(&self) -> &'static str {
        "Automation"
    }
    fn summary(&self) -> &'static str {
        "New projects, crashes and dotenv files handled by agents on their own."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn needs(&self) -> &'static [&'static str] {
        &["agents"]
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "enabled", kind: Kind::Bool, default: "false", about: "automation on (a project's .forge/automation.md switches it for that project)" },
            Field { key: "on_new_project", kind: Kind::OneOf(&["agent", "ask", "off"]), default: "ask", about: "a new project: an agent sets it up, ask first, or nothing" },
            Field { key: "on_crash", kind: Kind::OneOf(&["agent", "ask", "off"]), default: "ask", about: "a service crashes" },
            Field { key: "on_dotenv", kind: Kind::OneOf(&["agent", "ask", "off"]), default: "ask", about: "a dotenv file appears on disk" },
            Field { key: "on_worktree_done", kind: Kind::OneOf(&["agent", "ask", "off"]), default: "agent", about: "an agent finished on its own branch: run its checks and mark it ready" },
            Field { key: "dep_updates", kind: Kind::OneOf(&["off", "weekly"]), default: "off", about: "a dep_update agent job every week" },
        ]
    }
    fn needs_setup(&self) -> bool {
        true
    }
    fn setup_brief(&self) -> &'static str {
        "- [ ] Ask the person which events an agent may handle on its own and which ones should ask first.\n\
         - [ ] Save on_new_project, on_crash, on_dotenv, on_worktree_done and dep_updates with package_config_set.\n\
         - [ ] Switch it on with enabled: true (globally, or in one project's config with projectId).\n\
         - [ ] Finish with package_config_set {done: true}."
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration {
            id: "1",
            sql: "CREATE TABLE IF NOT EXISTS automation_offers (id INTEGER PRIMARY KEY AUTOINCREMENT, project_id TEXT NOT NULL, event TEXT NOT NULL, subject TEXT NOT NULL, what TEXT NOT NULL, at INTEGER NOT NULL, state TEXT NOT NULL);
                  CREATE INDEX IF NOT EXISTS automation_offers_open ON automation_offers(project_id, state);",
        }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["automation_offers"]
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "automation", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
        use Method::*;
        let person = || crate::authority::require_person("do this").map_err(|x| (403, x));
        let id_of = |s: &str| s.parse::<i64>().map_err(|_| (400, "bad id".to_string()));
        Some(match (m, seg) {
            (Get, ["api", "automation"]) => Ok(json!({"settings": Value::Object(settings(e, None)), "offers": offers(e, None), "events": EVENTS})),
            (Get, ["api", "automation", "offers"]) => Ok(json!({"offers": offers(e, q.get("project").map(String::as_str))})),
            (Post, ["api", "automation", "offers", id, "do"]) => person().and_then(|_| do_offer(e, id_of(id)?).map_err(|x| (400, x))),
            (Post, ["api", "automation", "offers", id, "dismiss"]) => person().and_then(|_| dismiss_offer(e, id_of(id)?).map_err(|x| (400, x))),
            (Post, ["api", "automation", "run"]) => person().and_then(|_| {
                let p = e.project(b["projectId"].as_str().unwrap_or("")).map_err(|x| (404, x))?;
                run(e, &p, b["event"].as_str().unwrap_or(""), b["subject"].as_str().unwrap_or(""), true).map_err(|x| (400, x))
            }),
            _ => return None,
        })
    }
    fn background(&self, e: &Engine) {
        crate::health::subscribe("automation", on_health);
        let (me, job) = (e.clone(), super::job(e, "automation"));
        std::thread::spawn(move || {
            while job.sleep(Duration::from_secs(15)) {
                tick(&me);
            }
        });
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[], project_tab: None, settings: Some("Automation") }
    }
    #[cfg(feature = "ui")]
    fn settings_ui(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::agents::automation_settings(app, ui);
    }
}
