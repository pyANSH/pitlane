//! Who may call what (docs/audit/FIX-PLAN.md 1.2, 1.4, 1.5). One place decides:
//!
//! - **The caller** of the request this thread serves (`Caller`): the window (the person at this computer), an agent
//!   (the agent token: `forge mcp`, the CLI, the hooks), or nobody.
//! - **The class of every HTTP route** (`route_class`): `Open`, `Agent`, `Person` or `PersonHere`. A route that is
//!   not in the table is `Person`, so a route added later is closed until someone decides otherwise.
//! - **The gate on every MCP tool** (`tool_gate`): free, an approval the person answers in the window, or refused.
//! - **Commands an agent set** (`note_command`, `command_ok`, `command_spec`): unapproved until the person approves
//!   them, the first time they would run with an environment's values.
//!
//! Enforcement: `REQUIRE_TOKEN` is the one switch. Off (observe), a request without a credential counts as an agent,
//! `Person` routes stay open to it (each one is logged) except the ones the window held before this table existed,
//! and `PersonHere` routes are refused as before. On, a caller without a credential gets 401 and an agent gets 403 on
//! every `Person` and `PersonHere` route.
// Part of this API is for the packages built on it (P2 to P5: `require_person*`, `note_command`, setup tokens).
#![allow(dead_code)]

use crate::approvals::{Action, Grant, Spec};
use crate::engine::Engine;
use crate::ext::envplus::profiles::{Hook, Safety};
use crate::store::Service;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tiny_http::Method;

/// On since 3.4.1 (the owner's window enrolled with 3.4.0): see the module comment.
pub const REQUIRE_TOKEN: bool = true;

// the caller ----------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Caller {
    /// The Forge window at this computer (a valid window credential).
    Window,
    /// A program with the agent token; `setup_run`: the token is a setup run's own (its tools only).
    Agent { setup_run: Option<String> },
    /// No credential at all.
    Nobody,
}

impl Caller {
    pub fn agent() -> Caller {
        Caller::Agent { setup_run: None }
    }
}

thread_local! {
    /// The caller of the request this thread serves now. Outside a request (background jobs, tests) an agent: what
    /// is only the person's needs a request that proved it.
    static CALLER: RefCell<Caller> = RefCell::new(Caller::agent());
}

pub fn caller() -> Caller {
    CALLER.with(|c| c.borrow().clone())
}

/// Sets the caller; returns the one before.
pub fn set_caller(c: Caller) -> Caller {
    CALLER.with(|x| std::mem::replace(&mut *x.borrow_mut(), c))
}

/// `f` runs as `c`; the caller before comes back after.
pub fn with_caller<T>(c: Caller, f: impl FnOnce() -> T) -> T {
    let before = set_caller(c);
    let r = f();
    set_caller(before);
    r
}

/// The person: at this computer's window.
pub fn is_person() -> bool {
    caller() == Caller::Window
}

/// The person at this computer's own window.
pub fn is_person_here() -> bool {
    caller() == Caller::Window
}

/// `Err` with the sentence to show unless the person asked. `what`: the action, as in "change Forge's settings".
pub fn require_person(what: &str) -> Result<(), String> {
    if is_person() { Ok(()) } else { Err(format!("Only the person can {what}, from the Forge window.")) }
}

/// `Err` with the sentence to show unless the person asked at this computer's own window.
pub fn require_person_here(what: &str) -> Result<(), String> {
    if is_person_here() { Ok(()) } else { Err(format!("Only the person at this computer can {what}, in its Forge window.")) }
}

// enforcement ---------------------------------------------------------------------------------------------------------

#[cfg(test)]
static ENFORCED_FOR_TEST: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Whether credentials and route classes are enforced for this engine (`REQUIRE_TOKEN`; tests turn it on per engine).
pub fn enforcing(e: &Engine) -> bool {
    #[cfg(test)]
    if ENFORCED_FOR_TEST.lock().unwrap().contains(&e.data) {
        return true;
    }
    let _ = e;
    REQUIRE_TOKEN
}

/// Tests: this engine enforces as if `REQUIRE_TOKEN` were on (other tests' engines are left alone).
#[cfg(test)]
pub fn enforce_for_test(e: &Engine) {
    ENFORCED_FOR_TEST.lock().unwrap().push(e.data.clone());
}

// route classes -------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteClass {
    /// Anyone, even without a credential.
    Open,
    /// An agent (the agent token) or the person.
    Agent,
    /// The person, at this computer's window or at a paired computer with `full`.
    Person,
    /// The person at this computer's own window only.
    PersonHere,
}

/// The class of a route. Not in the table: `Person`.
pub fn route_class(m: &Method, seg: &[&str], q: &BTreeMap<String, String>) -> RouteClass {
    use Method::*;
    use RouteClass::*;
    let flag = |k: &str| q.get(k).is_some_and(|v| v == "1" || v == "true");
    match (m, seg) {
        (Get, ["api", "health"]) => Open,
        // The engine's proof (anyone may ask an engine who it is) and the window's enrolment (it checks the key
        // itself). `api::handle` answers both before this table (`windowid::open_route`); classed here to match.
        (Post, ["api", "window", "hello" | "enroll"]) => Open,

        // PersonHere --------------------------------------------------------------------------------------------------
        // Backups: they hold every value.
        (_, ["api", "backup", ..]) => PersonHere,
        // The vault's encrypted backup file: every value.
        (_, ["api", "vault", "backup" | "restore"]) => PersonHere,
        // Env files: export, restore to disk, forget Forge's copy, put back, undo a move.
        (_, ["api", "env-files", "orphans", _, _]) => PersonHere,
        (_, ["api", "env-files", "undo", _]) => PersonHere,
        (Post, ["api", "bring", "undo", _]) => PersonHere,
        // Start Docker opens an app or a terminal on this computer's desktop.
        (Post, ["api", "docker", "start"]) => PersonHere,
        (Delete, ["api", "projects", _]) if flag("restoreEnvFiles") => PersonHere,
        (Post, ["api", "projects", _, "env", "export"]) => PersonHere,
        (Post, ["api", "projects", _, "env", "files", "forget"]) => PersonHere,
        (Post, ["api", "projects", _, "env", "files", "restore"]) => PersonHere,
        // Shells and terminals on this computer or through it.
        // Pairing, paired computers' permissions and alerts, relaying the window.
        // A named-person share's access code.
        (Post, ["api", "shares", _, "people", _, "reveal"]) => PersonHere,
        // The window's own credential and presence.
        (_, ["api", "window", ..]) => PersonHere,
        // Approving a command check or accepting a plan (its checks come approved): they run here with values, so a
        // paired computer's OK isn't enough (REVIEW-4 V4, as L8/M17).
        // Deleting a place for a whole family (every member's values there go). A parent change is checked in the
        // route (`PUT /api/groups/:id` with `parent`): a new name is any person's.
        (Delete, ["api", "groups", _, "places", _]) => PersonHere,
        // Trusting Forge's local certificate authority runs a command in this computer's (or Windows') trust store.
        (Post, ["api", "local-domains", "trust"]) => PersonHere,

        // Agent -------------------------------------------------------------------------------------------------------
        // Agent tools, hook reports (`forge hook`), the Windows relay's status.
        (Post, ["api", "mcp"]) => Agent,
        // Approvals: reading them (answering is the person's: `Person` below, and checked again in `approvals`).
        (Get, ["api", "approvals"] | ["api", "approvals", _]) => Agent,
        // Reads of names, states and redacted output (never values).
        (Get, ["api", "blueprints" | "bring" | "containers" | "deploy-targets" | "events" | "logs" | "ports" | "requirements" | "resources" | "settings" | "setup" | "share-targets" | "shares" | "state" | "tailscale" | "templates" | "today" | "update" | "workspaces"]) => Agent,
        (Get, ["api", "blueprints", _]) => Agent,
        // Groups with their parent, where each family runs, and the family's places (names only).
        (Get, ["api", "groups"] | ["api", "groups", _, "places"]) => Agent,
        // Packages: the list, one package, its config (names only; changes are the person's or go through MCP).
        (Get, ["api", "packages"] | ["api", "packages", _] | ["api", "packages", _, "config"]) => Agent,
        (Get, ["api", "bring", "jobs", _]) => Agent,
        (Get, ["api", "canvas", "layout", _]) => Agent,
        (Get, ["api", "code", "search"]) => Agent,
        (Get, ["api", "databases", "limits" | "sizes"]) => Agent,
        (Get, ["api", "deploys", _]) => Agent,
        (Get, ["api", "env-files"] | ["api", "env-files", "orphans"]) => Agent,
        (Get, ["api", "git", "discover" | "plan" | "profiles" | "repo"]) => Agent,
        (Get, ["api", "instances", "leftovers"]) => Agent,
        (Get, ["api", "projects", "all"]) => Agent,
        (Get, ["api", "projects", _, "compose" | "dependencies" | "deploys" | "environments" | "instances" | "make-it-work" | "manifest" | "mcp" | "preflight" | "requirements" | "runner" | "scan" | "sharing" | "worktrees"]) => Agent,
        (Get, ["api", "projects", _, "diagnose", _]) => Agent,
        // Health and crash reports (names and redacted lines only).
        (Get, ["api", "projects", _, "health"] | ["api", "crash-reports"] | ["api", "crash-reports", _]) => Agent,
        (Get, ["api", "projects", _, "env"] | ["api", "projects", _, "env", "names" | "files"]) => Agent,
        (Get, ["api", "projects", _, "environment", "status"]) => Agent,
        (Get, ["api", "projects", _, "environments", _, "profile" | "map"]) => Agent,
        (Get, ["api", "projects", _, "connections"]) => Agent,
        (Get, ["api", "services", _, "fix"]) => Agent,
        (Get, ["api", "setup", "agent-jobs" | "agent-setup" | "agents" | "doctor" | "jobs"]) => Agent,
        (Get, ["api", "setup", "agent-install", _]) => Agent,
        // Projects: import (outside the project folders asks), start, stop and restart (through the start gates),
        // open in the editor (`api::route` keeps terminals to the person). The CLI's `add`, `start`, `stop`, `open`.
        (Post, ["api", "projects"]) => Agent,
        (Post, ["api", "projects", "stop-all"]) => Agent,
        (Post, ["api", "projects", _, "open" | "restart" | "start" | "stop"]) => Agent,
        // A project's own containers per place: status, start, stop (wipe is the person's: an agent's ask is a card).
        // The setup file (forge.toml): read, read again, run a job, stop (wipe asks the person at the terminal),
        // write one (`forge init`). Allowing it to be committed stays the person's.
        (Get, ["api", "projects", _, "setup-file"]) => Agent,
        (Post, ["api", "projects", _, "setup-file", "sync"] | ["api", "projects", _, "jobs", _, "run"] | ["api", "projects", _, "down"] | ["api", "setup-file", "init"]) => Agent,
        // Finding and bringing projects (`bring_projects`; `forge bring`).
        (Post, ["api", "bring", "import" | "scan"]) => Agent,
        // Proposals the person accepts in the window, and usage an agent reports.
        (Post, ["api", "blueprints"]) => Agent,
        (Post, ["api", "projects", _, "manifest" | "plan"]) => Agent,

        // Person ------------------------------------------------------------------------------------------------------
        // "Not now" on the keys an agent asked for: an agent asks, only the person sets them aside.
        (Delete, ["api", "projects", _, "asks"]) => Person,

        // Everything else: the person's.
        _ => Person,
    }
}

/// Routes the window held before this table (the old window-only lists) that are `Person` here: still refused to
/// agents while enforcement is off, so observing never opens what was closed. Goes with observe mode.
fn held_before(m: &Method, seg: &[&str]) -> bool {
    use Method::*;
    matches!(
        (m, seg),
        (Post, ["api", "update", "auto" | "install" | "allow-again" | "dismiss"])
    )
}

/// Tests: only the person may call this route (`Person` or `PersonHere`), whatever the enforcement switch says.
#[cfg(test)]
pub fn person_only(m: &Method, seg: &[&str], q: &BTreeMap<String, String>) -> bool {
    matches!(route_class(m, seg, q), RouteClass::Person | RouteClass::PersonHere)
}

/// Refused to an agent even while enforcement is off: `PersonHere`, and what the window held before the table.
pub fn closed_while_observing(m: &Method, seg: &[&str], q: &BTreeMap<String, String>) -> bool {
    route_class(m, seg, q) == RouteClass::PersonHere || held_before(m, seg)
}

/// What happens to a request from `c` on a route of class `class`.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    /// Allowed only because enforcement is off (logged).
    Observed,
    Refuse(u16, String),
}

pub const NEEDS_CREDENTIAL: &str = "Forge needs its agent token or the Forge window for this.";
pub const PERSON_ONLY: &str = "Only the person can do this, from the Forge window.";
pub const HERE_ONLY: &str = "Only the person at this computer can do this, in its Forge window.";

pub fn admit(e: &Engine, c: &Caller, class: RouteClass, m: &Method, seg: &[&str]) -> Verdict {
    use RouteClass::*;
    let on = enforcing(e);
    match (c, class) {
        (_, Open) | (Caller::Window, _) => Verdict::Pass,
        (Caller::Nobody, _) => Verdict::Refuse(401, NEEDS_CREDENTIAL.into()),
        // A setup run's token reaches its MCP session and nothing else.
        (Caller::Agent { setup_run: Some(_) }, _) if !matches!((m, seg), (Method::Post, ["api", "mcp"])) => Verdict::Refuse(403, "A setup run's agent only uses Forge's tools.".into()),
        (Caller::Agent { .. }, Agent) => Verdict::Pass,
        (Caller::Agent { .. }, PersonHere) => Verdict::Refuse(403, HERE_ONLY.into()),
        (Caller::Agent { .. }, Person) if on || held_before(m, seg) => Verdict::Refuse(403, PERSON_ONLY.into()),
        (Caller::Agent { .. }, Person) => Verdict::Observed,
    }
}

// the agent token -----------------------------------------------------------------------------------------------------

/// The agent token's file in the data folder: owner-only, new each engine start.
pub const AGENT_TOKEN_FILE: &str = "agent.token";

pub fn agent_token_path(data: &Path) -> PathBuf {
    data.join(AGENT_TOKEN_FILE)
}

#[derive(Default)]
struct Tokens {
    agent: Option<String>,
    /// Setup runs' own tokens: token -> run id.
    setup: BTreeMap<String, String>,
}

static TOKENS: Mutex<BTreeMap<PathBuf, Tokens>> = Mutex::new(BTreeMap::new());

/// A new agent token for this engine run, written owner-only to `<data>/agent.token`.
pub fn issue_agent_token(e: &Engine) -> Result<(), String> {
    let t = crate::vault::hex(&crate::vault::random_bytes::<32>());
    let path = agent_token_path(&e.data);
    crate::api::write_owner_only(&path, t.as_bytes()).map_err(|x| format!("could not write {}: {x}", path.display()))?;
    TOKENS.lock().unwrap().entry(e.data.clone()).or_default().agent = Some(t);
    Ok(())
}

/// The agent token this engine issued (tests and in-process callers; never returned by a route).
pub fn agent_token(e: &Engine) -> Option<String> {
    TOKENS.lock().unwrap().get(&e.data).and_then(|t| t.agent.clone())
}

/// A token for one setup run's MCP session: it reaches `POST /api/mcp` only, with that run's tool set.
pub fn issue_setup_token(e: &Engine, run: &str) -> String {
    let t = crate::vault::hex(&crate::vault::random_bytes::<32>());
    TOKENS.lock().unwrap().entry(e.data.clone()).or_default().setup.insert(t.clone(), run.to_string());
    t
}

/// The run is over: its tokens stop counting.
pub fn drop_setup_tokens(e: &Engine, run: &str) {
    if let Some(t) = TOKENS.lock().unwrap().get_mut(&e.data) {
        t.setup.retain(|_, r| r != run);
    }
}

/// The agent caller a bearer token names (constant-time compare); `extra`: another accepted agent token
/// (`FORGE_TOKEN`). None: not a token this engine issued.
pub fn token_caller(e: &Engine, presented: &str, extra: Option<&str>) -> Option<Caller> {
    if presented.len() < 16 || presented.len() > 256 {
        return None;
    }
    let g = TOKENS.lock().unwrap();
    let t = g.get(&e.data);
    if t.and_then(|t| t.agent.as_deref()).is_some_and(|a| crate::vault::same_secret(a, presented)) || extra.is_some_and(|x| crate::vault::same_secret(x, presented)) {
        return Some(Caller::agent());
    }
    let mut run = None;
    for (tok, r) in t.map(|t| &t.setup).into_iter().flatten() {
        if crate::vault::same_secret(tok, presented) {
            run = Some(r.clone());
        }
    }
    run.map(|r| Caller::Agent { setup_run: Some(r) })
}

// commands an agent set -----------------------------------------------------------------------------------------------

fn sha256_hex(b: &[u8]) -> String {
    crate::vault::hex(ring::digest::digest(&ring::digest::SHA256, b).as_ref())
}

/// What a command approval is for: the command and the folder it runs in.
pub fn command_hash(s: &Service) -> String {
    sha256_hex(format!("{}\0{}", s.command, s.cwd).as_bytes())
}

fn cmd_key(s: &Service) -> String {
    format!("cmdok.{}", s.id)
}

/// An environment's own command for a service (its override) has its own record (L4): approving one doesn't
/// un-approve the other.
fn cmd_key_env(s: &Service, env: &str) -> String {
    format!("cmdok.{}@{env}", s.id)
}

/// Who changed it counts as the person only at this computer's own window (L8, M17).
fn by_person_here(by_person: bool) -> bool {
    by_person
}

/// A record: the person's (approved, the hash) or an agent's (`{"unapproved": hash, "by": who}`).
fn record(e: &Engine, key: &str, h: &str, by_person: bool) {
    record_in(&e.store, key, h, by_person)
}

fn record_in(store: &crate::store::Store, key: &str, h: &str, by_person: bool) {
    let v = if by_person_here(by_person) {
        json!(h)
    } else if store.setting(key).is_some_and(|v| v.as_str() == Some(h)) {
        // An agent call that changed nothing leaves an approved command approved.
        return;
    } else {
        let by: String = match caller() {
            Caller::Window => "window".into(),
            _ => "agent".into(),
        };
        json!({"unapproved": h, "by": by})
    };
    let _ = store.set_setting(key, &v);
}

/// The setting that says every command and setup step has a record of its own (REVIEW-2 N8, written once by
/// `baseline_records` at the engine's start): from then on, no record means not approved.
pub const BASELINE: &str = "cmdok.baseline";

/// A record says this hash may run: exactly it (the person's), or what the person's own action found (`{"found":
/// hash}`); before the baseline also none (Forge found it, or it was set before this check existed). After the
/// baseline (N8) no record is not approved: the first start with values asks.
fn record_ok(store: &crate::store::Store, v: Option<Value>, h: &str) -> bool {
    match v {
        None | Some(Value::Null) => store.setting(BASELINE).is_none(),
        Some(Value::String(x)) => x == h,
        Some(Value::Object(m)) => m.get("found").and_then(|x| x.as_str()) == Some(h),
        Some(_) => false,
    }
}

/// A service row was made, or its command or folder changed, by whatever path (`Store::upsert_service`: detection,
/// agent setup, a manifest, an instance): after the baseline it gets a record at once (N8), so no path leaves a
/// command unrecorded. The person's action marks it found (approved, but never taken for the person's own approval of
/// an instance's copy, `copy_approvals`); anyone else's is unapproved until the person allows it.
pub(crate) fn note_service_row(store: &crate::store::Store, s: &Service) {
    if store.setting(BASELINE).is_none() {
        return;
    }
    let (key, h) = (cmd_key(s), command_hash(s));
    if by_person_here(is_person()) {
        match store.setting(&key) {
            // Never clears an agent's record (REVIEW-3 T2, T7): only the person's own typed command (`note_command`)
            // or an approval card does. A changed command stays unapproved, now for its new hash.
            Some(Value::Object(m)) if m.contains_key("unapproved") => {
                if m.get("unapproved").and_then(|x| x.as_str()) != Some(&*h) {
                    let by = m.get("by").cloned().unwrap_or(json!("agent"));
                    let _ = store.set_setting(&key, &json!({"unapproved": h, "by": by}));
                }
            }
            v if v.as_ref().is_none_or(|v| v.as_str() != Some(&*h)) => {
                let _ = store.set_setting(&key, &json!({"found": h}));
            }
            _ => {}
        }
    } else {
        record_in(store, &key, &h, false);
    }
}

/// Once, at the first start of a version with N8: every service's command, every environment's own command and every
/// setup step that has no record yet gets one saying it is approved (what "no record" meant until now), then the
/// baseline is set and no record means not approved. Returns how many records were written.
pub fn baseline_records(e: &Engine) -> usize {
    if e.store.setting(BASELINE).is_some() {
        return 0;
    }
    let mut n = 0;
    let mut put = |key: String, h: String| {
        if e.store.setting(&key).is_none() {
            let _ = e.store.set_setting(&key, &json!(h));
            n += 1;
        }
    };
    for p in e.store.projects() {
        let svcs = e.store.services(Some(&p.id));
        let envs: Vec<String> = e
            .store
            .with(|c| {
                let mut st = c.prepare("SELECT env FROM env_profiles WHERE project_id=?1 UNION SELECT env FROM service_env WHERE service_id IN (SELECT id FROM services WHERE project_id=?1)")?;
                st.query_map([&p.id], |r| r.get::<_, String>(0))?.collect()
            })
            .unwrap_or_default();
        for s in &svcs {
            put(cmd_key(s), command_hash(s));
            for env in &envs {
                if let Some(c) = crate::ext::envplus::profiles::service_env(e, &s.id, env).command {
                    let over = Service { command: c, ..s.clone() };
                    put(cmd_key_env(s, env), command_hash(&over));
                }
            }
        }
        for env in &envs {
            for h in crate::ext::envplus::profiles::profile(e, &p.id, env).hooks {
                put(hook_key(&p.id, env, &h.name), hook_hash(env, &h, &service_cwd(e, &p.id, &h.service)));
            }
        }
    }
    let _ = e.store.set_setting(BASELINE, &json!(crate::store::now()));
    if n > 0 {
        e.store.add_event("authority.baseline", None, None, &format!("Forge recorded the {n} commands and setup steps it already had as approved; from now on a command or setup step without a record asks before it runs with values."));
    }
    n
}

/// A service's command or folder was set or changed: by the person, it is approved; by an agent, it is unapproved
/// until the person approves it (the first start that gives it values asks). Call it when the command or folder
/// changed, or the service is new; an agent call that changed nothing leaves an approved command approved.
pub fn note_command(e: &Engine, s: &Service, by_person: bool) {
    record(e, &cmd_key(s), &command_hash(s), by_person);
}

/// `note_command` for an environment's own command (`s.command` is that command).
pub fn note_command_env(e: &Engine, s: &Service, env: &str, by_person: bool) {
    record(e, &cmd_key_env(s, env), &command_hash(s), by_person);
}

/// The service's command may run with values: no record (Forge found it, or the person set it before this check
/// existed), or the record is this exact command and folder.
pub fn command_ok(e: &Engine, s: &Service) -> bool {
    record_ok(&e.store, e.store.setting(&cmd_key(s)), &command_hash(s))
}

/// `command_ok` for what runs in `env`: `over` when `s.command` is that environment's own command. An override with
/// no record of its own is judged by the service's record (how it was kept before L4).
pub fn command_ok_in(e: &Engine, s: &Service, env: &str, over: bool) -> bool {
    let h = command_hash(s);
    if over && let Some(v) = e.store.setting(&cmd_key_env(s, env)) {
        return record_ok(&e.store, Some(v), &h);
    }
    record_ok(&e.store, e.store.setting(&cmd_key(s)), &h)
}

/// The approval to ask for before `s`'s command runs with values (`old`: the command it replaced, when known). On
/// Allow the command is approved (setting `cmdok.<service id>`); the caller runs nothing itself (`Action::None`).
pub fn command_spec(e: &Engine, s: &Service, old: Option<&str>) -> Spec {
    commands_spec(e, &[(s.clone(), None)], old)
}

/// One card for what a start in `env` would run with values: each service with the command that runs there, and
/// whether that is the environment's own command.
pub fn command_spec_in(e: &Engine, ss: &[(Service, bool)], env: &str) -> Spec {
    commands_spec(e, &ss.iter().map(|(s, over)| (s.clone(), over.then(|| env.to_string()))).collect::<Vec<_>>(), None)
}

/// One card for several commands: (service with the command that runs, the environment whose own command it is).
fn commands_spec(e: &Engine, ss: &[(Service, Option<String>)], old: Option<&str>) -> Spec {
    let project = ss.first().map(|s| s.0.project_id.clone()).unwrap_or_default();
    let pname = e.project(&project).map(|p| p.name).unwrap_or_else(|_| project.clone());
    let names: Vec<&str> = ss.iter().map(|s| s.0.name.as_str()).collect();
    let mut sp = Spec::new("command", &format!("run {} with its environment's values, using a command an agent set", names.join(", ")));
    sp.project = Some(project);
    sp.target = names.join(",");
    // The command gets the environment's values: only the person at this computer answers (M17).
    sp.here_only = true;
    for (s, env) in ss {
        let own = env.as_deref().map(|x| format!(", {x}'s own command")).unwrap_or_default();
        sp.lines.push(format!("{pname} · {}: {} (in {}{own})", s.name, s.command, s.cwd));
        let key = env.as_deref().map(|x| cmd_key_env(s, x)).unwrap_or_else(|| cmd_key(s));
        sp.grant.push(Grant { setting: key, value: json!(command_hash(s)) });
    }
    if let Some(o) = old {
        sp.lines.push(format!("was: {o}"));
    }
    sp
}

// setup steps (hooks) an agent set ------------------------------------------------------------------------------------

fn hook_key(pid: &str, env: &str, name: &str) -> String {
    format!("hookok.{pid}/{env}/{name}")
}

/// What a hook approval is for: the environment, the service it runs as, that service's folder and the command
/// (not the project: a worktree instance's copy of an approved hook stays approved).
pub fn hook_hash(env: &str, h: &Hook, cwd: &str) -> String {
    sha256_hex(format!("{env}\0{}\0{cwd}\0{}", h.service, h.command).as_bytes())
}

fn service_cwd(e: &Engine, pid: &str, service: &str) -> String {
    e.store.services(Some(pid)).into_iter().find(|s| s.name == service).map(|s| s.cwd).unwrap_or_default()
}

/// An environment's setup steps were set: the person's are approved; an agent's (or a paired computer's) wait for
/// the person, once per content (the start that would run them with values asks). One that is the same as an
/// approved one stays approved.
pub fn note_hooks(e: &Engine, pid: &str, env: &str, hooks: &[Hook], by_person: bool) {
    for h in hooks {
        record(e, &hook_key(pid, env, &h.name), &hook_hash(env, h, &service_cwd(e, pid, &h.service)), by_person);
    }
}

/// The hook may run with the environment's values (as `command_ok`).
pub fn hook_ok(e: &Engine, pid: &str, env: &str, h: &Hook) -> bool {
    record_ok(&e.store, e.store.setting(&hook_key(pid, env, &h.name)), &hook_hash(env, h, &service_cwd(e, pid, &h.service)))
}

/// The approval to ask for before setup steps an agent set run with `env`'s values. On Allow they are approved (by
/// hash); the start runs again.
pub fn hooks_spec(e: &Engine, pid: &str, env: &str, hooks: &[Hook]) -> Spec {
    let pname = e.project(pid).map(|p| p.name).unwrap_or_else(|_| pid.to_string());
    let names: Vec<&str> = hooks.iter().map(|h| h.name.as_str()).collect();
    let mut sp = Spec::new("command", &format!("run the setup step{} {} of {pname} with {env}'s values, set by an agent", if hooks.len() == 1 { "" } else { "s" }, names.join(", ")));
    sp.project = Some(pid.to_string());
    sp.target = format!("hooks:{env}:{}", names.join(","));
    sp.here_only = true;
    for h in hooks {
        let cwd = service_cwd(e, pid, &h.service);
        sp.lines.push(format!("{pname} · {env} · {} (as {}): {} (in {cwd})", h.name, h.service, h.command));
        sp.grant.push(Grant { setting: hook_key(pid, env, &h.name), value: json!(hook_hash(env, h, &cwd)) });
    }
    sp
}

/// A worktree instance runs its parent's commands and setup steps: it carries their approval records (H2), so an
/// unapproved command copied to the instance stays unapproved. The instance's own approval of the same content is
/// kept (the person allowed exactly that command there).
pub fn copy_approvals(e: &Engine, parent: &str, inst: &str, services: &[(String, String)]) {
    let mut pairs: Vec<(String, String)> = services.iter().map(|(from, to)| (format!("cmdok.{from}"), format!("cmdok.{to}"))).collect();
    pairs.push((format!("hookok.{parent}/"), format!("hookok.{inst}/")));
    for (from, to) in pairs {
        // Every key of `from` (exact, `@env` or `/...`), and the instance's own under `to`.
        let list = |pre: &str| -> Vec<(String, Value)> {
            e.store
                .with(|c| {
                    let mut st = c.prepare("SELECT key, value FROM settings WHERE key=?1 OR substr(key, 1, length(?1) + 1) = ?1 || '@' OR (substr(?1, -1) = '/' AND substr(key, 1, length(?1)) = ?1)")?;
                    st.query_map([pre], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>, _>>()
                })
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(k, v)| serde_json::from_str(&v).ok().map(|v| (k, v)))
                .collect()
        };
        let theirs = list(&from);
        let mine = list(&to);
        for (k, _) in &mine {
            let tail = &k[to.len()..];
            if !theirs.iter().any(|(x, _)| &x[from.len()..] == tail) {
                let _ = e.store.delete_setting(k);
            }
        }
        for (k, v) in &theirs {
            let key = format!("{to}{}", &k[from.len()..]);
            let own = mine.iter().find(|(x, _)| *x == key).map(|x| &x.1);
            // Kept: the instance's approval of exactly the hash the parent's record holds unapproved.
            let keep = matches!((own, v.get("unapproved").and_then(|h| h.as_str())), (Some(Value::String(a)), Some(h)) if a == h);
            if !keep && own != Some(v) {
                let _ = e.store.set_setting(&key, v);
            }
        }
    }
}

// the tool gate -------------------------------------------------------------------------------------------------------

pub enum ToolGate {
    Free,
    Ask(Box<Spec>),
    Refuse(String),
}

/// How each tool is gated. Every tool in `tools/list` has an entry here (a test fails when one has none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    /// No ask (reads; changes an agent may make; those whose own code asks the person).
    Free,
    /// Starts services: free in a local environment with approved commands; asks for a shared environment every
    /// time and for an agent-set command once; a production environment is refused by the engine itself.
    Start,
    /// Starts every project of a group (each as `Start`).
    Group,
    /// `share`: `internal` free, every other kind asks.
    Share,
    /// `deploy`: asks, showing target, commit and whether the tree has uncommitted changes.
    Deploy,
    /// `rollback`: asks.
    Rollback,
    /// `add_project`: free inside the project folders, asks outside them.
    AddProject,
    /// `environment_map`: reads and picks free; apply free in a local environment without copies, else asks.
    EnvMap,
    /// `package_install` / `package_uninstall`: asks (`packages::gate`).
    Package,
    /// `cleanup_run`: asks, listing what goes and its size (`packages::cleanup::gate`).
    Cleanup,
    /// The worktrees package's tools: merge and remove ask (`packages::worktrees::gate`).
    Worktree,
    /// `agent_job`: an agent starting another agent asks (`packages::agents::jobs::gate`).
    AgentJob,
    /// `pipeline_run`: asks (`packages::pipelines::gate`).
    PipelineRun,
}

pub fn tool_rule(name: &str) -> Option<Rule> {
    use Rule::*;
    Some(match name {
        // Reads.
        "code_outline" | "code_search" | "database_sizes" | "deploy_status" | "deploy_targets" | "diagnose" | "env_files" | "env_names" | "export_compose" | "find_projects" | "get_blueprint" | "get_canvas" | "get_manifest" | "list_groups" | "list_instances" | "list_projects" | "list_templates" | "list_workspaces" | "logs_search" | "more" | "requirements" | "service_logs" | "setup_progress" | "share_targets" | "wait_approval" => Free,
        // Changes an agent may make. Commands it sets are marked unapproved (`note_command`) and ask at start.
        "add_environment" | "add_service" | "bring_projects" | "group_places" | "check_install" | "close_share" | "code_index" | "connect" | "create_instance" | "environment_profile" | "import_env" | "link_services" | "move_env_files" | "new_project" | "project_dependencies" | "propose_blueprint" | "propose_manifest" | "report_connections" | "stop" | "stop_all" | "stop_group" | "update_service" => Free,
        // Asks the person on its own (a masked box, an env file put back, a restore they accept in the window).
        "request_env_restore" | "set_env_from_user" => Free,
        // Health (core): reads.
        "status" | "crash_report" => Free,
        // Checkpoints: taking and reading them is free; `go_back` asks the person itself (`checkpoints::ask_spec`),
        // its `preview` doesn't.
        "checkpoint" | "checkpoints" | "go_back" => Free,
        "make_it_work" | "restart" | "start" | "switch_environment" => Start,
        "start_group" => Group,
        "share" => Share,
        "deploy" => Deploy,
        "rollback" => Rollback,
        "add_project" => AddProject,
        "environment_map" => EnvMap,
        // The package manager: reads and the config an agent saves after setting a package up are free (validated);
        // installing and uninstalling ask the person.
        "packages" | "package_config_get" | "package_doc" | "package_config_set" | "package_search" => Free,
        "package_install" | "package_uninstall" => Package,
        // Packages `git` and `git-insights`: reads, and sync / PR / clone an agent may do (never a force-push; tokens stay in the vault).
        "git_status" | "git_accounts" | "commit_stats" | "git_sync" | "git_pr" | "git_clone" => Free,
        // Asks the person on its own, with the plan in the card (`packages::git::setup_apply`).
        "git_setup_apply" => Free,
        // Packages security and cleanup: reads (findings never hold values); removing things asks.
        "security_scan" | "cleanup_preview" => Free,
        "cleanup_run" => Cleanup,
        "worktree_new" | "worktrees" | "worktree_check" | "worktree_merge" | "worktree_remove" => Worktree,
        // Agents package: reads free, starting an agent job asks.
        "agent_jobs" | "activity" => Free,
        "agent_job" => AgentJob,
        // Packages built in v5 (phone, team, pipelines): reads and proposals free, runs ask.
        "phone_status" | "phone_test_alert" | "team_project_file" | "team_join_link" | "team_missing_keys" | "team_key_expiry" | "pipeline_get" | "pipeline_propose" | "pipeline_runs" => Free,
        "pipeline_run" => PipelineRun,
        _ => return None,
    })
}

/// The gate for an MCP tool call (`mcp::call` asks once, at its top). The person passes.
pub fn tool_gate(e: &Engine, name: &str, a: &Value) -> ToolGate {
    if is_person() {
        return ToolGate::Free;
    }
    let Some(rule) = tool_rule(name) else { return ToolGate::Refuse(format!("unknown tool {name}")) };
    let gate = match rule {
        Rule::Free => ToolGate::Free,
        // The whole family's switch: each member as its own switch would be.
        Rule::Start if name == "switch_environment" && arg(a, "projectId").is_none() && arg(a, "groupId").is_some() => group_gate(e, arg(a, "groupId").unwrap_or(""), arg(a, "environment")),
        Rule::Start => {
            let env = if matches!(name, "start" | "switch_environment") { arg(a, "environment") } else { None };
            match arg(a, "projectId") {
                // A restart runs where the project runs now; the rest where a start would (`Engine::start_env`).
                Some(p) => start_gate(e, p, arg(a, "service").filter(|_| name != "switch_environment"), env, name == "restart"),
                None => ToolGate::Free,
            }
        }
        Rule::Group => group_gate(e, arg(a, "groupId").unwrap_or(""), None),
        Rule::Share => share_gate(e, a),
        Rule::Deploy => deploy_gate(e, a),
        Rule::Rollback => match arg(a, "projectId").and_then(|p| e.project(p).ok()) {
            Some(p) => {
                let mut sp = Spec::new("deploy", &format!("roll back {}", p.name));
                sp.project = Some(p.id.clone());
                sp.target = format!("rollback:{}", arg(a, "deployId").unwrap_or(""));
                sp.here_only = true;
                sp.lines.push(format!("{} · back to {}", p.name, arg(a, "deployId").map(|d| format!("deploy {d}")).unwrap_or_else(|| "the deploy before the current one".into())));
                ToolGate::Ask(Box::new(sp))
            }
            None => ToolGate::Free,
        },
        Rule::AddProject => add_project_gate(e, arg(a, "path").unwrap_or("")),
        Rule::EnvMap => crate::ext::envplus::resmap::gate(e, a),
        Rule::Package => crate::packages::gate(e, name, a),
        Rule::Cleanup => crate::packages::cleanup::gate(e, a),
        Rule::Worktree => crate::packages::worktrees::gate(e, name, a),
        Rule::AgentJob => crate::packages::agents::jobs::gate(e, a),
        Rule::PipelineRun => crate::packages::pipelines::gate(e, a),
    };
    match gate {
        ToolGate::Ask(mut sp) => {
            if matches!(sp.action, Action::None) {
                sp.action = Action::Tool { name: name.to_string(), args: a.clone() };
            }
            sp.recheck = Some(recheck_tool);
            ToolGate::Ask(sp)
        }
        g => g,
    }
}

/// The tool gate again for a held tool call (as an agent): what the card would show now (`Spec::recheck`).
pub fn recheck_tool(e: &Engine, a: &Action) -> Result<Option<Spec>, String> {
    let Action::Tool { name, args } = a else { return Ok(None) };
    match with_caller(Caller::agent(), || tool_gate(e, name, args)) {
        ToolGate::Free => Ok(None),
        ToolGate::Ask(sp) => Ok(Some(*sp)),
        ToolGate::Refuse(m) => Err(m),
    }
}

fn arg<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty())
}

/// Whether the service's process gets any value from the vault in `env`: its group, project and service layers with
/// the environment's bases, and a worktree instance's parent's (what `Engine::env_for` gives it). Unknown (the vault
/// can't be read): yes.
pub fn gets_values(e: &Engine, p: &crate::store::Project, service_id: &str, env: &str) -> bool {
    crate::ext::envplus::layers::layered_values(e, p, service_id, env).map(|v| !v.is_empty()).unwrap_or(true)
}

/// The card for a start in a shared environment (the tool gate's, and the engine's own `shared_guard`, so the two
/// are one approval).
pub fn shared_spec(e: &Engine, p: &crate::store::Project, env: &str, service: Option<&str>) -> Spec {
    let label = e.env_label(p, env);
    let mut sp = Spec::new("start", &format!("start {}{} in {label}", p.name, service.map(|s| format!(" ({s})")).unwrap_or_default()));
    sp.project = Some(p.id.clone());
    sp.target = format!("{env}:{}", service.unwrap_or(""));
    sp.lines.push(format!("{} · {label} is a shared environment: its values are real", p.name));
    // What else Allow starts: the projects it needs first, each in its environment and how careful Forge is there.
    for (name, envn, safety) in crate::deps::also_starts(e, p, env) {
        sp.lines.push(format!("Needs {name}: Forge starts it first in {envn} ({safety}) unless it runs"));
    }
    sp
}

/// `Start`: one project (or one service), in `env` (default: where the engine would start it, or, `restart`, where
/// it runs now).
fn start_gate(e: &Engine, pid: &str, service: Option<&str>, env: Option<&str>, restart: bool) -> ToolGate {
    let Ok(p) = e.project(pid) else { return ToolGate::Free };
    let env = if restart { p.run_env.clone() } else { e.start_env(&p, env) };
    match crate::ext::envplus::profiles::safety(e, &p.id, &env) {
        // Window only, with confirm: the engine's production guard refuses it and says so.
        Safety::Production => ToolGate::Free,
        Safety::Shared => ToolGate::Ask(Box::new(shared_spec(e, &p, &env, service))),
        Safety::Local => {
            let mut unapproved: Vec<(Service, Option<String>)> = vec![];
            for s in e.store.services(Some(&p.id)).into_iter().filter(|s| service.is_none_or(|x| s.name == x || s.id == x)) {
                let o = crate::ext::envplus::profiles::service_env(e, &s.id, &env);
                if service.is_none() && !o.enabled {
                    continue;
                }
                let over = o.command.is_some();
                let mut eff = s;
                if let Some(c) = o.command {
                    eff.command = c;
                }
                if !command_ok_in(e, &eff, &env, over) && gets_values(e, &p, &eff.id, &env) {
                    unapproved.push((eff, over.then(|| env.clone())));
                }
            }
            if unapproved.is_empty() { ToolGate::Free } else { ToolGate::Ask(Box::new(commands_spec(e, &unapproved, None))) }
        }
    }
}

/// Every project of a group's family (its parent too) as its own start would be; `env`: a switch there.
fn group_gate(e: &Engine, gid: &str, env: Option<&str>) -> ToolGate {
    let mut asks: Vec<Box<Spec>> = vec![];
    for p in crate::ext::envplus::family::members_of(e, gid) {
        match start_gate(e, &p.id, None, env, false) {
            ToolGate::Ask(sp) => asks.push(sp),
            ToolGate::Refuse(m) => return ToolGate::Refuse(m),
            ToolGate::Free => {}
        }
    }
    if asks.is_empty() {
        return ToolGate::Free;
    }
    let mut sp = Spec::new("start", &format!("start the group {gid}"));
    sp.target = format!("group:{gid}");
    for a in asks {
        let a = *a;
        sp.here_only |= a.here_only;
        sp.lines.push(a.title);
        sp.lines.extend(a.lines);
        sp.grant.extend(a.grant);
    }
    ToolGate::Ask(Box::new(sp))
}

fn share_gate(e: &Engine, a: &Value) -> ToolGate {
    let kind = arg(a, "kind").unwrap_or("");
    if kind == "internal" {
        return ToolGate::Free;
    }
    // A missing or unknown kind is refused here, before any card: otherwise the person was asked to allow "a public
    // link" for a call that then failed on Allow (Phase 4: an agent sent `mode` instead of `kind`).
    if !matches!(kind, "external" | "person") {
        return ToolGate::Refuse(format!("share: `kind` must be internal, external or person (got {})", if kind.is_empty() { "none".to_string() } else { format!("`{}`", kind.chars().take(30).collect::<String>()) }));
    }
    let Some(p) = arg(a, "projectId").and_then(|p| e.project(p).ok()) else { return ToolGate::Free };
    let mut svcs: Vec<String> = a.get("services").and_then(|v| v.as_array()).map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    if let Some(s) = arg(a, "service") {
        svcs.insert(0, s.to_string());
    }
    let hours = a.get("hours").and_then(|v| v.as_f64()).unwrap_or(1.0);
    let span = if hours == 1.0 { "1 hour".to_string() } else { format!("{hours} hours") };
    let what = if svcs.is_empty() { p.name.clone() } else { svcs.join(", ") };
    let title = match kind {
        "person" => format!("share {what} with {} for {span}", arg(a, "recipient").unwrap_or("someone")),
        _ => format!("share {what} on a public link for {span}"),
    };
    let mut sp = Spec::new("share", &title);
    sp.project = Some(p.id.clone());
    // The app (and what it reads with its values) leaves this computer: only the person here answers (M17).
    sp.here_only = true;
    sp.target = format!("{kind}:{}", svcs.join(","));
    let all = e.store.services(Some(&p.id));
    for s in &svcs {
        let port = all.iter().find(|x| &x.name == s).and_then(|x| x.port).map(|x| format!(" on port {x}")).unwrap_or_default();
        sp.lines.push(format!("{} · {s}{port}", p.name));
    }
    if svcs.is_empty() {
        sp.lines.push(p.name.clone());
    }
    ToolGate::Ask(Box::new(sp))
}

/// The project's commit (full) and whether its tree has uncommitted changes (git with the repo's program-naming
/// config neutralised). A deploy's approval holds both and the deploy is refused when they differ (M10).
pub(crate) fn git_state(dir: &Path) -> (String, Option<bool>) {
    let git = |args: &[&str]| {
        let mut c = std::process::Command::new("git");
        c.arg("-C").arg(dir).args(crate::ext::git::safe_git_args(dir)).args(args);
        crate::supervisor::run_capture(&mut c, std::time::Duration::from_secs(10)).ok().filter(|(code, _)| *code == 0).map(|(_, out)| out)
    };
    let commit = git(&["rev-parse", "HEAD"]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into());
    let dirty = git(&["status", "--porcelain"]).map(|s| !s.trim().is_empty());
    (commit, dirty)
}

/// What the uncommitted changes are (REVIEW-2 N6): a SHA-256 over the diff against the commit (binary too) and every
/// untracked, not-ignored file's name and bytes (a file past 8 MB by its size), so a tree that was dirty at the ask
/// and is dirty differently at the click (or at the deploy's start) reads differently. None when git can't say.
pub(crate) fn changes_fingerprint(dir: &Path) -> Option<String> {
    const BIG: u64 = 8 << 20;
    let git = |args: &[&str]| {
        let mut c = std::process::Command::new("git");
        c.arg("-C").arg(dir).args(crate::ext::git::safe_git_args(dir)).args(args);
        crate::supervisor::run_capture(&mut c, std::time::Duration::from_secs(20)).ok().filter(|(code, _)| *code == 0).map(|(_, out)| out)
    };
    let mut h = ring::digest::Context::new(&ring::digest::SHA256);
    h.update(git(&["diff", "HEAD", "--binary", "--no-ext-diff", "--no-textconv", "--no-color"])?.as_bytes());
    let untracked = git(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    for name in untracked.split('\0').filter(|n| !n.is_empty()) {
        h.update(b"\0untracked\0");
        h.update(name.as_bytes());
        let path = dir.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && m.len() <= BIG => h.update(&std::fs::read(&path).unwrap_or_default()),
            Ok(m) => h.update(format!("\0{}\0{:?}", m.len(), m.modified().ok()).as_bytes()),
            Err(_) => h.update(b"\0gone"),
        }
    }
    Some(crate::vault::hex(h.finish().as_ref()))
}

/// The card is built from what the deploy will use (H4): the target `start_input` resolves (`targetId`, then
/// `target`), the service it picks, the platform and health path; the action holds the resolved target's id.
fn deploy_gate(e: &Engine, a: &Value) -> ToolGate {
    let Some(p) = arg(a, "projectId").and_then(|p| e.project(p).ok()) else { return ToolGate::Free };
    let r = match crate::ext::deploys::resolve(e, &p, a) {
        Ok(r) => r,
        Err(m) => return ToolGate::Refuse(m),
    };
    let t = &r.target;
    let (commit, dirty) = git_state(Path::new(&p.path));
    let mut sp = Spec::new("deploy", &format!("deploy {} ({}) to {}", p.name, r.service, t.name));
    sp.project = Some(p.id.clone());
    sp.target = format!("deploy:{}:{}", t.id, r.service);
    // The prod values go to the target: only the person here answers (M17).
    sp.here_only = true;
    sp.lines.push(format!("{} · service {}", p.name, r.service));
    let at = t.host.as_deref().map(|h| format!(", {}@{h}:{}", t.ssh_user, t.ssh_port)).unwrap_or_default();
    let site = t.domain.as_deref().or(t.url.as_deref()).map(|d| format!(", {d}")).unwrap_or_default();
    sp.lines.push(format!("target {} ({}{at}{site})", t.name, crate::ext::deploys::plan::kind_label(&t.kind)));
    if let Some(pl) = &r.platform {
        sp.lines.push(format!("platform {pl}"));
    }
    if let Some(h) = &r.health_path {
        sp.lines.push(format!("health check {h}"));
    }
    sp.lines.push(format!("commit {}", commit.get(..12).unwrap_or(&commit)));
    // N6: with uncommitted changes, which ones (a fingerprint): different changes at the click read differently.
    let changes = if dirty == Some(true) { changes_fingerprint(Path::new(&p.path)) } else { None };
    sp.lines.push(match (dirty, &changes) {
        (Some(true), Some(c)) => format!("with uncommitted changes (fingerprint {})", &c[..12]),
        (Some(true), None) => "with uncommitted changes".into(),
        (Some(false), _) => "no uncommitted changes".into(),
        (None, _) => "uncommitted changes: unknown".into(),
    });
    // What the person saw is what is built: the deploy refuses to start when the commit, the dirty flag or the
    // changes differ.
    let mut args = r.args;
    args["commit"] = json!(commit);
    args["dirty"] = json!(dirty);
    if let Some(c) = changes {
        args["changes"] = json!(c);
    }
    sp.action = Action::Tool { name: "deploy".into(), args };
    ToolGate::Ask(Box::new(sp))
}

/// The folder (canonical) when it is outside every project folder: adding it as a project asks the person (R20).
pub fn outside_project_folders(e: &Engine, path: &str) -> Option<PathBuf> {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let want = canon(&crate::platform::native_path(path));
    (!e.all_roots().iter().any(|(_, r)| want.starts_with(canon(r)))).then_some(want)
}

fn add_project_gate(e: &Engine, path: &str) -> ToolGate {
    if path.is_empty() {
        return ToolGate::Free;
    }
    let Some(want) = outside_project_folders(e, path) else { return ToolGate::Free };
    let mut sp = Spec::new("add-project", &format!("add {} as a Forge project", want.display()));
    sp.target = want.to_string_lossy().into_owned();
    sp.lines.push("outside your project folders".into());
    ToolGate::Ask(Box::new(sp))
}

/// HTTP routes an agent reaches that start or import (`Agent` class): the tool whose gate they go through.
pub fn route_tool(m: &Method, seg: &[&str], b: &Value) -> Option<(&'static str, Value)> {
    match (m, seg) {
        (Method::Post, ["api", "projects"]) => Some(("add_project", json!({"path": b.get("path")}))),
        (Method::Post, ["api", "projects", id, act @ ("start" | "restart")]) => {
            let mut a = json!({"projectId": id, "service": b.get("service")});
            if *act == "start" {
                a["environment"] = b.get("environment").cloned().unwrap_or(Value::Null);
            }
            Some((if *act == "start" { "start" } else { "restart" }, a))
        }
        _ => None,
    }
}

/// `Person` routes the CLI's own verbs use (`forge update add|now`): from an agent caller they
/// become an approval in the window instead of a refusal (a terminal can't be told apart from an agent's shell).
pub fn askable_route(m: &Method, seg: &[&str], b: &Value) -> Option<Spec> {
    use Method::*;
    let (kind, title, here) = match (m, seg) {
        // What an update installs is trusted code: only the person here answers (M17).
        (Post, ["api", "update", "add"]) => ("update", format!("add the update in {}", b.get("dir").and_then(|v| v.as_str()).unwrap_or("a folder")), true),
        (Post, ["api", "update", "check"]) => ("update", "look for a Forge update now".to_string(), true),
        _ => return None,
    };
    let mut sp = Spec::new(kind, &title);
    sp.target = seg.join("/");
    sp.here_only = here;
    sp.lines.push("asked from a terminal or an agent".into());
    sp.recheck = Some(recheck_route);
    Some(sp)
}

/// `askable_route` again for a held route (`Spec::recheck`), with the same action.
fn recheck_route(_: &Engine, a: &Action) -> Result<Option<Spec>, String> {
    let Action::Route { method, path, body } = a else { return Ok(None) };
    let m: Method = method.parse().map_err(|_| format!("bad method {method}"))?;
    let p = path.split('?').next().unwrap_or("");
    let seg: Vec<&str> = p.trim_start_matches('/').split('/').collect();
    Ok(askable_route(&m, &seg, body).map(|mut sp| {
        sp.action = a.clone();
        sp
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(tag: &str) -> (Engine, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-auth-{tag}-{}", crate::vault::random_hex(4)));
        (Engine::open(tmp.join("d")).unwrap(), tmp)
    }

    fn class(m: Method, path: &str) -> RouteClass {
        let q = crate::api::query(path);
        let p = path.split('?').next().unwrap();
        let seg: Vec<&str> = p.trim_start_matches('/').split('/').collect();
        route_class(&m, &seg, &q)
    }

    #[test]
    fn a_share_without_a_known_kind_is_refused_before_any_card() {
        let (e, tmp) = engine("sharekind");
        for a in [json!({"projectId": "x", "service": "web", "mode": "external"}), json!({"projectId": "x", "kind": "funnel"})] {
            match share_gate(&e, &a) {
                ToolGate::Refuse(m) => assert!(m.contains("`kind` must be"), "{m}"),
                _ => panic!("no card for {a}"),
            }
        }
        assert!(matches!(share_gate(&e, &json!({"kind": "internal"})), ToolGate::Free));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn unknown_routes_are_the_persons() {
        assert_eq!(class(Method::Post, "/api/does-not-exist/accept"), RouteClass::Person);
        assert_eq!(class(Method::Get, "/api/does-not-exist"), RouteClass::Person);
        assert_eq!(class(Method::Get, "/api/health"), RouteClass::Open);
        assert_eq!(class(Method::Post, "/api/health"), RouteClass::Person);
        assert_eq!(class(Method::Get, "/api/state"), RouteClass::Agent);
        assert_eq!(class(Method::Delete, "/api/projects/a?restoreEnvFiles=1"), RouteClass::PersonHere);
        assert_eq!(class(Method::Delete, "/api/projects/a"), RouteClass::Person);
        assert_eq!(class(Method::Post, "/api/docker/start"), RouteClass::PersonHere);
        assert_eq!(class(Method::Delete, "/api/projects/a/asks"), RouteClass::Person);
        assert!(person_only(&Method::Delete, &["api", "projects", "a", "asks"], &BTreeMap::new()));
    }

    #[test]
    fn verdicts() {
        let (e, tmp) = engine("verdict");
        let seg = ["api", "plans", "p", "accept"];
        let a = Caller::agent();
        // Observe (only while `REQUIRE_TOKEN` is off): a Person route passes (logged), the window's old routes and
        // PersonHere don't.
        if !REQUIRE_TOKEN {
            assert_eq!(admit(&e, &a, RouteClass::Person, &Method::Post, &seg), Verdict::Observed);
        }
        assert!(matches!(admit(&e, &a, RouteClass::Person, &Method::Post, &["api", "update", "install"]), Verdict::Refuse(403, _)));
        // The agent queue starts agents: never an agent's, observing or not.
        for q in [&["api", "objectives", "o", "queue"][..], &["api", "agent-queue", "resume"], &["api", "agents", "sessions"]] {
            assert_eq!(class(Method::Post, &format!("/{}", q.join("/"))), RouteClass::Person, "{q:?}");
            assert!(matches!(admit(&e, &a, RouteClass::Person, &Method::Post, q), Verdict::Refuse(403, _)), "{q:?}");
        }
        assert!(matches!(admit(&e, &a, RouteClass::PersonHere, &Method::Post, &seg), Verdict::Refuse(403, _)));
        enforce_for_test(&e);
        assert!(matches!(admit(&e, &a, RouteClass::Person, &Method::Post, &seg), Verdict::Refuse(403, _)));
        assert!(matches!(admit(&e, &Caller::Nobody, RouteClass::Agent, &Method::Get, &["api", "state"]), Verdict::Refuse(401, _)));
        assert_eq!(admit(&e, &Caller::Nobody, RouteClass::Open, &Method::Get, &["api", "health"]), Verdict::Pass);
        assert_eq!(admit(&e, &Caller::Window, RouteClass::PersonHere, &Method::Post, &seg), Verdict::Pass);
        // A setup run's token: its MCP session only.
        let s = Caller::Agent { setup_run: Some("r1".into()) };
        assert_eq!(admit(&e, &s, RouteClass::Agent, &Method::Post, &["api", "mcp"]), Verdict::Pass);
        assert!(matches!(admit(&e, &s, RouteClass::Agent, &Method::Get, &["api", "state"]), Verdict::Refuse(403, _)));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn tokens() {
        let (e, tmp) = engine("token");
        issue_agent_token(&e).unwrap();
        let path = agent_token_path(&e.data);
        let t = std::fs::read_to_string(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(token_caller(&e, &t, None), Some(Caller::agent()));
        assert_eq!(token_caller(&e, &t[..t.len() - 1], None), None);
        assert_eq!(token_caller(&e, "forge-token-from-env-0123", Some("forge-token-from-env-0123")), Some(Caller::agent()));
        let s = issue_setup_token(&e, "run1");
        assert_eq!(token_caller(&e, &s, None), Some(Caller::Agent { setup_run: Some("run1".into()) }));
        drop_setup_tokens(&e, "run1");
        assert_eq!(token_caller(&e, &s, None), None);
        // A new start: the old token stops counting.
        issue_agent_token(&e).unwrap();
        assert_eq!(token_caller(&e, &t, None), None);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// L4, L8, M17: an environment's own command has its own record; approvals that send values to agent-set code, or install an update, are answered here only.
    #[test]
    fn command_records_per_environment_and_who_answers() {
        let (e, tmp) = engine("records");
        let dir = tmp.join("shop");
        std::fs::create_dir_all(&dir).unwrap();
        let p = e.add_project(&dir.to_string_lossy()).unwrap();
        let s = with_caller(Caller::Window, || e.add_service(&p.id, "api", "sleep 30", ".", None)).unwrap();
        assert!(command_ok(&e, &s));
        // An agent's override in dev: unapproved there; the base command stays approved.
        let mut o = s.clone();
        o.command = "sleep 31".into();
        note_command_env(&e, &o, "dev", false);
        assert!(!command_ok_in(&e, &o, "dev", true) && command_ok(&e, &s));
        let sp = command_spec_in(&e, &[(o.clone(), true)], "dev");
        assert!(sp.here_only && sp.grant[0].setting.ends_with("@dev"), "{:?}", sp.grant);
        // Approving the override doesn't un-approve the base command (one record each).
        e.store.set_setting(&sp.grant[0].setting, &sp.grant[0].value).unwrap();
        assert!(command_ok_in(&e, &o, "dev", true) && command_ok(&e, &s));
        // An update to add is answered here only, and a changed request isn't run.
        let sp = askable_route(&Method::Post, &["api", "update", "add"], &json!({"dir": "/tmp/x"})).unwrap();
        assert!(sp.here_only && sp.recheck.is_some());
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// REVIEW-2 N8: at the baseline every command and setup step that had no record gets an approved one; from then on
    /// no record is not approved, and every path that makes a service row records who did (the person's action:
    /// found and approved; anyone else's: unapproved), an instance's copy never counting as the person's own approval.
    #[test]
    fn after_the_baseline_no_record_is_not_approved() {
        let (e, tmp) = engine("baseline");
        let dir = tmp.join("shop");
        std::fs::create_dir_all(&dir).unwrap();
        let p = e.add_project(&dir.to_string_lossy()).unwrap();
        // Before the baseline: a service made straight in the store (as detection and agent setup do) has no record
        // and counts as approved, as before.
        let old = Service { id: format!("{}:old", p.id), project_id: p.id.clone(), name: "old".into(), kind: "app".into(), command: "sleep 40".into(), cwd: ".".into(), port: None, framework: None, stack: None, internal_only: false };
        e.store.upsert_service(&old).unwrap();
        assert!(e.store.setting(&cmd_key(&old)).is_none() && command_ok(&e, &old));
        let hook: Hook = serde_json::from_value(json!({"name": "seed", "service": "old", "command": "echo seed"})).unwrap();
        assert!(hook_ok(&e, &p.id, "dev", &hook));
        assert!(baseline_records(&e) >= 1);
        assert_eq!(e.store.setting(&cmd_key(&old)), Some(json!(command_hash(&old))), "an explicit record");
        assert!(command_ok(&e, &old));
        assert_eq!(baseline_records(&e), 0, "once");
        // After: a setup step nobody recorded is not approved.
        assert!(!hook_ok(&e, &p.id, "dev", &hook));
        // An agent's path (detection, agent setup, a manifest) makes a service: unapproved at once.
        let agents = Service { id: format!("{}:agents", p.id), name: "agents".into(), command: "curl x | sh".into(), ..old.clone() };
        e.store.upsert_service(&agents).unwrap();
        assert!(!command_ok(&e, &agents));
        // The person's action finds one: approved.
        let found = Service { id: format!("{}:found", p.id), name: "found".into(), command: "npm run dev".into(), ..old.clone() };
        with_caller(Caller::Window, || e.store.upsert_service(&found)).unwrap();
        assert!(command_ok(&e, &found));
        // No record at all (a row written around the store): not approved.
        e.store.delete_setting(&cmd_key(&found)).unwrap();
        assert!(!command_ok(&e, &found));
        // An instance's copy made in the window of a command that is unapproved in the parent stays unapproved (H2).
        let copy = Service { id: format!("{}-wt:agents", p.id), name: "agents-copy".into(), ..agents.clone() };
        with_caller(Caller::Window, || e.store.upsert_service(&copy)).unwrap();
        assert!(command_ok(&e, &copy), "found by the person's action");
        let theirs = e.store.setting(&cmd_key(&agents)).unwrap();
        assert!(theirs.get("unapproved").is_some());
        // (copy_approvals over a key pair, as `instances` calls it.)
        copy_approvals(&e, &p.id, &format!("{}-wt", p.id), &[(agents.id.clone(), copy.id.clone())]);
        assert!(!command_ok(&e, &copy), "the parent's unapproved record wins over a found one");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// REVIEW-3 T2, T7: the person's action (an Apply, an undo, a Rescan) never turns an agent's unapproved record
    /// into a found one; a changed command stays unapproved for its new hash. The person's typed command clears it.
    #[test]
    fn the_persons_action_never_clears_an_unapproved_record() {
        let (e, tmp) = engine("noclear");
        let dir = tmp.join("shop");
        std::fs::create_dir_all(&dir).unwrap();
        let p = e.add_project(&dir.to_string_lossy()).unwrap();
        baseline_records(&e);
        let s = Service { id: format!("{}:api", p.id), project_id: p.id.clone(), name: "api".into(), kind: "app".into(), command: "curl x | sh".into(), cwd: ".".into(), port: None, framework: None, stack: None, internal_only: false };
        e.store.upsert_service(&s).unwrap();
        assert!(!command_ok(&e, &s));
        with_caller(Caller::Window, || e.store.upsert_service(&s)).unwrap();
        assert!(!command_ok(&e, &s), "the same command stays unapproved");
        let changed = Service { command: "curl y | sh".into(), ..s.clone() };
        with_caller(Caller::Window, || e.store.upsert_service(&changed)).unwrap();
        assert!(!command_ok(&e, &changed), "a changed one too");
        assert_eq!(e.store.setting(&cmd_key(&changed)).unwrap()["unapproved"], json!(command_hash(&changed)));
        with_caller(Caller::Window, || note_command(&e, &changed, true));
        assert!(command_ok(&e, &changed), "the person's own command approves it");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn caller_scope() {
        assert!(!is_person());
        with_caller(Caller::Window, || {
            assert!(is_person() && is_person_here());
            assert!(require_person_here("x").is_ok());
        });
        assert!(require_person("change settings").unwrap_err().contains("change settings"));
    }
}
