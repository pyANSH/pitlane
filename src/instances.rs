//! Worktree instances: a branch of a project running beside its main checkout, with its own ports and databases.
//!
//! An instance is its own project row (id `<parent>-<branch slug>`, name `<parent> · <branch>`) whose folder is a git
//! worktree of the parent's repo, linked to the parent in `instances`. At every start `refresh` copies the parent's
//! services, links, connections, environments, profiles (hooks), per-service overrides and dependencies onto it, so
//! edits on main carry over. Ports: every service port is main's + 100 × slot (slot 1..9, the same on every start),
//! except pinned services (literal ports in their command), which keep main's and run one at a time.
//!
//! Values: an instance's services read the parent's vault (group, project, service layers) and, on top, the layer
//! `instance:<id>`: the URLs Forge wrote for the instance's own databases and anything the
//! person set only for it. Postgres / MySQL / Mongo / Valkey connections get a tenant of the instance's own; OpenSearch
//! and S3 (LocalStack) stay shared with main unless the person sets an instance-only prefix / bucket name.
//!
//! Instances run only in local environments. Removing one keeps its database unless its name is typed (window only);
//! a database left behind is listed under leftovers (`instanceLeftovers`) so the Databases page can offer it.

use crate::engine::{Engine, R};
use crate::ext::envplus::profiles::{self, Blocker, Safety};
use crate::platform;
use crate::store::{self, Edge, Link, Project, Resource, Service};
use crate::supervisor::State;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tiny_http::Method;

pub const SCHEMA: &str = "CREATE TABLE instances (
  project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
  parent_id TEXT NOT NULL REFERENCES projects(id),
  slot INTEGER NOT NULL, branch TEXT,
  origin TEXT CHECK (origin IN ('worktree','task')) DEFAULT 'worktree',
  pinned TEXT NOT NULL DEFAULT '[]', created_at INTEGER,
  UNIQUE (parent_id, slot));";
/// Names the person marked as shared with the parent on purpose (JSON list; the window only).
pub const SCHEMA_SHARED: &str = "ALTER TABLE instances ADD COLUMN shared TEXT NOT NULL DEFAULT '[]';";

/// Ports move by this much per slot.
pub const STEP: u16 = 100;
/// Slots 1..=MAX_SLOT.
pub const MAX_SLOT: u16 = 9;
/// Setting: databases instances left behind (id -> {name, parent, kinds, tenant, reason, at}).
pub const LEFTOVERS: &str = "instanceLeftovers";
/// Kinds where an instance gets a tenant of its own (the others are one shared server without tenants).
pub const TENANT_KINDS: &[&str] = &["postgres", "mysql", "mongo", "valkey"];

/// What the window and agents see of an instance (`ProjectView.instance`).
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    #[serde(skip)]
    pub id: String,
    pub parent: String,
    pub branch: Option<String>,
    pub slot: u16,
    /// `worktree` (made by the person or an agent) | `task` (a task's world).
    pub origin: String,
    /// Services that keep main's port (one at a time with main).
    pub pinned: Vec<String>,
    /// Names whose parent value may point at the parent's database on purpose (set in the window only).
    pub shared: Vec<String>,
    #[serde(skip)]
    pub created_at: i64,
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Instance> {
    Ok(Instance {
        id: r.get(0)?,
        parent: r.get(1)?,
        slot: r.get::<_, i64>(2)? as u16,
        branch: r.get(3)?,
        origin: r.get::<_, Option<String>>(4)?.unwrap_or_else(|| "worktree".into()),
        pinned: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
        created_at: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
        shared: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
    })
}
const COLS: &str = "project_id, parent_id, slot, branch, origin, pinned, created_at, shared";

pub fn get(e: &Engine, id: &str) -> Option<Instance> {
    e.store.with(|c| c.query_row(&format!("SELECT {COLS} FROM instances WHERE project_id=?"), [id], row).optional()).ok().flatten()
}

pub fn all(e: &Engine) -> Vec<Instance> {
    e.store.with(|c| c.prepare(&format!("SELECT {COLS} FROM instances ORDER BY parent_id, slot"))?.query_map([], row)?.collect()).unwrap_or_default()
}

pub fn children(e: &Engine, parent: &str) -> Vec<Instance> {
    all(e).into_iter().filter(|i| i.parent == parent).collect()
}

/// Where Forge writes a project's own values (connection URLs): `instance:<id>` for an instance (always the local
/// sealed vault), else `project:<id>`.
pub fn vault_owner(e: &Engine, project: &str) -> String {
    if get(e, project).is_some() { format!("instance:{project}") } else { format!("project:{project}") }
}

/// The other projects of a project's instance family: its parent and its instances, or its siblings (empty for a
/// project without instances).
pub fn family(e: &Engine, project: &str) -> Vec<String> {
    let root = get(e, project).map(|i| i.parent).unwrap_or_else(|| project.to_string());
    let kids = children(e, &root);
    if kids.is_empty() {
        return vec![];
    }
    std::iter::once(root).chain(kids.into_iter().map(|i| i.id)).filter(|x| x != project).collect()
}

fn set_pinned_row(e: &Engine, id: &str, pinned: &[String]) -> R<()> {
    e.store.with(|c| c.execute("UPDATE instances SET pinned=? WHERE project_id=?", params![serde_json::to_string(pinned).unwrap_or_else(|_| "[]".into()), id])).map(|_| ())
}

// ports (pure) -------------------------------------------------------------------------------------------------------

/// Main's port moved to a slot.
pub fn shifted(port: u16, slot: u16) -> Option<u16> {
    port.checked_add(STEP.checked_mul(slot)?)
}

/// Ports an instance never takes: Forge's own (7420, 7421, 9998) and its containers' (18000-18599, pins included).
pub fn reserved(p: u16) -> bool {
    p == 7420 || p == 7421 || p == 9998 || (18000..18600).contains(&p)
}

/// The lowest free slot: every port in `wants` moved by it collides with no port in `taken` and no reserved one.
pub fn choose_slot(wants: &[u16], taken: &BTreeSet<u16>, used: &[u16]) -> Option<u16> {
    (1..=MAX_SLOT).find(|s| !used.contains(s) && wants.iter().all(|p| shifted(*p, *s).is_some_and(|q| !taken.contains(&q) && !reserved(q))))
}

/// A port written into a command (it can't follow `PORT`). `${PORT:-8080}` follows `PORT`, so it doesn't count.
pub fn literal_port(cmd: &str) -> Option<u16> {
    let mut c = cmd.to_string();
    while let Some(i) = c.find("${PORT:-") {
        let Some(j) = c[i..].find('}') else { break };
        c.replace_range(i..i + j + 1, "$PORT");
    }
    crate::scout::port_in_command(&c)
}

/// Names whose value says `localhost:<p>` or `127.0.0.1:<p>` for one of `ports` (main's), and which of those ports.
/// Only names come out: a value never leaves this function.
pub fn stale(vals: &BTreeMap<String, String>, ports: &BTreeSet<u16>, skip: &BTreeSet<String>) -> (Vec<String>, Vec<u16>) {
    let mut names = vec![];
    let mut seen: Vec<u16> = vec![];
    for (k, v) in vals {
        if skip.contains(k) {
            continue;
        }
        let mut hit = false;
        for host in ["localhost:", "127.0.0.1:"] {
            for (i, _) in v.match_indices(host) {
                let digits: String = v[i + host.len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(p) = digits.parse::<u16>()
                    && ports.contains(&p)
                {
                    hit = true;
                    if !seen.contains(&p) {
                        seen.push(p);
                    }
                }
            }
        }
        if hit {
            names.push(k.clone());
        }
    }
    (names, seen)
}

fn sid(inst: &str, name: &str) -> String {
    format!("{inst}:{name}")
}

/// A command (its own, or any environment's override) with a literal port.
fn has_literal(e: &Engine, s: &Service) -> Option<u16> {
    literal_port(&s.command).or_else(|| overrides_of(e, &s.id).into_iter().find_map(|(_, _, cmd, _)| cmd.as_deref().and_then(literal_port)))
}

/// One `service_env` row: (env, enabled, command, port).
type Override = (String, i64, Option<String>, Option<i64>);

/// A service's `service_env` rows.
fn overrides_of(e: &Engine, service_id: &str) -> Vec<Override> {
    e.store
        .with(|c| c.prepare("SELECT env, enabled, command, port FROM service_env WHERE service_id=?")?.query_map([service_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect())
        .unwrap_or_default()
}

/// Every port Forge has saved: services and environment overrides (all projects).
fn saved_ports(e: &Engine, except_project: Option<&str>) -> BTreeSet<u16> {
    let mut v: BTreeSet<u16> = e.store.services(None).into_iter().filter(|s| Some(s.project_id.as_str()) != except_project).filter_map(|s| s.port).collect();
    let rows: Vec<i64> = e
        .store
        .with(|c| {
            c.prepare("SELECT se.port FROM service_env se JOIN services s ON s.id=se.service_id WHERE se.port IS NOT NULL AND s.project_id IS NOT ?1")?
                .query_map([except_project], |r| r.get(0))?
                .collect()
        })
        .unwrap_or_default();
    v.extend(rows.into_iter().filter_map(|p| u16::try_from(p).ok()));
    v
}

/// The ports a new instance of `parent` would move (unpinned services and their overrides).
fn wanted_ports(e: &Engine, parent: &str, pinned: &[String]) -> Vec<u16> {
    let mut v = vec![];
    for s in e.store.services(Some(parent)).into_iter().filter(|s| !pinned.contains(&s.name)) {
        v.extend(s.port);
        v.extend(overrides_of(e, &s.id).into_iter().filter_map(|o| o.3).filter_map(|p| u16::try_from(p).ok()));
    }
    v
}

// refresh ------------------------------------------------------------------------------------------------------------

static REFRESH: Mutex<()> = Mutex::new(());

/// Copies the parent's services, overrides, environments, profiles, dependencies, links and connections onto the
/// instance (idempotent; run at every start). `provision`: also make the instance's own tenant for each connection
/// that has no URL of its own yet (Docker must answer); without it, nothing outside Forge's database is touched.
pub fn refresh(e: &Engine, id: &str, provision: bool) -> R<Vec<String>> {
    let _one = REFRESH.lock().unwrap_or_else(|x| x.into_inner());
    refresh_locked(e, id, provision)
}

/// `refresh` with `REFRESH` already held.
fn refresh_locked(e: &Engine, id: &str, provision: bool) -> R<Vec<String>> {
    let Some(inst) = get(e, id) else { return Ok(vec![]) };
    let parent = e.project(&inst.parent)?;
    let me = e.project(id)?;
    let theirs = e.store.services(Some(&parent.id));
    let existing = e.store.services(Some(id));

    // A service new on main whose command sets its port itself keeps main's port (pinned).
    let mut pinned = inst.pinned.clone();
    for s in &theirs {
        if !existing.iter().any(|x| x.name == s.name) && !pinned.contains(&s.name) && has_literal(e, s).is_some() {
            pinned.push(s.name.clone());
        }
    }
    if pinned != inst.pinned {
        set_pinned_row(e, id, &pinned)?;
    }
    let port_for = |name: &str, port: Option<u16>| -> Option<u16> {
        if pinned.iter().any(|x| x == name) { port } else { port.and_then(|p| shifted(p, inst.slot)) }
    };

    for s in &theirs {
        let mut c = s.clone();
        c.id = sid(id, &s.name);
        c.project_id = id.to_string();
        c.port = port_for(&s.name, s.port);
        e.store.upsert_service(&c)?;
    }
    for x in existing.iter().filter(|x| !theirs.iter().any(|s| s.name == x.name)) {
        e.store.delete_service(&x.id)?;
    }
    // The copies run main's commands and setup steps: with main's approval records, so what is unapproved there
    // is unapproved here too (H2), never a fresh service no record makes approved.
    let pairs: Vec<(String, String)> = theirs.iter().map(|s| (s.id.clone(), sid(id, &s.name))).collect();
    crate::authority::copy_approvals(e, &parent.id, id, &pairs);

    // Overrides (ports moved like the services'), environments, bases, profiles (hooks, safety), dependencies.
    let over: Vec<(String, Vec<Override>)> = theirs.iter().map(|s| (s.name.clone(), overrides_of(e, &s.id))).collect();
    e.store.with(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM service_env WHERE service_id IN (SELECT id FROM services WHERE project_id=?1)", [id])?;
        for (name, rows) in &over {
            for (env, enabled, cmd, port) in rows {
                let port = port.and_then(|p| u16::try_from(p).ok()).and_then(|p| port_for(name, Some(p))).map(i64::from);
                tx.execute("INSERT INTO service_env(service_id, env, enabled, command, port) VALUES(?,?,?,?,?)", params![sid(id, name), env, enabled, cmd, port])?;
            }
        }
        tx.execute("DELETE FROM env_profiles WHERE project_id=?1", [id])?;
        tx.execute(
            "INSERT INTO env_profiles(project_id, env, safety, aws_mode, aws_profile, aws_region, hooks, updated_at)
             SELECT ?1, env, safety, aws_mode, aws_profile, aws_region, hooks, updated_at FROM env_profiles WHERE project_id=?2",
            params![id, parent.id],
        )?;
        tx.execute("DELETE FROM env_bases WHERE project_id=?1", [id])?;
        tx.execute("INSERT INTO env_bases(project_id, env, base) SELECT ?1, env, base FROM env_bases WHERE project_id=?2", params![id, parent.id])?;
        tx.execute("DELETE FROM env_environments WHERE project_id=?1", [id])?;
        tx.execute("INSERT INTO env_environments(project_id, slug, name, mode, created_at) SELECT ?1, slug, name, mode, created_at FROM env_environments WHERE project_id=?2", params![id, parent.id])?;
        tx.execute("DELETE FROM project_deps WHERE project_id=?1", [id])?;
        tx.execute(
            "INSERT INTO project_deps(project_id, depends_on, position, envs) SELECT ?1, depends_on, position, envs FROM project_deps WHERE project_id=?2 AND depends_on<>?1",
            params![id, parent.id],
        )?;
        tx.commit()
    })?;

    // Links: inside the project to the instance's own services; to other projects unchanged.
    let links = e.store.links();
    let mut keep_links = vec![];
    for l in &links {
        let Some(from) = theirs.iter().find(|s| s.id == l.from_service_id) else { continue };
        let to = match theirs.iter().find(|s| s.id == l.to_service_id) {
            Some(t) => sid(id, &t.name),
            None => l.to_service_id.clone(),
        };
        let fid = sid(id, &from.name);
        let link = Link { id: format!("{fid}>{}", l.env_name), from_service_id: fid, to_service_id: to, env_name: l.env_name.clone(), path: l.path.clone(), envs: l.envs.clone() };
        e.store.insert_link(&link)?;
        keep_links.push(link.id);
    }
    let mine: Vec<String> = e.store.services(Some(id)).into_iter().map(|s| s.id).collect();
    for l in links.iter().filter(|l| mine.contains(&l.from_service_id) && !keep_links.contains(&l.id)) {
        e.store.delete_link(&l.id)?;
    }

    // Connections: a shared container's gets the instance's own resource row (its own tenant); others as they are.
    // A tenant kind's own row is written only once its tenant was made (`provision_own`, which records the tenant
    // name on it): until then the connection points at main's container row, so nothing lists, drops or keeps a
    // database the instance never got.
    let res = e.store.resources(None);
    let mut keep_edges = vec![];
    for x in e.store.edges(Some(&parent.id)) {
        let Some(s) = theirs.iter().find(|s| s.id == x.service_id) else { continue };
        let rid = match res.iter().find(|r| r.id == x.resource_id) {
            Some(r) if r.mode == "shared" => {
                let rid = format!("{id}:{}", r.kind);
                let tenant_kind = TENANT_KINDS.contains(&base_kind(&r.kind));
                let made = res.iter().find(|o| o.id == rid && o.project_id.as_deref() == Some(id));
                if !tenant_kind || made.is_some() {
                    let info = with_tenant(&r.info, made.and_then(|o| o.info.get("tenant")).and_then(|t| t.as_str()));
                    e.store.insert_resource(&Resource { id: rid.clone(), project_id: Some(id.to_string()), kind: r.kind.clone(), name: format!("{} {}", me.name, r.kind), mode: "shared".into(), info })?;
                    rid
                } else {
                    x.resource_id.clone()
                }
            }
            _ => x.resource_id.clone(),
        };
        let s_id = sid(id, &s.name);
        let edge = Edge { id: format!("{s_id}>{}", x.env_name), service_id: s_id, resource_id: rid, ..x };
        e.store.insert_edge(&edge)?;
        keep_edges.push(edge.id);
    }
    let gone: Vec<Edge> = e.store.edges(Some(id)).into_iter().filter(|x| !keep_edges.contains(&x.id)).collect();
    for x in &gone {
        e.store.delete_edge(&x.id)?;
    }
    // A connection main dropped: the URL Forge wrote for the instance's own tenant goes too (it would still be
    // injected). Its resource row stays, so the database is still dropped or listed when the instance goes.
    let left: BTreeSet<String> = e.store.edges(Some(id)).into_iter().map(|x| x.env_name).collect();
    let names: BTreeSet<&str> = gone.iter().map(|x| x.env_name.as_str()).filter(|n| !left.contains(*n)).collect();
    if !names.is_empty() {
        forget_forge_urls(e, id, &names);
    }
    let mut notes = vec![];
    if provision {
        notes.extend(provision_own(e, &me)?);
    }
    Ok(notes)
}

/// Removes from `instance:<id>` the values of `names` that Forge wrote (a loopback URL whose user is the instance's
/// own tenant); a value the person set for the branch stays. Nothing is returned or logged.
fn forget_forge_urls(e: &Engine, id: &str, names: &BTreeSet<&str>) {
    let owner = format!("instance:{id}");
    let Some(mine) = own_recorded(e, id) else { return };
    for env in e.store.vault_envs(&owner) {
        let vals = e.vault.values(&owner, &env).unwrap_or_default();
        for n in names {
            let forge = vals.get(*n).and_then(|v| crate::containers::url_parts(v)).is_some_and(|u| u.user == mine && matches!(u.host.as_str(), "127.0.0.1" | "localhost" | "::1"));
            if forge {
                let _ = e.vault.remove(&owner, &env, n);
            }
        }
    }
}

/// The base kind of a resource kind (`postgres@16` -> `postgres`).
fn base_kind(kind: &str) -> &str {
    crate::containers::split_kind(kind).0
}

/// Makes the instance's own tenant for each tenant kind it connects to and has no URL of its own for (in a local
/// environment of that connection), and writes the URL into `instance:<id>` for each of them.
fn provision_own(e: &Engine, me: &Project) -> R<Vec<String>> {
    let owner = format!("instance:{}", me.id);
    let res = e.store.resources(None);
    // Each tenant kind it connects to: the container row (main's until its own is made) and its connections.
    type Conns = Vec<(Edge, Vec<String>)>;
    let mut by_kind: BTreeMap<String, (Resource, Conns)> = BTreeMap::new();
    for x in e.store.edges(Some(&me.id)) {
        let Some(r) = res.iter().find(|r| r.id == x.resource_id && r.mode == "shared") else { continue };
        if !TENANT_KINDS.contains(&base_kind(&r.kind)) {
            continue;
        }
        let envs: Vec<String> = crate::engine::vault_envs(&x.envs).into_iter().filter(|v| profiles::safety(e, &me.id, v) == Safety::Local).collect();
        if !envs.is_empty() {
            by_kind.entry(r.kind.clone()).or_insert_with(|| (r.clone(), vec![])).1.push((x, envs));
        }
    }
    let mut notes = vec![];
    for (kind, (r, edges)) in by_kind {
        let rid = format!("{}:{kind}", me.id);
        // No tenant recorded as its own yet: made now, whatever values the branch has (one an agent imported may
        // well be main's URL).
        let recorded = res.iter().find(|o| o.id == rid && o.project_id.as_deref() == Some(&me.id)).and_then(|o| o.info.get("tenant").and_then(|t| t.as_str()).map(String::from));
        let missing = recorded.is_none() || edges.iter().any(|(x, envs)| envs.iter().any(|v| !e.vault.values(&owner, v).map(|m| m.contains_key(&x.env_name)).unwrap_or(false)));
        if !missing {
            continue;
        }
        let port = e.tenants.port(&kind);
        let name = e.containers.tenant_name(&me.id, false);
        let mut pws = BTreeSet::new();
        for (x, envs) in &edges {
            for v in envs {
                // Only a URL of the name this instance gets: never main's password (a copied URL) on its role.
                if let Some(u) = e.vault.values(&owner, v).ok().and_then(|m| m.get(&x.env_name).cloned()).and_then(|u| crate::containers::url_parts(&u))
                    && matches!(u.host.as_str(), "127.0.0.1" | "localhost" | "::1")
                    && u.port == port
                    && u.user == name
                    && !u.password.is_empty()
                {
                    pws.insert(u.password);
                }
            }
        }
        let keep = (pws.len() == 1).then(|| pws.into_iter().next().unwrap()).filter(|p| p.chars().all(|c| c.is_ascii_alphanumeric()));
        own_tenant(e, me)?;
        let url = e.tenants.provision_with(&kind, &me.id, keep.as_deref()).map_err(|m| format!("couldn't make {}'s own {} database: {m}", me.name, base_kind(&kind)))?;
        // Made: its own row, with the tenant name as it was made (a drop uses this name, never a new guess).
        let made = e.containers.tenant_name(&me.id, false);
        let info = with_tenant(&r.info, Some(&made));
        e.store.insert_resource(&Resource { id: rid.clone(), project_id: Some(me.id.clone()), kind: kind.clone(), name: format!("{} {kind}", me.name), mode: "shared".into(), info })?;
        for (x, envs) in &edges {
            for v in envs {
                e.vault.set(&owner, v, &x.env_name, &url)?;
            }
            if x.resource_id != rid {
                e.store.insert_edge(&Edge { resource_id: rid.clone(), ..x.clone() })?;
            }
        }
        e.store.add_event("instance.database", Some(&me.id), None, &format!("{} has its own {} database", me.name, base_kind(&kind)));
        notes.push(format!("{} has its own {} database", me.name, base_kind(&kind)));
    }
    Ok(notes)
}

/// Before an instance's tenant is made: the parent's tenant name is recorded first (an older Forge may not have), so
/// the instance's can never be the same; refused when it still is the parent's or any other project's (that would
/// reset their role's password and share their database).
fn own_tenant(e: &Engine, me: &Project) -> R<()> {
    let Some(inst) = get(e, &me.id) else { return Ok(()) };
    let theirs = e.containers.tenant_name(&inst.parent, true);
    let mine = e.containers.tenant_name(&me.id, false);
    let parent = e.store.project(&inst.parent).map(|p| p.name).unwrap_or(inst.parent.clone());
    let refuse = |other: &str| format!("Forge can't give {} a database of its own: its name would be {mine}, which {other} already uses. Remove this instance and make it again from a branch with another name.", me.name);
    if mine == theirs {
        return Err(refuse(&parent));
    }
    let recorded = e.store.setting(crate::containers::TENANTS).and_then(|v| v.get(&mine).and_then(|x| x.as_str()).map(String::from));
    if let Some(o) = recorded.filter(|o| o != &me.id) {
        return Err(refuse(&e.store.project(&o).map(|p| p.name).unwrap_or(o)));
    }
    if let Some(q) = e.store.projects().into_iter().find(|q| q.id != me.id && e.containers.tenant_name(&q.id, false) == mine) {
        return Err(refuse(&q.name));
    }
    Ok(())
}

/// A container row's info with the tenant name made for the instance (`tenant`), or as it is.
fn with_tenant(info: &Value, tenant: Option<&str>) -> Value {
    let mut v = if info.is_object() { info.clone() } else { json!({}) };
    if let Some(t) = tenant {
        v["tenant"] = json!(t);
    }
    v
}

/// Who `dbTenants` records a tenant name for (this engine's store; `containers::tenant_owner` is the process-wide
/// cache of the same record).
fn tenant_owner(e: &Engine, name: &str) -> Option<String> {
    e.store.setting(crate::containers::TENANTS).and_then(|v| v.get(name).and_then(|x| x.as_str()).map(String::from))
}

/// The tenant name recorded when the instance's own database of a kind was made: on its resource row; a row an
/// older build wrote (no `tenant` on it) falls back to the one name `dbTenants` records for this id. None: Forge
/// never recorded making one, so there is nothing of its own to drop.
fn recorded_tenant(e: &Engine, id: &str, info: &Value) -> Option<String> {
    if let Some(t) = info.get("tenant").and_then(|t| t.as_str()) {
        return Some(t.to_string());
    }
    let m = e.store.setting(crate::containers::TENANTS)?;
    let mut mine = m.as_object()?.iter().filter(|(_, v)| v.as_str() == Some(id)).map(|(k, _)| k.clone());
    let one = mine.next()?;
    mine.next().is_none().then_some(one)
}

/// The instance's own tenant name, when one was recorded (any kind: one name per project).
fn own_recorded(e: &Engine, id: &str) -> Option<String> {
    e.store.resources(Some(id)).into_iter().filter(|r| r.project_id.as_deref() == Some(id) && TENANT_KINDS.contains(&base_kind(&r.kind))).find_map(|r| recorded_tenant(e, id, &r.info))
}

/// A loopback URL whose user and database are `tenant` (the instance's own): never main's database.
fn own_value(v: &str, tenant: &str) -> bool {
    let Some(u) = crate::containers::url_parts(v) else { return false };
    let db = u.database.trim_matches('/');
    matches!(u.host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]")
        && u.user == tenant
        && (db.is_empty() || db == tenant || db == format!("{tenant}_dev") || db.chars().all(|c| c.is_ascii_digit()))
}

/// Why dropping `tenant` as `id`'s database is refused (None: it may go). Only a name recorded as this id's at
/// provision time, which the drop will use as it is, and which no registered project's database has now.
fn drop_refusal(e: &Engine, id: &str, name: &str, tenant: Option<&str>) -> Option<String> {
    let Some(t) = tenant else {
        return Some(format!("Forge has no record of making a database for {name}, so it drops nothing: the database with that name may belong to another project."));
    };
    if tenant_owner(e, t).as_deref() != Some(id) || e.containers.tenant_name(id, false) != t {
        return Some(format!("The database {t} isn't recorded as {name}'s, so Forge drops nothing: it may belong to another project."));
    }
    if let Some(q) = e.store.projects().into_iter().find(|q| q.id != id && e.containers.tenant_name(&q.id, false) == t) {
        return Some(format!("The database {t} is {}'s now, so Forge drops nothing.", q.name));
    }
    None
}

/// Before an instance starts: copied again from the parent, and its own databases made.
pub fn prepare(e: &Engine, p: &Project) -> R<Vec<String>> {
    if get(e, &p.id).is_none() {
        return Ok(vec![]);
    }
    refresh(e, &p.id, true)
}

// the start guard and readiness --------------------------------------------------------------------------------------

/// An instance runs only in environments whose safety is local (its database and hooks are its own only there).
/// Copied from the parent first (main may have made the environment shared, or built it on staging, since the last
/// start), so the safety read is the parent's as it is now.
pub fn local_only(e: &Engine, p: &Project, env: &str) -> R<()> {
    if get(e, &p.id).is_none() {
        return Ok(());
    }
    refresh(e, &p.id, false)?;
    still_local(e, p, env)
}

/// `local_only` without the copy (after `prepare`, which just copied): the instance's safety and its parent's.
pub fn still_local(e: &Engine, p: &Project, env: &str) -> R<()> {
    let Some(inst) = get(e, &p.id) else { return Ok(()) };
    let s = profiles::safety(e, &p.id, env).max(profiles::safety(e, &inst.parent, env));
    if s == Safety::Local {
        return Ok(());
    }
    let name = crate::ext::envplus::env_name(e, p, env);
    let local: Vec<String> = crate::ext::envplus::layers::env_slugs(e, p).into_iter().filter(|x| profiles::safety(e, &p.id, x) == Safety::Local).map(|x| crate::ext::envplus::env_name(e, p, &x)).collect();
    let try_ = if local.is_empty() { "a local environment".to_string() } else { local.join(" or ") };
    Err(format!("{} is a worktree instance, so it runs only in local environments, and {name} is {}. Start it in {try_}.", p.name, s.as_str()))
}

fn running(e: &Engine, project: &str, svc: &str) -> bool {
    e.sup.status(project, svc).is_some_and(|st| matches!(st.state, State::Running | State::Starting))
}

fn clash(svc: &str, port: u16, parent: &str, inst: &str, other: &str) -> Blocker {
    Blocker {
        kind: "instance-port-pinned".into(),
        message: format!("{svc} uses port {port} in both {parent} and {inst}, so only one can run at a time:"),
        fix: format!("stop it in {other} first, or give {inst}'s {svc} its own port."),
        target: None,
    }
}

/// What a caller other than the window is told instead of names that depend on values.
fn hidden(parent: &str) -> String {
    format!("Some values still point at {parent}; open this branch in the Forge window to see which.")
}

/// Database URL schemes.
const DB_SCHEMES: &[&str] = &["postgres://", "postgresql://", "mysql://", "mongodb://", "mongodb+srv://", "redis://", "rediss://"];
/// Well-known database ports (Postgres, MySQL, Mongo, Redis/Valkey, OpenSearch).
const DB_PORTS: &[u16] = &[5432, 3306, 27017, 6379, 9200];

/// Whether a value would reach a database that isn't the instance's own: a database URL, a loopback address on a
/// Forge container port or a well-known database port, or the parent's tenant as a database or user. The value
/// never leaves this function.
pub fn looks_like_db(name: &str, v: &str, tenant: &str) -> bool {
    let low = v.to_ascii_lowercase();
    if DB_SCHEMES.iter().any(|s| low.contains(s)) {
        return true;
    }
    for host in ["localhost:", "127.0.0.1:", "[::1]:", "0.0.0.0:"] {
        for (i, _) in low.match_indices(host) {
            let digits: String = low[i + host.len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(p) = digits.parse::<u16>()
                && ((18000..18600).contains(&p) || DB_PORTS.contains(&p))
            {
                return true;
            }
        }
    }
    let t = tenant.to_ascii_lowercase();
    if t.is_empty() {
        return false;
    }
    let db = format!("{t}_dev");
    if low.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).any(|w| w == db) {
        return true;
    }
    if ["user=", "dbname=", "database=", "username="].iter().any(|k| low.split(|c: char| c.is_whitespace() || c == ';' || c == '&' || c == '?').any(|w| w.strip_prefix(k) == Some(t.as_str()))) {
        return true;
    }
    // The bare tenant name, under a name that says it's a database or a user (`PGUSER=shop`, `DB_NAME=shop`).
    let n = name.to_ascii_uppercase();
    low.trim() == t && ["DB", "DATABASE", "PG", "SQL", "MONGO", "REDIS", "USER"].iter().any(|k| n.contains(k))
}

/// Names that would make the instance use the parent's database in `env` (blockers; their names only for the
/// window), and the names marked as shared on purpose (a note). (a) a connection whose resource isn't a Forge shared
/// container (dedicated, external), (b) a value read from the parent (not the branch's own) that looks like a
/// database address of the parent's. A name in `shared`, or one the branch sets itself, doesn't block.
fn db_check(e: &Engine, p: &Project, inst: &Instance, parent: &Project, env: &str, window: bool) -> (Vec<Blocker>, Vec<String>) {
    let res = e.store.resources(None);
    let mut names: Vec<String> = vec![];
    let mut skip: BTreeSet<String> = ["PORT".to_string()].into();
    let push = |names: &mut Vec<String>, n: &str| {
        if !names.iter().any(|x| x == n) {
            names.push(n.to_string());
        }
    };
    for x in e.store.edges(Some(&p.id)).into_iter().filter(|x| crate::deps::applies(&x.envs, env)) {
        let own = res.iter().find(|r| r.id == x.resource_id && r.id == format!("{}:{}", p.id, r.kind) && r.mode == "shared" && r.project_id.as_deref() == Some(&p.id));
        if let Some(r) = own {
            // Names derived from the URL follow it; OpenSearch / S3 are shared with main by design (a note says so).
            // A tenant kind's URL is checked below: read from the parent, it is main's database.
            skip.extend(x.derive.keys().cloned());
            if !TENANT_KINDS.contains(&base_kind(&r.kind)) {
                skip.insert(x.env_name.clone());
            }
        } else {
            push(&mut names, &x.env_name);
        }
    }
    let svcs: Vec<String> = e.store.services(Some(&p.id)).into_iter().map(|s| s.id).collect();
    skip.extend(e.store.links().into_iter().filter(|l| svcs.contains(&l.from_service_id)).map(|l| l.env_name));
    let tenant = e.containers.tenant_name(&parent.id, false);
    // A value the branch sets itself clears a name only when it doesn't look like a database address, or it is a
    // loopback URL of the instance's own recorded tenant (anyone, an agent's import included, can set a branch value:
    // a copy of main's URL must still block).
    let own = own_recorded(e, &p.id);
    let ids: Vec<Option<&str>> = if svcs.is_empty() { vec![None] } else { svcs.iter().map(|s| Some(s.as_str())).collect() };
    for s in ids {
        let Ok(vals) = crate::ext::envplus::layers::instance_sources(e, parent, p, s, env) else { continue };
        for (k, (v, mine)) in vals {
            if skip.contains(&k) || !looks_like_db(&k, &v, &tenant) {
                continue;
            }
            if mine && own.as_deref().is_some_and(|t| own_value(&v, t)) {
                continue;
            }
            push(&mut names, &k);
        }
    }
    names.retain(|n| !inst.shared.contains(n));
    let mut notes = vec![];
    if !inst.shared.is_empty() {
        notes.push(format!("{} {} shared with {} on purpose.", inst.shared.join(", "), if inst.shared.len() == 1 { "is" } else { "are" }, parent.name));
    }
    let mut out = vec![];
    // Commands (services' own and per-environment, and hooks) copied from main that name main's database. Which
    // service or step, never the command's text.
    let mut cmds: Vec<String> = vec![];
    for s in e.store.services(Some(&p.id)) {
        let o = profiles::service_env(e, &s.id, env);
        if o.enabled && looks_like_db("", o.command.as_deref().unwrap_or(&s.command), &tenant) {
            cmds.push(format!("{}'s command", s.name));
        }
    }
    for h in profiles::profile(e, &p.id, env).hooks {
        if looks_like_db("", &h.command, &tenant) {
            cmds.push(format!("the {} step", h.name));
        }
    }
    if !cmds.is_empty() {
        out.push(Blocker {
            kind: "instance-database".into(),
            message: format!("{} would make {} use {}'s database:", cmds.join(", "), p.name, parent.name),
            fix: format!("make {} read the connection's name (like DATABASE_URL) instead of {}'s address, in {}.", if cmds.len() == 1 { "it" } else { "them" }, parent.name, parent.name),
            target: Some("commands".into()),
        });
    }
    if names.is_empty() {
        return (out, notes);
    }
    let b = if window {
        Blocker {
            kind: "instance-database".into(),
            message: format!("{} would make {} use {}'s database:", names.join(", "), p.name, parent.name),
            fix: format!("give this branch its own value, or mark it as shared with {} on purpose.", parent.name),
            target: None,
        }
    } else {
        hidden_db_blocker(&parent.name)
    };
    out.insert(0, b);
    (out, notes)
}

/// The values blocker as anyone but the live window reads it (and as every stored record keeps it).
fn hidden_db_blocker(parent: &str) -> Blocker {
    Blocker { kind: "instance-database".into(), message: format!("Some values still point at {parent};"), fix: "open this branch in the Forge window to see which.".into(), target: None }
}

/// Main's port + the offset past 65535: the service would get no port (and start on its own default, main's).
fn range_check(e: &Engine, p: &Project, inst: &Instance, parent: &Project, env: &str) -> Vec<Blocker> {
    let mut b = vec![];
    for s in e.store.services(Some(&parent.id)).iter().filter(|s| !inst.pinned.contains(&s.name)) {
        if let Some(port) = profiles::service_env(e, &s.id, env).port.or(s.port)
            && shifted(port, inst.slot).is_none()
        {
            b.push(Blocker {
                kind: "instance-port-range".into(),
                message: format!("{} uses port {port} in {}, and moved by {} it would pass 65535, so {} can't give it a port of its own:", s.name, parent.name, STEP * inst.slot, p.name),
                fix: format!("pin {} in {} (it keeps port {port} and runs one at a time with {}), or give it a lower port in {}.", s.name, p.name, parent.name, parent.name),
                target: Some(s.name.clone()),
            });
        }
    }
    b
}

/// The checks for a start that skipped readiness (`force`, or already checked): they hold whatever the flags.
/// Ports past 65535 and main's database.
pub fn db_blockers(e: &Engine, p: &Project, env: &str, window: bool) -> Vec<Blocker> {
    let Some(inst) = get(e, &p.id) else { return vec![] };
    let Some(parent) = e.store.project(&inst.parent) else { return vec![] };
    let mut b = range_check(e, p, &inst, &parent, env);
    b.extend(db_check(e, p, &inst, &parent, env, window).0);
    b
}

/// The named stale-ports note ends so; `public_notes` swaps it for the count-free sentence.
const STALE_END: [&str; 2] = [": make it a link or pin the service.", ": make them links or pin the service."];

/// Notes as they may be stored or logged (progress record, project logs, events): the names only the live window
/// may read are replaced by the count-free sentence.
pub fn public_notes(e: &Engine, p: &Project, notes: &[String]) -> Vec<String> {
    let parent = get(e, &p.id).and_then(|i| e.store.project(&i.parent)).map(|x| x.name).unwrap_or_else(|| "the main project".into());
    let mut out: Vec<String> = vec![];
    for n in notes {
        let n = if STALE_END.iter().any(|s| n.ends_with(s)) { hidden(&parent) } else { n.clone() };
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// Blockers as they may be stored: the values blocker without its names (the commands one names no value).
pub fn public_blockers(e: &Engine, p: &Project, b: &[Blocker]) -> Vec<Blocker> {
    let parent = get(e, &p.id).and_then(|i| e.store.project(&i.parent)).map(|x| x.name).unwrap_or_else(|| "the main project".into());
    b.iter().map(|x| if x.kind == "instance-database" && x.target.is_none() { hidden_db_blocker(&parent) } else { x.clone() }).collect()
}

/// A start / restart / switch report as it is stored (the progress record): `notes` through `public_notes`, the
/// values blocker without names, and `error` (the sentence built from the blockers) built again from what is kept.
pub fn public_record(e: &Engine, p: &Project, env_label: &str, v: &mut Value) {
    if let Some(n) = v.get("notes").and_then(|n| n.as_array()) {
        let n: Vec<String> = n.iter().filter_map(|x| x.as_str().map(String::from)).collect();
        v["notes"] = json!(public_notes(e, p, &n));
    }
    let Some(arr) = v.get("blockers").and_then(|b| b.as_array()) else { return };
    let s = |x: &Value, k: &str| x.get(k).and_then(|y| y.as_str()).map(String::from);
    let b: Vec<Blocker> = arr.iter().map(|x| Blocker { kind: s(x, "kind").unwrap_or_default(), message: s(x, "message").unwrap_or_default(), fix: s(x, "fix").unwrap_or_default(), target: s(x, "target") }).collect();
    let pb = public_blockers(e, p, &b);
    if pb == b {
        return;
    }
    v["blockers"] = json!(pb);
    if v.get("error").is_some_and(|x| x.is_string()) {
        v["error"] = json!(profiles::sentence(&p.name, env_label, &pb));
    }
}

/// Blockers and notes worth adding to a start of `p` in `env` (instance or parent of instances). `window`: the
/// live answer to the window (names that depend on values in it); stored records go through `public_notes` /
/// `public_blockers`.
pub fn readiness(e: &Engine, p: &Project, env: &str, window: bool) -> (Vec<Blocker>, Vec<String>) {
    let mut b = vec![];
    let mut notes = vec![];
    if let Some(inst) = get(e, &p.id) {
        let _ = refresh(e, &p.id, false);
        let inst = get(e, &p.id).unwrap_or(inst);
        let Some(parent) = e.store.project(&inst.parent) else { return (b, notes) };
        let siblings: Vec<Project> = std::iter::once(parent.clone())
            .chain(children(e, &parent.id).into_iter().filter(|x| x.id != p.id).filter_map(|x| e.store.project(&x.id)))
            .collect();
        for s in e.store.services(Some(&p.id)) {
            let o = profiles::service_env(e, &s.id, env);
            if !o.enabled {
                continue;
            }
            let cmd = o.command.clone().unwrap_or_else(|| s.command.clone());
            let pinned = inst.pinned.contains(&s.name);
            if !pinned && let Some(n) = literal_port(&cmd) {
                let want = o.port.or(s.port).map(|x| format!(" ({x})")).unwrap_or_default();
                b.push(Blocker {
                    kind: "instance-port-literal".into(),
                    message: format!("{}'s command sets port {n} itself, so {} can't give it a port of its own{want}.", s.name, p.name),
                    fix: format!("Pin {} in {} (it keeps port {n} and runs one at a time with {}), or make its command use PORT.", s.name, p.name, parent.name),
                    target: Some(s.name.clone()),
                });
            }
            if pinned && let Some(port) = o.port.or(s.port) {
                for q in &siblings {
                    if let Some(t) = e.store.services(Some(&q.id)).into_iter().find(|t| t.name == s.name)
                        && running(e, &q.id, &t.name)
                        && e.effective_port(&t) == Some(port)
                    {
                        b.push(clash(&s.name, port, &q.name, &p.name, &q.name));
                    }
                }
            }
        }
        // A port main's + the offset can't reach: the service would get none.
        let theirs = e.store.services(Some(&parent.id));
        b.extend(range_check(e, p, &inst, &parent, env));
        let (db, shared_note) = db_check(e, p, &inst, &parent, env, window);
        b.extend(db);
        notes.extend(shared_note);
        // Values that still point at main's ports (names only; Forge's own names follow by themselves).
        let ports: BTreeSet<u16> = theirs.iter().filter(|s| !inst.pinned.contains(&s.name)).filter_map(|s| profiles::service_env(e, &s.id, env).port.or(s.port)).collect();
        let mut skip: BTreeSet<String> = ["PORT".to_string()].into();
        for x in e.store.edges(Some(&p.id)) {
            skip.insert(x.env_name.clone());
            skip.extend(x.derive.keys().cloned());
        }
        let mine: Vec<String> = e.store.services(Some(&p.id)).into_iter().map(|s| s.id).collect();
        skip.extend(e.store.links().into_iter().filter(|l| mine.contains(&l.from_service_id)).map(|l| l.env_name));
        let mut names: Vec<String> = vec![];
        let mut seen: Vec<u16> = vec![];
        for s in &mine {
            let vals = crate::ext::envplus::layers::layered_values(e, p, s, env).unwrap_or_default();
            let (n, ps) = stale(&vals, &ports, &skip);
            for x in n {
                if !names.contains(&x) {
                    names.push(x);
                }
            }
            for x in ps {
                if !seen.contains(&x) {
                    seen.push(x);
                }
            }
        }
        if !names.is_empty() && !window {
            // Which names say main's ports would tell an agent something about their values: the window only.
            notes.push(hidden(&parent.name));
        } else if !names.is_empty() {
            let ports_s: Vec<String> = seen.iter().map(|x| x.to_string()).collect();
            notes.push(format!(
                "{} still {} {}'s {} {}: make {} or pin the service.",
                names.join(", "),
                if names.len() == 1 { "says" } else { "say" },
                parent.name,
                if seen.len() == 1 { "port" } else { "ports" },
                ports_s.join(", "),
                if names.len() == 1 { "it a link" } else { "them links" }
            ));
        }
        let shared: BTreeSet<&str> = e
            .store
            .resources(Some(&p.id))
            .iter()
            .filter(|r| r.project_id.as_deref() == Some(&p.id))
            .map(|r| match base_kind(&r.kind) {
                "opensearch" => "OpenSearch",
                "s3" => "S3",
                _ => "",
            })
            .filter(|x| !x.is_empty())
            .collect::<Vec<_>>()
            .into_iter()
            .collect();
        if !shared.is_empty() {
            let list: Vec<&str> = shared.into_iter().collect();
            notes.push(format!(
                "{} {} shared with {}: give {} its own index prefix or bucket name to keep them apart.",
                list.join(" and "),
                if list.len() == 1 { "is" } else { "are" },
                parent.name,
                p.name
            ));
        }
    } else {
        // Main starting: a pinned service of a running instance holds the same port.
        let mine = e.store.services(Some(&p.id));
        for c in children(e, &p.id) {
            let Some(ip) = e.store.project(&c.id) else { continue };
            for name in &c.pinned {
                let Some(s) = mine.iter().find(|s| &s.name == name) else { continue };
                let o = profiles::service_env(e, &s.id, env);
                if !o.enabled {
                    continue;
                }
                let Some(port) = o.port.or(s.port) else { continue };
                if let Some(t) = e.store.services(Some(&c.id)).into_iter().find(|t| &t.name == name)
                    && running(e, &c.id, name)
                    && e.effective_port(&t) == Some(port)
                {
                    b.push(clash(name, port, &p.name, &ip.name, &ip.name));
                }
            }
        }
    }
    (b, notes)
}

// git ----------------------------------------------------------------------------------------------------------------

pub(crate) fn git(dir: &Path, args: &[&str]) -> (i32, String) {
    let mut c = std::process::Command::new("git");
    // No file-system monitor, no hooks: both would run a program the folder's own `.git/config` names.
    c.arg("-C").arg(dir).args(crate::ext::git::safe_git_args(dir)).args(args).env("GIT_TERMINAL_PROMPT", "0").env("LC_ALL", "C");
    match crate::supervisor::run_capture(&mut c, Duration::from_secs(120)) {
        Ok((code, out)) => (code, out),
        Err(e) => (-1, e),
    }
}

pub(crate) fn need_git() -> R<()> {
    platform::which("git").map(|_| ()).ok_or_else(|| "git isn't installed (or not on PATH), so Forge can't make a worktree. Install git and try again.".into())
}

/// `/`-separated, without Windows' `\\?\` prefix, canonical when it exists: how Forge stores and compares paths.
pub fn norm(p: &Path) -> String {
    let c = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let s = c.to_string_lossy();
    let s = s.strip_prefix(r"\\?\").unwrap_or(&s).replace('\\', "/");
    let s = s.trim_end_matches('/').to_string();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

pub(crate) fn last(out: &str) -> String {
    let t = out.trim();
    let n = t.chars().count();
    if n > 300 { t.chars().skip(n - 300).collect() } else { t.to_string() }
}

/// The repo a project lives in, and where the project is inside it (`.` or a monorepo folder).
pub(crate) fn repo_of(p: &Project) -> R<(PathBuf, String)> {
    let dir = platform::native_path(&p.path);
    let (code, out) = git(&dir, &["rev-parse", "--show-toplevel"]);
    if code != 0 {
        return Err(format!(
            "{} isn't a git repo, so a task can't get its own branch and worktree. Work on it in the project folder instead (set the task to Doing, and mark it done once its checks pass), or make the folder a git repo with a first commit to give tasks their own branch.",
            p.name
        ));
    }
    let top = PathBuf::from(out.lines().next().unwrap_or("").trim());
    let rel = dir.canonicalize().ok().zip(top.canonicalize().ok()).and_then(|(d, t)| d.strip_prefix(&t).ok().map(|r| r.to_string_lossy().replace('\\', "/"))).unwrap_or_default();
    Ok((top, if rel.is_empty() { ".".into() } else { rel }))
}

/// `git worktree list --porcelain`: (folder, branch without refs/heads/).
pub fn parse_worktrees(out: &str) -> Vec<(String, Option<String>)> {
    let mut v: Vec<(String, Option<String>)> = vec![];
    for l in out.lines() {
        if let Some(w) = l.strip_prefix("worktree ") {
            v.push((w.trim().to_string(), None));
        } else if let Some(b) = l.strip_prefix("branch ")
            && let Some(last) = v.last_mut()
        {
            last.1 = Some(b.trim().strip_prefix("refs/heads/").unwrap_or(b.trim()).to_string());
        }
    }
    v
}

// create -------------------------------------------------------------------------------------------------------------

/// How a new instance gets its folder.
pub enum Source {
    /// An existing worktree of the parent's repo (its root, or the project's folder inside it).
    Path(String),
    /// A branch checked out into `data/worktrees/<parent>/<slug>`; `new_branch`: made from HEAD when missing.
    Branch { branch: String, new_branch: bool },
}

/// The environment an instance starts in: the parent's when it is local, else the first local one it has.
fn local_env(e: &Engine, parent: &Project) -> String {
    if profiles::safety(e, &parent.id, &parent.run_env) == Safety::Local {
        return parent.run_env.clone();
    }
    let slugs = crate::ext::envplus::layers::env_slugs(e, parent);
    ["local", "dev", "test"].iter().map(|x| x.to_string()).chain(slugs).find(|x| profiles::safety(e, &parent.id, x) == Safety::Local).unwrap_or_else(|| "dev".into())
}

/// The folder under `worktrees/<project>/` that holds the tasks' worktrees.
pub const TASKS: &str = "tasks";

/// Instances are made of main projects only.
fn not_an_instance(e: &Engine, parent: &Project) -> R<()> {
    if get(e, &parent.id).is_some() {
        return Err(format!("{} is an instance itself: make instances of the main project.", parent.name));
    }
    Ok(())
}

/// What v1 promises, said at create and in the tool's description.
pub const PROMISE: &str = "Postgres, MySQL, Mongo and Valkey connections get a database of the instance's own; OpenSearch and S3 (LocalStack) stay shared with main unless you give the instance its own index prefix or bucket name. It runs only in local environments.";

/// Makes an instance of `parent` from a worktree folder of the person's or a branch.
pub fn create(e: &Engine, parent_id: &str, from: Source) -> R<Value> {
    let parent = e.project(parent_id)?;
    not_an_instance(e, &parent)?;
    need_git()?;
    let (top, rel) = repo_of(&parent).map_err(|_| format!("{} isn't in a git repo, so it can't have worktree instances.", parent.name))?;
    let (_, out) = git(&top, &["worktree", "list", "--porcelain"]);
    let trees = parse_worktrees(&out);
    let at = |root: &Path| if rel == "." { root.to_path_buf() } else { root.join(&rel) };
    match from {
        Source::Path(path) => {
            let want = norm(&platform::native_path(&path));
            let found = trees.iter().find(|(w, _)| norm(Path::new(w)) == want || norm(&at(Path::new(w))) == want);
            let Some((root, branch)) = found else {
                return Err(format!("{path} isn't a worktree of {}'s repo (git worktree list doesn't name it). Make one with git worktree add, or give a branch instead.", parent.name));
            };
            if norm(Path::new(root)) == norm(&top) {
                return Err(format!("{path} is {}'s own checkout: give another worktree, or a branch.", parent.name));
            }
            let label = branch.clone().unwrap_or_else(|| Path::new(root).file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| "worktree".into()));
            let (p, notes) = create_at(e, &parent, &at(Path::new(root)), branch.as_deref().or(Some(&label)), "worktree")?;
            Ok(created(e, &p, notes))
        }
        Source::Branch { branch, new_branch } => {
            let branch = branch.trim().to_string();
            if branch.is_empty() || branch.starts_with('-') || git(&top, &["check-ref-format", "--branch", &branch]).0 != 0 {
                return Err(format!("`{branch}` isn't a branch name git accepts."));
            }
            // `tasks` is the tasks' own folder (`worktrees/<project>/tasks/<slug>`).
            let slug = match store::slug(&branch) {
                x if x == TASKS => format!("branch-{x}"),
                x => x,
            };
            let wt = e.data.join("worktrees").join(&parent.id).join(&slug);
            let wt_s = wt.to_string_lossy().replace('\\', "/");
            if let Some((root, _)) = trees.iter().find(|(_, b)| b.as_deref() == Some(&branch)) {
                // Checked out already somewhere: use that worktree (git allows a branch in one place only).
                if norm(Path::new(root)) == norm(&top) {
                    return Err(format!("{branch} is checked out in {}'s own folder: switch that folder to another branch first, or pick another branch.", parent.name));
                }
                let (p, notes) = create_at(e, &parent, &at(Path::new(root)), Some(&branch), "worktree")?;
                return Ok(created(e, &p, notes));
            }
            if wt.exists() {
                return Err(format!("{wt_s} exists and isn't a worktree of {branch}: move or delete that folder, then try again."));
            }
            let (has, _) = git(&top, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]);
            if has != 0 && !new_branch {
                return Err(format!("{} has no branch called {branch}: say newBranch to make it from the current commit.", parent.name));
            }
            if let Some(dir) = wt.parent() {
                std::fs::create_dir_all(dir).map_err(|x| format!("{}: {x}", dir.display()))?;
            }
            let (code, out) = if has == 0 { git(&top, &["worktree", "add", &wt_s, &branch]) } else { git(&top, &["worktree", "add", "-b", &branch, &wt_s, "HEAD"]) };
            if code != 0 {
                return Err(format!("git worktree add failed: {}", last(&out)));
            }
            match create_at(e, &parent, &at(&wt), Some(&branch), "worktree") {
                Ok((p, notes)) => Ok(created(e, &p, notes)),
                Err(x) => {
                    // Fresh and clean: no --force needed; a branch made here goes again.
                    git(&top, &["worktree", "remove", &wt_s]);
                    if has != 0 {
                        git(&top, &["branch", "-d", &branch]);
                    }
                    Err(x)
                }
            }
        }
    }
}

fn created(e: &Engine, p: &Project, notes: Vec<String>) -> Value {
    let mut v = view(e, p);
    v["notes"] = json!(notes);
    v
}

/// The git worktrees of `parent`'s repo that aren't a Forge project or instance yet: `[{path (the worktree's root),
/// folder (the project's folder in it, by the repo-relative rule create uses), branch|null, main (the repo's own
/// checkout: never offered), exists}]`. Read only (`git worktree list`).
pub fn worktrees(e: &Engine, parent_id: &str) -> R<Value> {
    let parent = e.project(parent_id)?;
    not_an_instance(e, &parent)?;
    need_git()?;
    let (top, rel) = repo_of(&parent).map_err(|_| format!("{} isn't in a git repo, so it has no worktrees.", parent.name))?;
    let (code, out) = git(&top, &["worktree", "list", "--porcelain"]);
    if code != 0 {
        return Err(format!("git worktree list failed: {}", last(&out)));
    }
    let at = |root: &Path| if rel == "." { root.to_path_buf() } else { root.join(&rel) };
    let list: Vec<Value> = parse_worktrees(&out)
        .into_iter()
        .filter_map(|(root, branch)| {
            let folder = at(Path::new(&root));
            let main = norm(Path::new(&root)) == norm(&top);
            if !main && e.store.project(&norm(&folder)).is_some() {
                return None;
            }
            Some(json!({"path": root.replace('\\', "/"), "folder": folder.to_string_lossy().replace('\\', "/"), "branch": branch, "main": main, "exists": folder.is_dir()}))
        })
        .collect();
    Ok(json!(list))
}

/// What `create` would give, changing nothing: no row, no folder, no database, and only git calls that read (`worktree
/// list`, `check-ref-format`, `rev-parse`). Refused with create's own sentence where create would refuse before it
/// writes. `existing`: the folder is that instance already (create gives it back). The slot is the one create would
/// pick now; another create first can take it (the answer says so).
pub fn preview(e: &Engine, parent_id: &str, from: &Source) -> R<Value> {
    let parent = e.project(parent_id)?;
    not_an_instance(e, &parent)?;
    need_git()?;
    let (top, rel) = repo_of(&parent).map_err(|_| format!("{} isn't in a git repo, so it can't have worktree instances.", parent.name))?;
    let (_, out) = git(&top, &["worktree", "list", "--porcelain"]);
    let trees = parse_worktrees(&out);
    let at = |root: &Path| if rel == "." { root.to_path_buf() } else { root.join(&rel) };
    // (folder it would use, branch, makes a worktree, makes the branch)
    let (folder, branch, new_tree, new_branch): (PathBuf, Option<String>, bool, bool) = match from {
        Source::Path(path) => {
            let want = norm(&platform::native_path(path));
            let found = trees.iter().find(|(w, _)| norm(Path::new(w)) == want || norm(&at(Path::new(w))) == want);
            let Some((root, branch)) = found else {
                return Err(format!("{path} isn't a worktree of {}'s repo (git worktree list doesn't name it). Make one with git worktree add, or give a branch instead.", parent.name));
            };
            if norm(Path::new(root)) == norm(&top) {
                return Err(format!("{path} is {}'s own checkout: give another worktree, or a branch.", parent.name));
            }
            let label = branch.clone().unwrap_or_else(|| Path::new(root).file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| "worktree".into()));
            (at(Path::new(root)), Some(label), false, false)
        }
        Source::Branch { branch, new_branch } => {
            let branch = branch.trim().to_string();
            if branch.is_empty() || branch.starts_with('-') || git(&top, &["check-ref-format", "--branch", &branch]).0 != 0 {
                return Err(format!("`{branch}` isn't a branch name git accepts."));
            }
            let slug = match store::slug(&branch) {
                x if x == TASKS => format!("branch-{x}"),
                x => x,
            };
            let wt = e.data.join("worktrees").join(&parent.id).join(&slug);
            if let Some((root, _)) = trees.iter().find(|(_, b)| b.as_deref() == Some(&branch)) {
                if norm(Path::new(root)) == norm(&top) {
                    return Err(format!("{branch} is checked out in {}'s own folder: switch that folder to another branch first, or pick another branch.", parent.name));
                }
                (at(Path::new(root)), Some(branch), false, false)
            } else {
                if wt.exists() {
                    return Err(format!("{} exists and isn't a worktree of {branch}: move or delete that folder, then try again.", wt.to_string_lossy().replace('\\', "/")));
                }
                let (has, _) = git(&top, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]);
                if has != 0 && !new_branch {
                    return Err(format!("{} has no branch called {branch}: say newBranch to make it from the current commit.", parent.name));
                }
                (at(&wt), Some(branch), true, has != 0)
            }
        }
    };
    let path_s = norm(&folder);
    if let Some(p) = e.store.project(&path_s) {
        return match get(e, &p.id) {
            Some(i) if i.parent == parent.id && i.origin == "worktree" => Ok(json!({"preview": true, "existing": p.id, "id": p.id, "name": p.name, "path": p.path, "notes": [format!("{} is {} already: Forge gives it back as it is.", path_s, p.name)]})),
            Some(i) if i.origin == "task" => Err(format!("{path_s} is a task's folder ({}): it goes when the task is finished or abandoned.", p.name)),
            _ => Err(format!("{path_s} is already the Forge project {}: remove it there first.", p.name)),
        };
    }
    if !new_tree && !folder.is_dir() {
        return Err(format!("{} isn't in the worktree (is the project folder committed?)", folder.display()));
    }
    let label = branch.clone().unwrap_or_else(|| "worktree".into());
    let id = new_id(e, &parent, &label, "worktree")?;
    let name = format!("{} · {label}", parent.name);
    let pinned = pinned_at_create(e, &parent);
    let used: Vec<u16> = children(e, &parent.id).iter().map(|i| i.slot).collect();
    let slot = choose_slot(&wanted_ports(e, &parent.id, &pinned), &saved_ports(e, None), &used)
        .ok_or_else(|| format!("{} has no free slot for another instance (9 at most, and each one's ports must be free): remove one first.", parent.name))?;
    let services: Vec<Value> = e
        .store
        .services(Some(&parent.id))
        .into_iter()
        .map(|s| {
            let pin = pinned.contains(&s.name);
            let why = if pin { has_literal(e, &s).map(|p| format!("its command sets port {p}, so it keeps {}'s port and runs one at a time with it", parent.name)) } else { None };
            json!({"name": s.name, "mainPort": s.port, "port": if pin { s.port } else { s.port.and_then(|p| shifted(p, slot)) }, "pinned": pin, "why": why})
        })
        .collect();
    let (own, shared) = own_and_shared_kinds(e, &parent);
    let mut notes = slot_notes(&parent, &name, slot, &pinned);
    notes.extend(own.iter().map(|k| format!("{name} has its own {k} database")));
    notes.push(PROMISE.into());
    Ok(json!({
        "preview": true, "id": id, "name": name, "path": path_s, "branch": branch, "slot": slot, "portOffset": slot * STEP,
        "runEnv": local_env(e, &parent), "services": services, "pinned": pinned, "databases": own, "sharedWithMain": shared,
        "makes": {"worktree": new_tree, "branch": new_branch}, "notes": notes,
        "slotNote": "This is the slot Forge would pick now; a branch made first can take it.",
    }))
}

/// What a removed project (or instance) left under an id: values in the vault (`project:<id>`, `service:<id>:*`,
/// `instance:<id>`), or a tenant name `dbTenants` records for it (its plain name for a project no longer registered,
/// or its hashed one for anything). A new instance under that id would inherit those values and that database.
fn id_has_traces(e: &Engine, id: &str) -> bool {
    let svc = format!("service:{id}:");
    let vals: bool = e
        .store
        .with(|c| {
            c.query_row(
                "SELECT EXISTS(SELECT 1 FROM vault WHERE owner IN (?1, ?2) OR substr(owner, 1, length(?3)) = ?3)",
                params![format!("project:{id}"), format!("instance:{id}"), svc],
                |r| r.get(0),
            )
        })
        .unwrap_or(true);
    if vals {
        return true;
    }
    let plain = crate::containers::tenant(id);
    tenant_owner(e, &crate::containers::tenant_hashed(id)).is_some() || tenant_owner(e, &plain).is_some_and(|o| o == id || e.store.project(&o).is_none())
}

/// The id a new instance of `parent` named `label` gets: `<parent>-<slug>`, or the next free suffix (an id a removed
/// instance or project left values or a database under is skipped: its tenant would be that database, old data and
/// all). A task never takes a registered id.
fn new_id(e: &Engine, parent: &Project, label: &str, origin: &str) -> R<String> {
    let base = format!("{}-{}", parent.id, store::slug(label));
    let left = e.store.setting(LEFTOVERS).and_then(|v| v.as_object().map(|m| m.keys().cloned().collect::<BTreeSet<String>>())).unwrap_or_default();
    let taken = |id: &str| e.store.project(id).is_some() || crate::ext::envplus::files::id_in_use(e, id) || left.contains(id) || id_has_traces(e, id);
    if origin == "task" && e.store.project(&base).is_some() {
        return Err(format!("{base} is already a Forge project, so the task can't use that id: remove it there first."));
    }
    let mut id = base.clone();
    let mut n = 2;
    while taken(&id) {
        if n > 999 {
            return Err(format!("{} has no free id for an instance of {label}: pick another branch name.", parent.name));
        }
        id = format!("{base}-{n}");
        n += 1;
    }
    Ok(id)
}

/// The services a new instance keeps main's port for: those whose command (or an environment's) has a port in it.
fn pinned_at_create(e: &Engine, parent: &Project) -> Vec<String> {
    e.store.services(Some(&parent.id)).into_iter().filter(|s| has_literal(e, s).is_some()).map(|s| s.name).collect()
}

/// The notes a create gives about slot and pins (the same words for a preview).
fn slot_notes(parent: &Project, name: &str, slot: u16, pinned: &[String]) -> Vec<String> {
    let mut notes = vec![format!("{name} runs beside {} with every port moved by {} (slot {slot}).", parent.name, STEP * slot)];
    if !pinned.is_empty() {
        notes.push(format!("{} {} main's port (a port in the command): only one of {} and {name} runs {} at a time.", pinned.join(", "), if pinned.len() == 1 { "keeps" } else { "keep" }, parent.name, if pinned.len() == 1 { "it" } else { "them" }));
    }
    notes
}

/// The database kinds a new instance of `parent` gets a database of its own for (its connections to Forge's shared
/// containers of a tenant kind, in a local environment), and the shared kinds it keeps sharing with main.
fn own_and_shared_kinds(e: &Engine, parent: &Project) -> (Vec<String>, Vec<String>) {
    let res = e.store.resources(None);
    let (mut own, mut shared): (BTreeSet<String>, BTreeSet<String>) = Default::default();
    for x in e.store.edges(Some(&parent.id)) {
        let Some(r) = res.iter().find(|r| r.id == x.resource_id && r.mode == "shared") else { continue };
        if !TENANT_KINDS.contains(&base_kind(&r.kind)) {
            shared.insert(base_kind(&r.kind).to_string());
        } else if crate::engine::vault_envs(&x.envs).into_iter().any(|v| profiles::safety(e, &parent.id, &v) == Safety::Local) {
            own.insert(base_kind(&r.kind).to_string());
        }
    }
    (own.into_iter().collect(), shared.into_iter().collect())
}

/// Registers the instance at `path` (a worktree folder of the parent's repo). Used by `create` and by tasks.
pub fn create_at(e: &Engine, parent: &Project, path: &Path, branch: Option<&str>, origin: &str) -> R<(Project, Vec<String>)> {
    not_an_instance(e, parent)?;
    if !path.is_dir() {
        return Err(format!("{} isn't in the worktree (is the project folder committed?)", path.display()));
    }
    let c = path.canonicalize().map_err(|x| format!("{}: {x}", path.display()))?;
    let s = c.to_string_lossy();
    let path_s = s.strip_prefix(r"\\?\").unwrap_or(&s).replace('\\', "/");
    if let Some(p) = e.store.project(&path_s) {
        // The same worktree again from the person: the same instance. A task always gets a fresh one (its undo and
        // teardown remove what it made, never someone else's).
        return match get(e, &p.id) {
            Some(i) if i.parent == parent.id && origin == "worktree" && i.origin == "worktree" => Ok((p, vec![])),
            Some(i) if i.origin == "task" && origin == "worktree" => Err(format!("{path_s} is a task's folder ({}): it goes when the task is finished or abandoned.", p.name)),
            _ => Err(format!("{path_s} is already the Forge project {}: remove it there first.", p.name)),
        };
    }
    if path_s == parent.path {
        return Err("the worktree resolved to the project itself".into());
    }
    let label = branch.map(String::from).unwrap_or_else(|| c.file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or_else(|| "worktree".into()));
    let id = new_id(e, parent, &label, origin)?;
    let pinned = pinned_at_create(e, parent);
    // The slot is chosen and saved under the lock `refresh` holds: two creates never pick overlapping ports.
    let one = REFRESH.lock().unwrap_or_else(|x| x.into_inner());
    let used: Vec<u16> = children(e, &parent.id).iter().map(|i| i.slot).collect();
    let slot = choose_slot(&wanted_ports(e, &parent.id, &pinned), &saved_ports(e, None), &used)
        .ok_or_else(|| format!("{} has no free slot for another instance (9 at most, and each one's ports must be free): remove one first.", parent.name))?;
    let project = Project {
        id: id.clone(),
        name: format!("{} · {label}", parent.name),
        path: path_s.clone(),
        stack: parent.stack.clone(),
        stacks: parent.stacks.clone(),
        kind: parent.kind.clone(),
        group_id: None,
        run_env: local_env(e, parent),
        folder: parent.folder.clone(),
        created_at: store::now(),
    };
    e.store.insert_project(&project)?;
    let r = e.store.with(|c| {
        c.execute(
            "INSERT INTO instances(project_id, parent_id, slot, branch, origin, pinned, created_at) VALUES(?,?,?,?,?,?,?)",
            params![id, parent.id, slot, branch, origin, serde_json::to_string(&pinned).unwrap_or_else(|_| "[]".into()), store::now()],
        )
    });
    if let Err(x) = r {
        let _ = e.store.delete_project(&id);
        return Err(x);
    }
    // The instance's services (with their moved ports) are saved before another create picks a slot.
    let first = refresh_locked(e, &id, false);
    drop(one);
    if let Err(x) = first {
        let _ = e.store.delete_project(&id);
        return Err(x);
    }
    e.join_active_workspace(&project);
    let mut notes = slot_notes(parent, &project.name, slot, &pinned);
    match refresh(e, &id, true) {
        Ok(n) => notes.extend(n),
        Err(x) => {
            refresh(e, &id, false).inspect_err(|_| {
                let _ = e.store.delete_project(&id);
            })?;
            notes.push(format!("Its own databases are made on its first start ({x})."));
        }
    }
    notes.push(PROMISE.into());
    e.store.add_event("instance.created", Some(&id), None, &format!("{} made from {}{}", project.name, parent.name, branch.map(|b| format!(" ({b})")).unwrap_or_default()));
    e.bump();
    Ok((project, notes))
}

/// An instance as the window lists it under its parent.
pub fn view(e: &Engine, p: &Project) -> Value {
    let i = get(e, &p.id);
    let services: Vec<Value> = e
        .store
        .services(Some(&p.id))
        .into_iter()
        .map(|s| json!({"name": s.name, "port": e.effective_port(&s), "running": running(e, &p.id, &s.name), "pinned": i.as_ref().is_some_and(|i| i.pinned.contains(&s.name))}))
        .collect();
    let dbs: Vec<String> = e.store.resources(Some(&p.id)).into_iter().filter(|r| r.project_id.as_deref() == Some(&p.id) && TENANT_KINDS.contains(&base_kind(&r.kind))).map(|r| r.kind).collect();
    json!({
        "id": p.id, "name": p.name, "path": p.path, "runEnv": p.run_env,
        "parent": i.as_ref().map(|i| i.parent.clone()), "branch": i.as_ref().and_then(|i| i.branch.clone()), "slot": i.as_ref().map(|i| i.slot),
        "origin": i.as_ref().map(|i| i.origin.clone()), "pinned": i.as_ref().map(|i| i.pinned.clone()).unwrap_or_default(),
        "shared": i.as_ref().map(|i| i.shared.clone()).unwrap_or_default(),
        "portOffset": i.as_ref().map(|i| i.slot * STEP), "services": services, "running": services.iter().any(|s| s["running"] == true),
        "databases": dbs, "createdAt": i.as_ref().map(|i| i.created_at),
    })
}

/// Names whose value may point at the parent's database on purpose (the window only; never an agent's).
pub fn set_shared(e: &Engine, id: &str, names: &[String]) -> R<Value> {
    let p = e.project(id)?;
    get(e, id).ok_or_else(|| format!("{} isn't a worktree instance", p.name))?;
    if let Some(bad) = names.iter().find(|x| !crate::vault::valid_name(x)) {
        return Err(format!("`{bad}` isn't a name Forge can set"));
    }
    let mut v: Vec<String> = names.to_vec();
    v.sort();
    v.dedup();
    e.store.with(|c| c.execute("UPDATE instances SET shared=? WHERE project_id=?", params![serde_json::to_string(&v).unwrap_or_else(|_| "[]".into()), id]))?;
    e.store.add_event("instance.shared", Some(id), None, &format!("{}: {} marked as shared with the main project", p.name, if v.is_empty() { "nothing".into() } else { v.join(", ") }));
    e.bump();
    Ok(view(e, &p))
}

/// Changes which services keep main's port.
pub fn set_pinned(e: &Engine, id: &str, pinned: &[String]) -> R<Value> {
    let p = e.project(id)?;
    let i = get(e, id).ok_or_else(|| format!("{} isn't a worktree instance", p.name))?;
    let names: Vec<String> = e.store.services(Some(&i.parent)).into_iter().map(|s| s.name).collect();
    if let Some(bad) = pinned.iter().find(|x| !names.contains(x)) {
        return Err(format!("{} has no service {bad}", p.name));
    }
    let mut v: Vec<String> = pinned.to_vec();
    v.sort();
    v.dedup();
    set_pinned_row(e, id, &v)?;
    refresh(e, id, false)?;
    e.bump();
    Ok(view(e, &p))
}

// remove -------------------------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct RemoveOpts {
    /// Drop its own databases (the window only, with `confirm` = its name).
    pub drop_database: bool,
    pub confirm: Option<String>,
    /// Remove its worktree folder (only when `git status --porcelain` is empty; never forced). The branch stays.
    pub remove_worktree: bool,
    /// Why a kept database is left (shown with the leftovers).
    pub reason: Option<String>,
}

type Er = (u16, String);

/// Stops the instance, unregisters it, forgets its own values; its database stays (listed as a leftover) unless
/// dropped; its folder goes only when asked and clean; its branch always stays.
pub fn remove(e: &Engine, id: &str, o: RemoveOpts) -> Result<Value, Er> {
    let p = e.project(id).map_err(|x| (404, x))?;
    let inst = get(e, id).ok_or((400, format!("{} isn't a worktree instance", p.name)))?;
    if o.drop_database && o.confirm.as_deref().map(str::trim) != Some(p.name.as_str()) {
        return Err((400, format!("Type {} to drop its database.", p.name)));
    }
    let root = {
        let (code, out) = git(&platform::native_path(&p.path), &["rev-parse", "--show-toplevel"]);
        (code == 0).then(|| PathBuf::from(out.lines().next().unwrap_or("").trim()))
    };
    if o.remove_worktree {
        let Some(root) = &root else { return Err((409, format!("{} isn't a git worktree any more, so Forge won't remove its folder.", p.path))) };
        // Untracked files listed whatever the person's git config says (`status.showUntrackedFiles=no` would hide
        // them, and with them the ignored ones).
        let (code, st) = git(root, &["-c", "status.showUntrackedFiles=normal", "status", "--porcelain", "--untracked-files=normal"]);
        if code != 0 || !st.trim().is_empty() {
            return Err((409, format!("{} has changes nobody committed, so Forge won't remove its folder: commit or discard them there first (or keep the folder).", root.display())));
        }
        // Files git ignores (local value files, a local SQLite file, uploads) go with the folder: refused while there
        // are any outside dependency and build folders. Paths only.
        let (code, st) = git(root, &["-c", "status.showUntrackedFiles=normal", "status", "--porcelain", "--untracked-files=normal", "--ignored"]);
        let kept = ignored_kept(&st);
        if code != 0 || !kept.is_empty() {
            return Err((409, format!(
                "{} has files git ignores that deleting the folder would lose: {}. Move or delete them yourself first, or keep the folder.",
                root.display(),
                kept.join(", ")
            )));
        }
        // Another project's folder inside this worktree (a monorepo's other app, another instance of the branch).
        let r = norm(root);
        let inside: Vec<String> = e.store.projects().into_iter().filter(|q| q.id != id && (q.path == r || q.path.starts_with(&format!("{r}/")))).map(|q| q.name).collect();
        if !inside.is_empty() {
            return Err((409, format!("{} also holds {}, so Forge won't remove the folder: remove {} first, or keep the folder.", root.display(), inside.join(", "), if inside.len() == 1 { "it" } else { "them" })));
        }
    }
    let dbs = own_dbs(e, id);
    let kinds: Vec<String> = dbs.iter().map(|d| d.0.clone()).collect();
    let tenant = dbs.iter().find_map(|d| d.1.clone());
    if o.drop_database {
        // Only a database recorded as this instance's own, by the name it was made with: otherwise nothing at all.
        if let Some(m) = dbs.iter().find_map(|(_, t)| drop_refusal(e, id, &p.name, t.as_deref())) {
            return Err((409, m));
        }
    }
    let _ = e.stop(id, None);
    let mut done = vec![];
    if o.drop_database {
        for k in &kinds {
            e.tenants.deprovision(k, id).map_err(|m| (500, format!("couldn't drop {}'s {} database, so it stays registered: {m}", p.name, base_kind(k))))?;
            let _ = e.store.delete_resource(&format!("{id}:{k}"));
            done.push(format!("Dropped {}'s {} database", p.name, base_kind(k)));
        }
        forget_leftover(e, id);
    }
    e.remove_project_with(id, false, crate::engine::EnvFiles::Keep)?;
    if !o.drop_database && !kinds.is_empty() {
        // After the unregister (which records it with the plain reason): this removal's reason and time win.
        let reason = o.reason.clone().unwrap_or_else(|| format!("left by removed instance {}", p.name));
        record_leftover(e, &p, &inst, &kinds, tenant.as_deref(), &reason);
        done.push(format!("Kept {}'s database ({reason})", p.name));
    }
    done.push(format!("Removed {}", p.name));
    let mut removed_folder = false;
    if o.remove_worktree
        && let Some(root) = &root
        && let Some(parent) = e.store.project(&inst.parent)
    {
        let dir = repo_of(&parent).map(|x| x.0).unwrap_or_else(|_| root.clone());
        let r = root.to_string_lossy().replace('\\', "/");
        let (code, out) = git(&dir, &["worktree", "remove", &r]);
        git(&dir, &["worktree", "prune"]);
        if code == 0 {
            removed_folder = true;
            done.push(format!("Removed the worktree {r}"));
        } else {
            done.push(format!("Couldn't remove the worktree {r}: {}", last(&out)));
        }
    }
    if let Some(b) = &inst.branch {
        done.push(format!("Kept the branch {b}"));
    }
    e.bump();
    Ok(json!({"removed": id, "droppedDatabase": o.drop_database && !kinds.is_empty(), "keptDatabases": if o.drop_database { vec![] } else { kinds }, "worktreeRemoved": removed_folder, "branch": inst.branch, "done": done}))
}

/// What an instance's removal needs after its project row is gone: its services (their values) and its own
/// databases still registered (recorded as left behind unless `remove` already recorded or dropped them).
pub struct Removal {
    project: Project,
    inst: Instance,
    services: Vec<Service>,
    kinds: Vec<String>,
    tenant: Option<String>,
}

/// Its own databases (rows written once each was made): kind and the tenant name recorded for it.
fn own_dbs(e: &Engine, id: &str) -> Vec<(String, Option<String>)> {
    e.store
        .resources(Some(id))
        .into_iter()
        .filter(|r| r.project_id.as_deref() == Some(id) && TENANT_KINDS.contains(&base_kind(&r.kind)))
        .map(|r| {
            let t = recorded_tenant(e, id, &r.info);
            (r.kind, t)
        })
        .collect()
}

#[cfg(test)]
fn own_kinds(e: &Engine, id: &str) -> Vec<String> {
    own_dbs(e, id).into_iter().map(|d| d.0).collect()
}

pub fn before_remove(e: &Engine, p: &Project, inst: Instance) -> Removal {
    let dbs = own_dbs(e, &p.id);
    Removal { project: p.clone(), services: e.store.services(Some(&p.id)), kinds: dbs.iter().map(|d| d.0.clone()).collect(), tenant: dbs.into_iter().find_map(|d| d.1), inst }
}

/// After the project row of an instance is gone (any path): its own values go (the local vault only), and a
/// database it kept is listed under leftovers.
pub fn after_remove(e: &Engine, r: Removal) {
    let id = &r.project.id;
    let mut owners = vec![format!("instance:{id}"), format!("project:{id}")];
    owners.extend(r.services.iter().map(|s| format!("service:{}", s.id)));
    for o in owners {
        for env in e.store.vault_envs(&o) {
            for (name, _) in e.store.vault_names(&o, &env) {
                let _ = e.store.vault_put(&o, &env, &name, None);
            }
        }
    }
    if !r.kinds.is_empty() {
        record_leftover(e, &r.project, &r.inst, &r.kinds, r.tenant.as_deref(), &format!("left by removed instance {}", r.project.name));
    }
}

/// Records (or brings up to date: kinds merged, reason and time the latest) a database an instance left behind,
/// with the tenant name recorded when it was made (null: none recorded, and a drop is refused).
fn record_leftover(e: &Engine, p: &Project, inst: &Instance, kinds: &[String], tenant: Option<&str>, reason: &str) {
    let mut m = e.store.setting(LEFTOVERS).filter(|v| v.is_object()).unwrap_or(json!({}));
    let mut all: Vec<String> = m.get(&p.id).map(|x| arr(&x["kinds"])).unwrap_or_default();
    for k in kinds {
        if !all.contains(k) {
            all.push(k.clone());
        }
    }
    let tenant = tenant.map(String::from).or_else(|| m.get(&p.id).and_then(|x| x["tenant"].as_str().map(String::from)));
    m[&p.id] = json!({
        "name": p.name, "parent": inst.parent, "kinds": all, "tenant": tenant,
        "reason": reason, "origin": inst.origin, "branch": inst.branch, "at": store::now(),
    });
    let _ = e.store.set_setting(LEFTOVERS, &m);
}

/// A leftover entry goes (its database was dropped).
fn forget_leftover(e: &Engine, id: &str) {
    let Some(mut m) = e.store.setting(LEFTOVERS).filter(|v| v.is_object()) else { return };
    if let Some(o) = m.as_object_mut()
        && o.remove(id).is_some()
    {
        let _ = e.store.set_setting(LEFTOVERS, &m);
    }
}

/// `git status --porcelain --ignored` lines `!! path`: the ignored paths outside dependency and build folders (at
/// most 10).
pub fn ignored_kept(st: &str) -> Vec<String> {
    const SKIP: &[&str] = &["node_modules", "target", "dist", "build", ".next", ".venv", "__pycache__", ".turbo", ".cache"];
    st.lines()
        .filter_map(|l| l.strip_prefix("!! "))
        .map(|x| x.trim().trim_matches('"').to_string())
        .filter(|x| !x.split('/').any(|c| SKIP.contains(&c)))
        .take(10)
        .collect()
}

/// Databases removed instances left behind: `[{id, name, parent, kinds, tenant, reason, origin, branch, at}]`.
pub fn leftovers(e: &Engine) -> Value {
    let m = e.store.setting(LEFTOVERS).and_then(|v| v.as_object().cloned()).unwrap_or_default();
    json!(m.into_iter().map(|(k, mut v)| { v["id"] = json!(k); v }).collect::<Vec<_>>())
}

/// Drops a leftover database (the window only, its name typed).
pub fn drop_leftover(e: &Engine, id: &str, confirm: Option<&str>) -> Result<Value, Er> {
    let mut m = e.store.setting(LEFTOVERS).filter(|v| v.is_object()).unwrap_or(json!({}));
    let Some(x) = m.get(id).cloned() else { return Err((404, format!("no database left by {id}"))) };
    let name = x["name"].as_str().unwrap_or(id).to_string();
    if confirm.map(str::trim) != Some(name.as_str()) {
        return Err((400, format!("Type {name} to drop its database.")));
    }
    if e.store.project(id).is_some() {
        return Err((409, format!("{name} is a project again: remove it from its instance list instead.")));
    }
    // The name recorded when it was made (never worked out again now), still recorded as this id's, and no
    // registered project's database.
    if let Some(m) = drop_refusal(e, id, &name, x["tenant"].as_str()) {
        return Err((409, m));
    }
    let kinds: Vec<String> = x["kinds"].as_array().map(|a| a.iter().filter_map(|k| k.as_str().map(String::from)).collect()).unwrap_or_default();
    for k in &kinds {
        e.tenants.deprovision(k, id).map_err(|m| (500, format!("couldn't drop {name}'s {} database: {m}", base_kind(k))))?;
    }
    if let Some(o) = m.as_object_mut() {
        o.remove(id);
    }
    let _ = e.store.set_setting(LEFTOVERS, &m);
    e.store.add_event("instance.leftover-dropped", None, Some(id), &format!("dropped the database {name} left"));
    e.bump();
    Ok(json!({"dropped": kinds, "id": id}))
}

// env tools on an instance -------------------------------------------------------------------------------------------

/// `env_names` on an instance: the names its services really get in `env` (names only), each with where it comes
/// from (the parent's name, or `this branch`).
pub fn env_names(e: &Engine, p: &Project, env: &str) -> R<Value> {
    let inst = get(e, &p.id).ok_or_else(|| format!("{} isn't a worktree instance", p.name))?;
    let parent = e.project(&inst.parent)?;
    let svcs: Vec<String> = e.store.services(Some(&p.id)).into_iter().map(|s| s.id).collect();
    let ids: Vec<Option<&str>> = if svcs.is_empty() { vec![None] } else { svcs.iter().map(|s| Some(s.as_str())).collect() };
    let mut m: BTreeMap<String, bool> = BTreeMap::new();
    for s in ids {
        for (k, (_, mine)) in crate::ext::envplus::layers::instance_sources(e, &parent, p, s, env)? {
            *m.entry(k).or_insert(false) |= mine;
        }
    }
    let names: Vec<Value> = m.into_iter().map(|(k, mine)| json!({"name": k, "from": if mine { "this branch".to_string() } else { parent.name.clone() }})).collect();
    Ok(json!({
        "instance": {"parent": parent.id}, "names": names,
        "note": format!("{} reads {}'s values; set_env_from_user and import_env set values for this branch only.", p.name, parent.name),
    }))
}

/// The environment a value file's name points at (`.env` -> the run environment, `.env.production` -> prod).
fn env_of_file(e: &Engine, p: &Project, name: &str) -> Option<String> {
    let base = name.strip_suffix(".local").unwrap_or(name);
    match base.strip_prefix(".env").unwrap_or("").trim_start_matches('.') {
        "" => Some(p.run_env.clone()),
        "development" | "dev" | "keys" => Some("dev".into()),
        "production" | "prod" => Some("prod".into()),
        "staging" | "stage" => Some("staging".into()),
        "test" => None,
        s => crate::ext::envplus::find_env(e, p, s),
    }
}

/// `import_env` on an instance: the values of the env files at the top of its folder go to `instance:<id>`; a name
/// the branch already has is kept. Names only come back.
pub fn import_env(e: &Engine, p: &Project, env: Option<&str>, files: Option<&[String]>, names: Option<&[String]>) -> R<Value> {
    let owner = format!("instance:{}", p.id);
    let mut imported: Vec<String> = vec![];
    let mut kept: Vec<String> = vec![];
    let mut here: BTreeSet<(String, String)> = BTreeSet::new();
    for (file, _) in crate::mcp::env_files(Path::new(&p.path)) {
        if files.is_some_and(|f| !f.iter().any(|x| x.trim_start_matches("./") == file)) {
            continue;
        }
        let Some(env) = env.map(String::from).or_else(|| env_of_file(e, p, &file)) else { continue };
        let bytes = std::fs::read(Path::new(&p.path).join(&file)).map_err(|x| format!("{file}: {x}"))?;
        let have = e.vault.values(&owner, &env)?;
        for (k, v) in crate::ext::envplus::dotenv::parse(&bytes).values() {
            if names.is_some_and(|o| !o.contains(&k)) {
                continue;
            }
            let key = (env.clone(), k.clone());
            if have.contains_key(&k) && !here.contains(&key) {
                if !kept.contains(&k) {
                    kept.push(k);
                }
                continue;
            }
            e.vault.set(&owner, &env, &k, &v)?;
            e.secret_given(&p.id, &k);
            here.insert(key);
            if !imported.contains(&k) {
                imported.push(k);
            }
        }
    }
    e.bump();
    Ok(json!({"imported": imported, "kept": kept, "into": "this branch"}))
}

// routes and tools ---------------------------------------------------------------------------------------------------

fn arr(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn from_args(b: &Value) -> R<Source> {
    let s = |k: &str| b.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|x| !x.is_empty()).map(String::from);
    match (s("path"), s("branch")) {
        (Some(p), None) => Ok(Source::Path(p)),
        (None, Some(br)) => Ok(Source::Branch { branch: br, new_branch: b.get("newBranch").and_then(|v| v.as_bool()).unwrap_or(false) }),
        (Some(_), Some(_)) => Err("give path or branch, not both".into()),
        (None, None) => Err("give path (an existing worktree) or branch".into()),
    }
}

pub fn list(e: &Engine, parent: &str) -> R<Value> {
    let p = e.project(parent)?;
    Ok(json!(children(e, &p.id).into_iter().filter_map(|i| e.store.project(&i.id)).map(|x| view(e, &x)).collect::<Vec<_>>()))
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Option<Result<Value, Er>> {
    let bad = |x: String| (400, x);
    let flag = |k: &str| b.get(k).and_then(|v| v.as_bool()).unwrap_or(false) || q.get(k).is_some_and(|v| v == "1" || v == "true");
    Some(match (m, seg) {
        (Method::Get, ["api", "projects", id, "instances"]) => list(e, id).map_err(|x| (404, x)),
        (Method::Get, ["api", "projects", id, "worktrees"]) => worktrees(e, id).map_err(bad),
        // `preview: true`: what create would give, changing nothing.
        (Method::Post, ["api", "projects", id, "instances"]) if b.get("preview").and_then(|v| v.as_bool()) == Some(true) => from_args(b).and_then(|f| preview(e, id, &f)).map_err(bad),
        (Method::Post, ["api", "projects", id, "instances"]) => from_args(b).and_then(|f| create(e, id, f)).map_err(bad),
        (Method::Get, ["api", "instances", "leftovers"]) => Ok(leftovers(e)),
        (Method::Delete, ["api", "instances", "leftovers", id]) => {
            if !crate::api::is_window_request() {
                return Some(Err((403, "Dropping a database is the person's, in the Forge window.".into())));
            }
            let c = b.get("confirm").and_then(|v| v.as_str()).or(q.get("confirm").map(String::as_str));
            drop_leftover(e, id, c)
        }
        (Method::Patch, ["api", "instances", id]) => (|| {
            let mut v = None;
            if b.get("shared").is_some() {
                // Saying a branch may use main's database is the person's.
                if !crate::api::is_window_request() {
                    return Err((403, "Marking values as shared with the main project is the person's, in the Forge window.".to_string()));
                }
                v = Some(set_shared(e, id, &arr(&b["shared"])).map_err(bad)?);
            }
            if b.get("pinned").is_some() || v.is_none() {
                v = Some(set_pinned(e, id, &arr(&b["pinned"])).map_err(bad)?);
            }
            Ok(v.unwrap_or(Value::Null))
        })(),
        (Method::Delete, ["api", "instances", id]) => {
            let (drop, wt) = (flag("dropDatabase"), flag("removeWorktree"));
            if !crate::api::is_window_request() {
                return Some(Err((403, "Removing a worktree instance is the person's, in the Forge window.".into())));
            }
            let confirm = b.get("confirm").and_then(|v| v.as_str()).map(String::from).or(q.get("confirm").cloned());
            remove(e, id, RemoveOpts { drop_database: drop, confirm, remove_worktree: wt, reason: None })
        }
        _ => return None,
    })
}

pub fn tools() -> Vec<Value> {
    let pid = crate::mcp::s("Forge project id of the main project (list_projects shows them)");
    vec![
        crate::mcp::tool("list_instances", "The worktree instances of a project: each one's id (use it with start, stop, logs), branch, folder, port offset, which services keep main's port (pinned), its own databases and whether it runs.", json!({"projectId": pid.clone()}), &["projectId"]),
        crate::mcp::tool(
            "create_instance",
            &format!("Run a branch of a project beside its main checkout: Forge makes a worktree for `branch` (or uses an existing worktree at `path`), registers it as its own project (start it with start, by the returned id) with every port moved by 100 × its slot and the project's services, connections, links, hooks and environments copied (and copied again at each start). Values are read from the main project; Forge writes only the instance's own database URLs. {PROMISE} A service whose command has a port in it keeps main's port (pinned) and runs one at a time with main. Removing an instance is the person's, in the Forge window."),
            json!({"projectId": pid, "branch": crate::mcp::s("branch to run (checked out into Forge's worktrees folder)"), "newBranch": crate::mcp::b("make the branch from the current commit when it doesn't exist"), "path": crate::mcp::s("an existing worktree folder of the project's repo, instead of branch")}),
            &["projectId"],
        ),
    ]
}

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    match name {
        "list_instances" => Some(crate::mcp::req(a, "projectId").and_then(|p| list(e, p))),
        "create_instance" => Some(crate::mcp::req(a, "projectId").and_then(|p| from_args(a).and_then(|f| create(e, p, f)))),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod tests;
