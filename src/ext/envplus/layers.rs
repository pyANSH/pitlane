//! Env layers, environments, bases, versions, copy between environments, export to a file and .env file cleanup
//! (v2: packages/api/src/env.ts + envvault.ts, migrations 0023/0024).
//!
//! A service's env comes in three layers, the nearest winning: its group's shared env (`group:<id>`), its project's
//! (`project:<id>`) and its own (`service:<service id>`). Each layer has a value set per environment (dev, staging,
//! prod, qa...). An environment may build on another (env_bases): it gets the base's values, its own on top.
//!
//! History: every change made through these routes records a version (names, names changed, reason; never a value in
//! a column or a response). The values of each version are kept sealed in env_snapshots so a version can be restored.
//! A background watch (every 5 minutes) compares each layer with its newest version and records "changed outside"
//! when the vault was changed elsewhere (the milestone 1 env routes, import_env, connect).

use crate::engine::{Engine, EnvChoice};
use crate::store::Project;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

pub type R<T> = Result<T, String>;
pub type Vals = BTreeMap<String, String>;

/// Versions kept per layer and environment; older ones go (v2 kept 30 too).
pub const KEEP_VERSIONS: i64 = 30;
/// How deep a chain of combined environments may go (and a guard against a loop).
const MAX_BASES: usize = 5;
pub const OUTSIDE: &str = "changed outside";
pub const FIRST: &str = "as it was when Forge first looked";

pub const SCHEMA: &str = r#"
CREATE TABLE env_environments (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, slug TEXT NOT NULL, name TEXT NOT NULL,
  mode TEXT NOT NULL DEFAULT 'standalone' CHECK (mode IN ('standalone','combined','copy')), created_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, slug));
CREATE TABLE env_bases (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, env TEXT NOT NULL, base TEXT NOT NULL,
  PRIMARY KEY (project_id, env), CHECK (env <> base));
CREATE TABLE env_versions (
  id INTEGER PRIMARY KEY AUTOINCREMENT, owner_kind TEXT NOT NULL CHECK (owner_kind IN ('project','group','service')),
  owner_id TEXT NOT NULL, env TEXT NOT NULL, n INTEGER NOT NULL, reason TEXT NOT NULL, names TEXT NOT NULL DEFAULT '[]',
  changes TEXT NOT NULL DEFAULT '{}', created_at INTEGER NOT NULL, UNIQUE (owner_kind, owner_id, env, n));
CREATE INDEX env_versions_layer ON env_versions(owner_kind, owner_id, env, n DESC);
CREATE TABLE env_snapshots (
  version_id INTEGER PRIMARY KEY REFERENCES env_versions(id) ON DELETE CASCADE, sealed TEXT NOT NULL);
"#;

// layers -------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Layer {
    Project(String),
    Group(String),
    Service { project: String, id: String, name: String },
}

impl Layer {
    /// The vault owner (`project:x`, `group:g`, `service:x:web`): what the engine's env_for reads.
    pub fn owner(&self) -> String {
        format!("{}:{}", self.kind(), self.id())
    }
    /// Where env-file moves and imports put this layer's values: a worktree instance's project layer is
    /// `instance:<id>` (its branch layer, in both vault modes); everything else is `owner()`.
    pub fn file_owner(&self, e: &Engine) -> String {
        match self {
            Layer::Project(id) if crate::instances::get(e, id).is_some() => format!("instance:{id}"),
            _ => self.owner(),
        }
    }
    pub fn kind(&self) -> &'static str {
        match self {
            Layer::Project(_) => "project",
            Layer::Group(_) => "group",
            Layer::Service { .. } => "service",
        }
    }
    pub fn id(&self) -> &str {
        match self {
            Layer::Project(x) | Layer::Group(x) => x,
            Layer::Service { id, .. } => id,
        }
    }
    /// How the UI and the routes name it inside a project: `project`, `group`, `service:web`.
    pub fn key(&self) -> String {
        match self {
            Layer::Project(_) => "project".into(),
            Layer::Group(_) => "group".into(),
            Layer::Service { name, .. } => format!("service:{name}"),
        }
    }
    pub fn label(&self, e: &Engine) -> String {
        match self {
            Layer::Project(p) => e.store.project(p).map(|p| p.name).unwrap_or_else(|| p.clone()),
            Layer::Group(g) => format!("group {}", e.store.groups().into_iter().find(|x| x.id == *g).map(|x| x.name).unwrap_or_else(|| g.clone())),
            Layer::Service { project, name, .. } => format!("{} / {name}", e.store.project(project).map(|p| p.name).unwrap_or_else(|| project.clone())),
        }
    }
    /// The project whose environments (and bases) this layer follows; a group's has none.
    pub fn project(&self) -> Option<&str> {
        match self {
            Layer::Project(p) | Layer::Service { project: p, .. } => Some(p),
            Layer::Group(_) => None,
        }
    }

    /// A vault owner back to its layer (None when its project, group or service is gone).
    pub fn from_owner(e: &Engine, owner: &str) -> Option<Layer> {
        let (kind, id) = owner.split_once(':')?;
        match kind {
            "project" => e.store.project(id).map(|p| Layer::Project(p.id)),
            "group" => e.store.groups().into_iter().find(|g| g.id == id).map(|g| Layer::Group(g.id)),
            "service" => e.store.service(id).map(|s| Layer::Service { project: s.project_id, id: s.id, name: s.name }),
            _ => None,
        }
    }

    /// `project` (or nothing), `group` (the project's group) or `service:<name>`.
    pub fn parse(e: &Engine, p: &Project, key: Option<&str>) -> R<Layer> {
        match key.unwrap_or("project") {
            "" | "project" => Ok(Layer::Project(p.id.clone())),
            "group" => super::family::key_group(e, p).map(Layer::Group).ok_or_else(|| format!("{} is not in a group", p.name)),
            k => {
                let name = k.strip_prefix("service:").ok_or_else(|| format!("unknown layer `{k}` (project, group or service:<name>)"))?;
                let s = e.store.services(Some(&p.id)).into_iter().find(|s| s.name == name || s.id == name).ok_or_else(|| format!("{} has no service `{name}`", p.name))?;
                Ok(Layer::Service { project: p.id.clone(), id: s.id, name: s.name })
            }
        }
    }
}

/// Every layer of a project: its own, each service's, its group's (a parent project's: the group it is the parent of).
pub fn project_layers(e: &Engine, p: &Project) -> Vec<Layer> {
    let mut v = vec![Layer::Project(p.id.clone())];
    v.extend(e.store.services(Some(&p.id)).into_iter().map(|s| Layer::Service { project: p.id.clone(), id: s.id, name: s.name }));
    if let Some(g) = &super::family::key_group(e, p) {
        v.push(Layer::Group(g.clone()));
    }
    v
}

pub fn event(e: &Engine, l: &Layer, kind: &str, summary: &str) {
    match l {
        Layer::Group(g) => e.store.add_event(kind, None, Some(&format!("group:{g}")), summary),
        Layer::Project(p) => e.store.add_event(kind, Some(p), None, summary),
        Layer::Service { project, name, .. } => e.store.add_event(kind, Some(project), Some(name), summary),
    };
    e.bump();
}

fn names_of(e: &Engine, l: &Layer, env: &str) -> Vec<Value> {
    e.vault.names(&l.owner(), env).unwrap_or_default().into_iter().map(|n| json!({"name": n.name, "length": n.length})).collect()
}

// environments and bases ---------------------------------------------------------------------------------------------

/// An environment's slug: `dev`, `staging`, `qa-2` (v2's ENV_SLUG_RE).
pub fn valid_slug(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.starts_with(|c: char| c.is_ascii_lowercase()) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `QA Europe` -> `qa-europe`.
pub fn slug_of_name(name: &str) -> String {
    let mut s = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            s.push(c);
        } else if !s.ends_with('-') {
            s.push('-');
        }
    }
    let s = s.trim_start_matches(|c: char| !c.is_ascii_lowercase());
    let s: String = s.chars().take(32).collect();
    s.trim_end_matches('-').to_string()
}

pub fn title_of(slug: &str) -> String {
    match slug {
        "dev" => "Development".into(),
        "prod" => "Production".into(),
        _ => {
            let mut c = slug.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + &c.as_str().replace('-', " ")).unwrap_or_default()
        }
    }
}

pub fn bases_of(e: &Engine, pid: &str) -> BTreeMap<String, String> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT env, base FROM env_bases WHERE project_id=?")?;
            st.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        })
        .unwrap_or_default()
}

/// The environments `env` builds on, nearest first (`qa` on `staging` on `dev`: staging, dev).
pub fn chain_in(bases: &BTreeMap<String, String>, env: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut at = env.to_string();
    for _ in 0..MAX_BASES {
        let Some(b) = bases.get(&at) else { break };
        if b == env || out.contains(b) {
            break;
        }
        out.push(b.clone());
        at = b.clone();
    }
    out
}

pub fn chain(e: &Engine, pid: &str, env: &str) -> Vec<String> {
    chain_in(&bases_of(e, pid), env)
}

fn env_rows(e: &Engine, pid: &str) -> Vec<(String, String, String)> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT slug, name, mode FROM env_environments WHERE project_id=? ORDER BY created_at")?;
            st.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
        })
        .unwrap_or_default()
}

/// The project's environments: dev and prod, the ones added here, any its layers hold values in, has a profile for
/// or builds on, the one it runs in, and staging while it has none of its own. Only this project's: the built-in
/// staging every project used to get read, in a project with environments of its own, like another project's.
pub fn env_slugs(e: &Engine, p: &Project) -> Vec<String> {
    let rows = env_rows(e, &p.id);
    let mut set: BTreeSet<String> = e.store.vault_envs(&format!("project:{}", p.id)).into_iter().collect();
    set.extend(["dev".to_string(), "prod".to_string()]);
    if rows.is_empty() {
        set.insert("staging".into());
    }
    set.extend(rows.into_iter().map(|x| x.0));
    set.extend(super::profiles::profiled_envs(e, &p.id));
    for (env, base) in bases_of(e, &p.id) {
        set.extend([env, base]);
    }
    for s in e.store.services(Some(&p.id)) {
        set.extend(e.store.vault_envs(&format!("service:{}", s.id)));
    }
    set.insert(p.run_env.clone());
    let mut v: Vec<String> = ["dev", "staging", "prod"].iter().filter(|d| set.remove(**d)).map(|d| d.to_string()).collect();
    v.extend(set);
    v
}

pub fn environments(e: &Engine, p: &Project) -> Value {
    let rows = env_rows(e, &p.id);
    let bases = bases_of(e, &p.id);
    let envs: Vec<Value> = env_slugs(e, p)
        .into_iter()
        .map(|slug| {
            let row = rows.iter().find(|r| r.0 == slug);
            json!({
                "safety": super::profiles::safety(e, &p.id, &slug), "safetyUnset": super::profiles::safety_unset(e, &p.id, &slug),
                "slug": slug, "name": row.map(|r| r.1.clone()).unwrap_or_else(|| title_of(&slug)),
                "base": bases.get(&slug), "chain": chain_in(&bases, &slug), "added": row.is_some(),
                "mode": row.map(|r| r.2.clone()).unwrap_or_else(|| if bases.contains_key(&slug) { "combined".into() } else { "standalone".into() }),
            })
        })
        .collect();
    let group = super::family::key_group(e, p).and_then(|g| e.store.groups().into_iter().find(|x| x.id == g)).map(|g| json!({"id": g.id, "name": g.name, "parent": g.parent.as_deref() == Some(p.id.as_str())}));
    json!({"environments": envs, "runEnv": p.run_env, "group": group})
}

/// Every environment of the project with the name it goes by here (the slug under it never changes).
pub fn env_choices(e: &Engine, p: &Project) -> Vec<EnvChoice> {
    let rows = env_rows(e, &p.id);
    env_slugs(e, p)
        .into_iter()
        .map(|slug| {
            let name = rows.iter().find(|r| r.0 == slug).map(|r| r.1.clone()).unwrap_or_else(|| title_of(&slug));
            EnvChoice { slug, name }
        })
        .collect()
}

/// What a person reads for an environment: its name here (`Sandbox EU`), or the slug when the project has no such
/// environment. Slugs stay in machine fields; sentences use this.
pub fn env_name(e: &Engine, p: &Project, slug: &str) -> String {
    env_choices(e, p).into_iter().find(|x| x.slug == slug).map(|x| x.name).unwrap_or_else(|| slug.to_string())
}

/// The slug behind what someone typed: a slug, a name in any case, or a name written as a slug (`.env.eu-west`).
pub fn find_env(e: &Engine, p: &Project, said: &str) -> Option<String> {
    let said = said.trim();
    let all = env_choices(e, p);
    let as_slug = slug_of_name(said);
    all.iter()
        .find(|x| x.slug == said)
        .or_else(|| all.iter().find(|x| x.name.eq_ignore_ascii_case(said)))
        .or_else(|| all.iter().find(|x| !as_slug.is_empty() && slug_of_name(&x.name) == as_slug))
        .map(|x| x.slug.clone())
}

/// Another environment this name would be mistaken for (names and slugs both find an environment).
pub(crate) fn name_clash(e: &Engine, p: &Project, slug: &str, name: &str) -> Option<String> {
    let as_slug = slug_of_name(name);
    env_choices(e, p)
        .into_iter()
        .find(|x| x.slug != slug && (x.name.eq_ignore_ascii_case(name) || (!as_slug.is_empty() && (x.slug == as_slug || slug_of_name(&x.name) == as_slug))))
        .map(|x| x.name)
}

/// Gives an environment a new name, the first three included. Only the name changes: its values, history and what
/// builds on it are kept under the slug.
pub fn rename_environment(e: &Engine, p: &Project, env: &str, name: &str) -> R<Value> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
        return Err("give the environment a name (up to 60 characters)".into());
    }
    // The built-in three can always be named (a hidden, unused staging comes back into the list that way).
    if !env_slugs(e, p).iter().any(|x| x == env) && !["dev", "staging", "prod"].contains(&env) {
        return Err(format!("{} has no {env} environment", p.name));
    }
    if let Some(other) = name_clash(e, p, env, name) {
        return Err(format!("{name} is too close to {other}: pick another name"));
    }
    let mode = if bases_of(e, &p.id).contains_key(env) { "combined" } else { "standalone" };
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO env_environments(project_id, slug, name, mode, created_at) VALUES(?,?,?,?,?)
                 ON CONFLICT(project_id, slug) DO UPDATE SET name=excluded.name",
                params![p.id, env, name, mode, crate::store::now()],
            )
        })
        .map_err(|x| x.to_string())?;
    e.store.add_event("env.environment-renamed", Some(&p.id), None, &format!("{}: environment {env} is now called {name}", p.name));
    e.bump();
    Ok(json!({"ok": true, "slug": env, "name": name}))
}

fn would_loop(bases: &BTreeMap<String, String>, env: &str, base: &str) -> bool {
    let mut b = bases.clone();
    b.insert(env.to_string(), base.to_string());
    let c = chain_in(&b, env);
    // A loop shows as a chain that stops early because it came back round.
    c.len() >= MAX_BASES || b.get(c.last().map(String::as_str).unwrap_or(env)).is_some_and(|x| x == env || c.contains(x))
}

/// A new environment. `combined`: builds on `from` (its values at start, its own on top); `copy`: starts with a
/// copy of `from`'s values (the project's layer and every service's); `standalone` (or no `from`): empty.
pub fn add_environment(e: &Engine, p: &Project, name: &str, slug: Option<&str>, mode: Option<&str>, from: Option<&str>) -> R<Value> {
    let name = name.trim();
    if name.is_empty() || name.len() > 60 {
        return Err("give the environment a name (up to 60 characters)".into());
    }
    let slug = slug.map(String::from).unwrap_or_else(|| slug_of_name(name));
    if !valid_slug(&slug) {
        return Err("pick a slug of lowercase letters, digits and -, starting with a letter (up to 32)".into());
    }
    let from = from.filter(|f| !f.is_empty());
    let mode = match (mode.filter(|m| !m.is_empty()), from) {
        (Some(m @ ("combined" | "copy")), Some(_)) => m,
        (Some(m @ ("combined" | "copy")), None) => return Err(format!("a {m} environment needs `from`")),
        (Some("standalone"), _) | (None, None) => "standalone",
        (None, Some(_)) => "combined",
        (Some(m), _) => return Err(format!("mode `{m}`: use combined, standalone or copy")),
    };
    let have = env_slugs(e, p);
    let added: Vec<String> = env_rows(e, &p.id).into_iter().map(|r| r.0).collect();
    if added.contains(&slug) || (have.contains(&slug) && !["staging", "prod"].contains(&slug.as_str())) {
        return Err(format!("{slug} is there already"));
    }
    if let Some(other) = name_clash(e, p, &slug, name) {
        return Err(format!("{name} is too close to {other}: pick another name"));
    }
    if let Some(f) = from {
        if !have.iter().any(|x| x == f) {
            return Err(format!("{} has no {f} environment", p.name));
        }
        if f == slug {
            return Err("an environment can't build on itself".into());
        }
    }
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO env_environments(project_id, slug, name, mode, created_at) VALUES(?,?,?,?,?)
                 ON CONFLICT(project_id, slug) DO UPDATE SET name=excluded.name, mode=excluded.mode",
                params![p.id, slug, name, mode, crate::store::now()],
            )
        })
        .map_err(|x| x.to_string())?;
    let mut copied = 0;
    if let Some(f) = from {
        if mode == "combined" {
            if would_loop(&bases_of(e, &p.id), &slug, f) {
                return Err(format!("{slug} on {f} would make a loop"));
            }
            e.store.with(|c| c.execute("INSERT OR REPLACE INTO env_bases(project_id, env, base) VALUES(?,?,?)", params![p.id, slug, f]))?;
        }
        if mode == "copy" {
            // A copy is as protected as what it was copied from (a copy of prod is production).
            super::profiles::pin_safety(e, &p.id, &slug, super::profiles::safety(e, &p.id, f))?;
            for l in project_layers(e, p).into_iter().filter(|l| !matches!(l, Layer::Group(_))) {
                let vals = e.vault.values(&l.owner(), f).unwrap_or_default();
                if vals.is_empty() {
                    continue;
                }
                copied += vals.len();
                change(e, &l, &slug, &format!("copied from {f} when {slug} was added"), || {
                    for (k, v) in &vals {
                        e.vault.set(&l.owner(), &slug, k, v)?;
                    }
                    Ok(())
                })?;
            }
        }
    }
    let how = match mode {
        "combined" => format!(", built on {}", from.unwrap_or("")),
        "copy" => format!(", {copied} values copied from {}", from.unwrap_or("")),
        _ => ", standalone".into(),
    };
    e.store.add_event("env.environment-added", Some(&p.id), None, &format!("{}: environment {name} ({slug}) added{how}", p.name));
    e.bump();
    Ok(json!({"ok": true, "slug": slug, "mode": mode, "copied": copied}))
}

/// Sets (or clears) what an environment builds on.
pub fn set_base(e: &Engine, p: &Project, env: &str, base: Option<&str>) -> R<Value> {
    let have = env_slugs(e, p);
    if !have.iter().any(|x| x == env) {
        return Err(format!("{} has no {env} environment", p.name));
    }
    match base.filter(|b| !b.is_empty()) {
        Some(b) => {
            if !have.iter().any(|x| x == b) {
                return Err(format!("{} has no {b} environment", p.name));
            }
            if b == env || would_loop(&bases_of(e, &p.id), env, b) {
                return Err(format!("{env} on {b} would make a loop"));
            }
            e.store.with(|c| c.execute("INSERT OR REPLACE INTO env_bases(project_id, env, base) VALUES(?,?,?)", params![p.id, env, b]))?;
            e.store.add_event("env.base", Some(&p.id), None, &format!("{}: {env} builds on {b}", p.name));
        }
        None => {
            e.store.with(|c| c.execute("DELETE FROM env_bases WHERE project_id=? AND env=?", params![p.id, env]))?;
            e.store.add_event("env.base", Some(&p.id), None, &format!("{}: {env} stands alone", p.name));
        }
    }
    e.bump();
    Ok(json!({"ok": true, "chain": chain(e, &p.id, env)}))
}

/// Removes an environment and every value the project's layers have in it (dev stays).
pub fn delete_environment(e: &Engine, p: &Project, env: &str) -> R<Value> {
    if env == "dev" {
        return Err("dev stays: dev mode needs it".into());
    }
    if env == p.run_env {
        return Err(format!("{} runs there now: switch it to another place first", p.name));
    }
    let users: Vec<String> = bases_of(e, &p.id).into_iter().filter(|(_, b)| b == env).map(|(x, _)| x).collect();
    if !users.is_empty() {
        return Err(format!("{} build on {env}: remove or change them first", users.join(", ")));
    }
    // Its hooks and per-service overrides go; its safety stays, as high as it is now.
    super::profiles::on_delete(e, &p.id, env)?;
    let mut removed = 0;
    for l in project_layers(e, p).into_iter().filter(|l| !matches!(l, Layer::Group(_))) {
        for n in e.vault.names(&l.owner(), env).unwrap_or_default() {
            e.vault.remove(&l.owner(), env, &n.name)?;
            removed += 1;
        }
        forget_versions(e, &l, env)?;
    }
    e.store.with(|c| {
        c.execute("DELETE FROM env_bases WHERE project_id=? AND env=?", params![p.id, env])?;
        c.execute("DELETE FROM env_environments WHERE project_id=? AND slug=?", params![p.id, env])
    })?;
    if p.run_env == env {
        e.store.update_project_field(&p.id, "run_env", Some("dev"))?;
    }
    e.store.add_event("env.environment-removed", Some(&p.id), None, &format!("{}: environment {env} removed, with its {removed} values", p.name));
    e.bump();
    Ok(json!({"ok": true, "removed": removed}))
}

// values at start (what the engine's env_for should use) -----------------------------------------------------------

/// Everything a service gets from the vault in `env`, with combined environments: group, then project, then service
/// layer (nearest wins), and inside each layer the bases first (oldest), the environment's own values on top.
/// This is the function engine.rs env_for calls once wired (see the report); the Env history tab uses it to show
/// which names a service gets.
pub fn layered_values(e: &Engine, p: &Project, service_id: &str, env: &str) -> R<Vals> {
    if let Some(i) = crate::instances::get(e, &p.id)
        && let Some(parent) = e.store.project(&i.parent)
    {
        return instance_values(e, &parent, p, service_id, env);
    }
    let mut envs = chain(e, &p.id, env);
    envs.reverse();
    envs.push(env.to_string());
    let mut out = Vals::new();
    // The family's keys reach the parent's own apps too (docs/PARENT-PROJECTS.md); its own values win, as a child's.
    if let Some(g) = &super::family::key_group(e, p) {
        for x in &envs {
            out.extend(e.vault.values(&format!("group:{g}"), x).unwrap_or_default());
        }
    }
    for x in &envs {
        let v = e.vault.values(&format!("project:{}", p.id), x);
        out.extend(if x == env { v? } else { v.unwrap_or_default() });
    }
    for x in &envs {
        out.extend(e.vault.values(&format!("service:{service_id}"), x).unwrap_or_default());
    }
    Ok(out)
}

/// A worktree instance's values: read from its parent (group, project, the same-named service's layer), then the
/// instance's own layer `instance:<id>` (the URLs Forge wrote for it and what the person set only for it), then its own
/// service's layer. The instance's own `project:` layer is read under `instance:<id>`.
fn instance_values(e: &Engine, parent: &Project, me: &Project, service_id: &str, env: &str) -> R<Vals> {
    Ok(instance_sources(e, parent, me, Some(service_id), env)?.into_iter().map(|(k, (v, _))| (k, v)).collect())
}

/// `instance_values` with where each value comes from: `true` when it is the branch's own (`instance:<id>`, the
/// instance's own project or service layer), `false` when read from the parent. No service: the project's layers only.
pub fn instance_sources(e: &Engine, parent: &Project, me: &Project, service_id: Option<&str>, env: &str) -> R<BTreeMap<String, (String, bool)>> {
    let mut envs = chain(e, &me.id, env);
    envs.reverse();
    envs.push(env.to_string());
    let name = service_id.and_then(|x| e.store.service(x)).map(|s| s.name);
    let theirs = name.as_ref().and_then(|n| e.store.services(Some(&parent.id)).into_iter().find(|s| &s.name == n));
    let mut owners: Vec<(String, bool)> = vec![];
    if let Some(g) = &super::family::key_group(e, parent) {
        owners.push((format!("group:{g}"), false));
    }
    owners.push((format!("project:{}", parent.id), false));
    if let Some(s) = theirs {
        owners.push((format!("service:{}", s.id), false));
    }
    // An instance's own `project:` layer: what an older build moved there is still read. Whether a branch value clears the database check is `instances`'.
    owners.push((format!("project:{}", me.id), true));
    owners.push((format!("instance:{}", me.id), true));
    if let Some(s) = service_id {
        owners.push((format!("service:{s}"), true));
    }
    let mut out = BTreeMap::new();
    for (o, mine) in &owners {
        for x in &envs {
            let v = e.vault.values(o, x);
            let v = if x == env && *o == format!("project:{}", parent.id) { v? } else { v.unwrap_or_default() };
            out.extend(v.into_iter().map(|(k, v)| (k, (v, *mine))));
        }
    }
    Ok(out)
}

/// The values a layer gets from the environments `env` builds on and doesn't set itself, with where each comes from.
pub fn inherited(e: &Engine, l: &Layer, env: &str) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    let Some(pid) = l.project() else { return out };
    for base in chain(e, pid, env).into_iter().rev() {
        for (k, v) in e.vault.values(&l.owner(), &base).unwrap_or_default() {
            out.insert(k, (v, base.clone()));
        }
    }
    for n in e.vault.names(&l.owner(), env).unwrap_or_default() {
        out.remove(&n.name);
    }
    out
}

/// A project's layers in one environment: names and lengths, inherited names, what each service ends up with.
pub fn layers_view(e: &Engine, p: &Project, env: &str) -> Value {
    let layers: Vec<Value> = project_layers(e, p)
        .iter()
        .map(|l| {
            let inh: Vec<Value> = inherited(e, l, env).into_iter().map(|(k, (v, from))| json!({"name": k, "length": v.chars().count(), "from": from})).collect();
            json!({"layer": l.key(), "label": l.label(e), "owner": l.owner(), "names": names_of(e, l, env), "inherited": inh})
        })
        .collect();
    let effective: serde_json::Map<String, Value> = e
        .store
        .services(Some(&p.id))
        .into_iter()
        .map(|s| (s.name.clone(), json!(layered_values(e, p, &s.id, env).map(|v| v.into_keys().collect::<Vec<_>>()).unwrap_or_default())))
        .collect();
    json!({"env": env, "chain": chain(e, &p.id, env), "layers": layers, "effective": effective})
}

// versions -----------------------------------------------------------------------------------------------------------

/// One recording at a time, so two never take the same number and a change is never half-seen by the watch.
static LOCK: Mutex<()> = Mutex::new(());

/// Names a set adds, removes and changes going from `from` to `to`.
pub fn diff_names(from: &Vals, to: &Vals) -> Value {
    let added: Vec<&String> = to.keys().filter(|k| !from.contains_key(*k)).collect();
    let removed: Vec<&String> = from.keys().filter(|k| !to.contains_key(*k)).collect();
    let changed: Vec<&String> = to.iter().filter(|(k, v)| from.get(*k).is_some_and(|x| x != *v)).map(|(k, _)| k).collect();
    json!({"added": added, "removed": removed, "changed": changed})
}

fn latest(e: &Engine, l: &Layer, env: &str) -> Option<(i64, i64)> {
    e.store
        .with(|c| {
            c.query_row(
                "SELECT id, n FROM env_versions WHERE owner_kind=? AND owner_id=? AND env=? ORDER BY n DESC LIMIT 1",
                params![l.kind(), l.id(), env],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })
        .ok()
        .flatten()
}

fn version_id(e: &Engine, l: &Layer, env: &str, n: i64) -> R<i64> {
    e.store
        .with(|c| c.query_row("SELECT id FROM env_versions WHERE owner_kind=? AND owner_id=? AND env=? AND n=?", params![l.kind(), l.id(), env, n], |r| r.get(0)).optional())?
        .ok_or_else(|| format!("no version {n}"))
}

fn snapshot(e: &Engine, version_id: i64) -> R<Vals> {
    let sealed: String = e.store.with(|c| c.query_row("SELECT sealed FROM env_snapshots WHERE version_id=?", [version_id], |r| r.get(0)))?;
    let plain = e.vault.sealer().open(&sealed).ok_or("this version's values can't be opened (the key changed)")?;
    serde_json::from_str(&plain).map_err(|x| x.to_string())
}

/// Records `now` as a new version unless it's what the newest version holds (or there is nothing at all yet).
fn record_values(e: &Engine, l: &Layer, env: &str, reason: &str, now: &Vals) -> R<Option<i64>> {
    let last = latest(e, l, env);
    let before = match last {
        Some((id, _)) => snapshot(e, id).unwrap_or_default(),
        None => Vals::new(),
    };
    if (last.is_some() && before == *now) || (last.is_none() && now.is_empty()) {
        return Ok(None);
    }
    let n = last.map(|x| x.1).unwrap_or(0) + 1;
    let changes = diff_names(&before, now);
    let names: Vec<&String> = now.keys().collect();
    let sealed = e.vault.sealer().seal(&serde_json::to_string(now).map_err(|x| x.to_string())?);
    let reason: String = reason.chars().take(300).collect();
    e.store.with(|c| {
        c.execute(
            "INSERT INTO env_versions(owner_kind, owner_id, env, n, reason, names, changes, created_at) VALUES(?,?,?,?,?,?,?,?)",
            params![l.kind(), l.id(), env, n, reason, json!(names).to_string(), changes.to_string(), crate::store::now()],
        )?;
        let id = c.last_insert_rowid();
        c.execute("INSERT INTO env_snapshots(version_id, sealed) VALUES(?,?)", params![id, sealed])?;
        c.execute("DELETE FROM env_versions WHERE owner_kind=? AND owner_id=? AND env=? AND n<=?", params![l.kind(), l.id(), env, n - KEEP_VERSIONS])?;
        c.execute("DELETE FROM env_snapshots WHERE version_id NOT IN (SELECT id FROM env_versions)", [])
    })?;
    Ok(Some(n))
}

fn catch_up_locked(e: &Engine, l: &Layer, env: &str) -> R<Option<i64>> {
    let now = e.vault.values(&l.owner(), env)?;
    let reason = if latest(e, l, env).is_some() { OUTSIDE } else { FIRST };
    record_values(e, l, env, reason, &now)
}

/// Records how the layer is now when it differs from its newest version (made elsewhere: "changed outside").
pub fn catch_up(e: &Engine, l: &Layer, env: &str) -> R<Option<i64>> {
    let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    catch_up_locked(e, l, env)
}

/// Saves how the layer is now as a version, with your note.
pub fn save_now(e: &Engine, l: &Layer, env: &str, note: &str) -> R<Option<i64>> {
    let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let now = e.vault.values(&l.owner(), env)?;
    record_values(e, l, env, if note.trim().is_empty() { "saved by you" } else { note.trim() }, &now)
}

/// A change through Forge: whatever changed before it is recorded first, then the change, then a version with
/// `reason`. The watch can't slip in between.
pub fn change<T>(e: &Engine, l: &Layer, env: &str, reason: &str, f: impl FnOnce() -> R<T>) -> R<T> {
    let _g = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let _ = catch_up_locked(e, l, env);
    let out = f();
    let now = e.vault.values(&l.owner(), env)?;
    record_values(e, l, env, reason, &now)?;
    out
}

/// A change made on Keys and settings (the vault routes outside this module) to `owner`: versioned with `reason`
/// when `owner` is the project's own layer (Phase 4: values the person typed in Forge showed up in history as
/// "changed outside"). Any other owner (a worktree instance's) changes as before.
pub fn change_owner<T>(e: &Engine, owner: &str, pid: &str, env: &str, reason: &str, f: impl FnOnce() -> R<T>) -> R<T> {
    let l = Layer::Project(pid.to_string());
    if l.owner() == owner { change(e, &l, env, reason, f) } else { f() }
}

pub fn list_versions(e: &Engine, l: &Layer, env: &str) -> Value {
    let rows: Vec<Value> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT n, reason, names, changes, created_at FROM env_versions WHERE owner_kind=? AND owner_id=? AND env=? ORDER BY n DESC")?;
            st.query_map(params![l.kind(), l.id(), env], |r| {
                Ok(json!({
                    "n": r.get::<_, i64>(0)?, "reason": r.get::<_, String>(1)?,
                    "names": serde_json::from_str::<Value>(&r.get::<_, String>(2)?).unwrap_or(json!([])),
                    "changes": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(json!({})),
                    "createdAt": r.get::<_, i64>(4)?,
                }))
            })?
            .collect()
        })
        .unwrap_or_default();
    json!({"layer": l.key(), "label": l.label(e), "env": env, "versions": rows})
}

/// What restoring version `n` would change in `against` (another version, or the layer as it is now): names only.
pub fn version_diff(e: &Engine, l: &Layer, env: &str, n: i64, against: Option<i64>) -> R<Value> {
    let then = snapshot(e, version_id(e, l, env, n)?)?;
    let base = match against {
        Some(m) => snapshot(e, version_id(e, l, env, m)?)?,
        None => e.vault.values(&l.owner(), env)?,
    };
    let mut d = diff_names(&base, &then);
    d["n"] = json!(n);
    d["against"] = against.map(|m| json!(m)).unwrap_or(json!("now"));
    Ok(d)
}

/// Puts the layer back to version `n`: its names get their values then, names it didn't have go. Recorded as a
/// version of its own, so a restore can be undone like any other change.
pub fn restore(e: &Engine, l: &Layer, env: &str, n: i64) -> R<Value> {
    let then = snapshot(e, version_id(e, l, env, n)?)?;
    let d = change(e, l, env, &format!("restored version {n}"), || {
        let now = e.vault.values(&l.owner(), env)?;
        let d = diff_names(&now, &then);
        for k in d["added"].as_array().into_iter().chain(d["changed"].as_array()).flatten().filter_map(|x| x.as_str()) {
            e.vault.set(&l.owner(), env, k, &then[k])?;
        }
        for k in d["removed"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
            e.vault.remove(&l.owner(), env, k)?;
        }
        Ok(d)
    })?;
    event(e, l, "env.restored", &format!("{}: env ({env}) restored to version {n}", l.label(e)));
    Ok(d)
}

pub fn forget_versions(e: &Engine, l: &Layer, env: &str) -> R<()> {
    e.store.with(|c| {
        c.execute("DELETE FROM env_versions WHERE owner_kind=? AND owner_id=? AND env=?", params![l.kind(), l.id(), env])?;
        c.execute("DELETE FROM env_snapshots WHERE version_id NOT IN (SELECT id FROM env_versions)", [])
    })?;
    Ok(())
}

/// One pass of the watch: every layer with values in the local vault or a history gets compared with its newest
/// version. Returns how many new versions it recorded.
pub fn watch_tick(e: &Engine) -> usize {
    let pairs: BTreeSet<(String, String)> = e
        .store
        .with(|c| {
            let mut st = c.prepare(
                "SELECT DISTINCT owner, env FROM vault WHERE owner LIKE 'project:%' OR owner LIKE 'group:%' OR owner LIKE 'service:%'
                 UNION SELECT DISTINCT owner_kind || ':' || owner_id, env FROM env_versions",
            )?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        })
        .unwrap_or_default();
    let mut n = 0;
    for (owner, env) in pairs {
        let Some(l) = Layer::from_owner(e, &owner) else { continue };
        let had = latest(e, &l, &env).is_some();
        if let Ok(Some(v)) = catch_up(e, &l, &env) {
            n += 1;
            if had {
                let d = list_versions(e, &l, &env)["versions"][0]["changes"].clone();
                let names = |k: &str| d[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
                let what: Vec<String> = [("added", "added"), ("removed", "removed"), ("changed", "changed")]
                    .iter()
                    .filter(|(k, _)| !names(k).is_empty())
                    .map(|(k, w)| format!("{w} {}", names(k)))
                    .collect();
                let s = format!("{}: env ({env}) changed outside the history, version {v}: {}", l.label(e), what.join("; "));
                match &l {
                    Layer::Group(g) => e.store.add_event("env.changed-outside", None, Some(&format!("group:{g}")), &s),
                    _ => e.store.add_event("env.changed-outside", l.project(), None, &s),
                };
            }
        }
    }
    if n > 0 {
        e.bump();
    }
    n
}

// values through these routes ----------------------------------------------------------------------------------------

pub fn set_value(e: &Engine, l: &Layer, env: &str, name: &str, value: &str) -> R<Value> {
    if !crate::vault::valid_name(name) {
        return Err(format!("`{name}` is not a valid env var name"));
    }
    change(e, l, env, &format!("{name} set"), || e.vault.set(&l.owner(), env, name, value))?;
    if let Layer::Project(pid) = l {
        e.secret_given(pid, name);
    }
    event(e, l, "env.set", &format!("{}: {name} set ({env})", l.label(e)));
    Ok(json!({"ok": true}))
}

pub fn remove_value(e: &Engine, l: &Layer, env: &str, name: &str) -> R<Value> {
    change(e, l, env, &format!("{name} removed"), || e.vault.remove(&l.owner(), env, name))?;
    event(e, l, "env.deleted", &format!("{}: {name} removed ({env})", l.label(e)));
    Ok(json!({"ok": true}))
}

// copy between environments ------------------------------------------------------------------------------------------

pub struct CopyRow {
    pub layer: Layer,
    pub name: String,
    pub status: &'static str,
    pub value: String,
}

impl CopyRow {
    pub fn key(&self) -> String {
        format!("{}/{}", self.layer.key(), self.name)
    }
}

/// What copying `from` into `to` would do, per layer and name: new, differs or same. Values stay here.
pub fn copy_plan(e: &Engine, layers: &[Layer], from: &str, to: &str) -> R<Vec<CopyRow>> {
    let mut rows = vec![];
    for l in layers {
        let src = e.vault.values(&l.owner(), from)?;
        let dst = e.vault.values(&l.owner(), to).unwrap_or_default();
        for (name, value) in src {
            let status = match dst.get(&name) {
                None => "new",
                Some(v) if *v == value => "same",
                Some(_) => "differs",
            };
            rows.push(CopyRow { layer: l.clone(), name, status, value });
        }
    }
    Ok(rows)
}

pub fn copy_preview(rows: &[CopyRow]) -> Value {
    json!({"rows": rows.iter().map(|r| json!({"layer": r.layer.key(), "name": r.name, "status": r.status, "key": r.key()})).collect::<Vec<_>>()})
}

/// Copies: new names always, differing ones with `overwrite`, only `keys` (`project/NAME`, `service:web/NAME`).
/// The projects whose environments a copy touches (a group layer: every project of the group).
fn copy_projects(e: &Engine, rows: &[CopyRow]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for r in rows {
        let ids: Vec<String> = match &r.layer {
            Layer::Group(g) => e.group_projects(g).into_iter().map(|p| p.id).collect(),
            l => l.project().map(|p| vec![p.to_string()]).unwrap_or_default(),
        };
        for id in ids {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// Copying `from` into `to` would put values of a more protected environment into a less protected one: what to
/// tell the person (`None`: no such copy). R6: production values copied into `dev` could then be run by an agent.
pub fn copy_downward(e: &Engine, rows: &[CopyRow], from: &str, to: &str) -> Option<String> {
    use super::profiles::safety;
    for pid in copy_projects(e, rows) {
        let (a, b) = (safety(e, &pid, from), safety(e, &pid, to));
        if a > b {
            let name = e.project(&pid).map(|p| p.name).unwrap_or(pid);
            return Some(format!("{from} is {} and {to} is {} in {name}: its values would go where less is protected. {to} becomes {} too.", a.as_str(), b.as_str(), a.as_str()));
        }
    }
    None
}

/// `confirm`: the person confirmed a copy into a less protected environment (the window sends it; it counts only
/// from the person). The target then takes the source's safety.
pub fn copy_apply(e: &Engine, rows: Vec<CopyRow>, from: &str, to: &str, overwrite: bool, keys: Option<&[String]>, confirm: bool) -> R<Value> {
    let (take, skip): (Vec<CopyRow>, Vec<CopyRow>) =
        rows.into_iter().partition(|r| keys.is_none_or(|k| k.contains(&r.key())) && (r.status == "new" || (r.status == "differs" && overwrite)));
    // Checked before anything is written; the protected one stays protected.
    let mut raise: Vec<(String, super::profiles::Safety)> = vec![];
    if !take.is_empty() {
        crate::authority::require_person("copy values between environments")?;
        if let Some(why) = copy_downward(e, &take, from, to)
            && !(crate::authority::is_person() && confirm)
        {
            return Err(format!("{why} Confirm the copy in the Forge window."));
        }
        for pid in copy_projects(e, &take) {
            let src = super::profiles::safety(e, &pid, from);
            if src > super::profiles::safety(e, &pid, to) {
                raise.push((pid, src));
            }
        }
    }
    for (pid, s) in &raise {
        super::profiles::pin_safety(e, pid, to, *s)?;
    }
    let mut saved = vec![];
    let mut layers: Vec<Layer> = vec![];
    for r in &take {
        if !layers.contains(&r.layer) {
            layers.push(r.layer.clone());
        }
    }
    for l in &layers {
        let mine: Vec<&CopyRow> = take.iter().filter(|r| r.layer == *l).collect();
        change(e, l, to, &format!("copied from {from}"), || {
            for r in &mine {
                e.vault.set(&l.owner(), to, &r.name, &r.value)?;
            }
            Ok(())
        })?;
        saved.extend(mine.iter().map(|r| r.key()));
        event(e, l, "env.copied", &format!("{}: {} env vars copied from {from} to {to}", l.label(e), mine.len()));
    }
    Ok(json!({"saved": saved, "skipped": skip.iter().map(|r| r.key()).collect::<Vec<_>>()}))
}

// export -------------------------------------------------------------------------------------------------------------

/// `.env` text (v2 formatDotenv): plain values bare, the rest double-quoted with \\ \" \n \r escaped.
pub fn format_dotenv(rows: &Vals, header: &[String]) -> String {
    let plain = |v: &str| v.chars().all(|c| c.is_ascii_alphanumeric() || "_./:@+,%=?&-".contains(c));
    let quote = |v: &str| if plain(v) { v.to_string() } else { format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\r', "\\r")) };
    let mut out: Vec<String> = header.iter().map(|h| format!("# {h}")).collect();
    out.extend(rows.iter().map(|(k, v)| format!("{k}={}", quote(v))));
    out.join("\n") + "\n"
}

/// Writes a layer's values (with what it inherits from its bases, if asked) to a file the user named. The dashboard
/// confirms first; MCP has no way here. The file is owner-only where the OS allows it.
pub fn export(e: &Engine, l: &Layer, env: &str, path: &str, with_inherited: bool, overwrite: bool) -> R<Value> {
    // Values leave Forge here: only the person at this computer's own window (R1). Checked by the function itself,
    // whatever route or tool came in.
    crate::authority::require_person_here("export values")?;
    let target = crate::platform::native_path(path.trim());
    if !target.is_absolute() {
        return Err("give a full path for the file".into());
    }
    if target.is_dir() {
        return Err(format!("{} is a folder: add a file name", target.display()));
    }
    // A link could send the values somewhere the person didn't pick; a file someone else owns isn't theirs to replace.
    if let Ok(m) = std::fs::symlink_metadata(&target) {
        if m.file_type().is_symlink() {
            return Err(format!("{} is a link: pick the file itself", target.display()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: geteuid has no preconditions.
            if m.uid() != unsafe { libc::geteuid() } {
                return Err(format!("{} belongs to another user: pick another file", target.display()));
            }
        }
    }
    if target.exists() && !overwrite {
        return Err(format!("{} exists: tick overwrite to replace it", target.display()));
    }
    let Some(parent) = target.parent().filter(|d| d.is_dir()) else {
        return Err("its folder doesn't exist".into());
    };
    // A linked folder could send the values somewhere the person didn't pick (L13).
    if std::fs::symlink_metadata(parent).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("{} is a link: pick the real folder", parent.display()));
    }
    let windows_folder = is_windows_drive(&target);
    let mut rows = Vals::new();
    let mut inh: Vec<String> = vec![];
    if with_inherited {
        for (k, (v, _)) in inherited(e, l, env) {
            inh.push(k.clone());
            rows.insert(k, v);
        }
    }
    rows.extend(e.vault.values(&l.owner(), env)?);
    let mut header = vec![
        format!("{} ({env}), exported from Forge", l.label(e)),
        if rows.is_empty() { "No variables set yet".to_string() } else { format!("{} variables", rows.len()) },
    ];
    if !inh.is_empty() {
        header.push(format!("Inherited: {}", inh.join(", ")));
    }
    header.push("Secrets: keep this file out of git and delete it when done.".into());
    crate::vault::write_private(&target, format_dotenv(&rows, &header).as_bytes())?;
    event(e, l, "env.exported", &format!("{}: {} env vars ({env}) exported to {}", l.label(e), rows.len(), target.display()));
    let mut out = json!({"ok": true, "path": target.to_string_lossy(), "count": rows.len(), "inherited": inh});
    if windows_folder {
        out["warning"] = json!("This folder is on a Windows drive, where Forge can't make the file private: other programs and users of this PC may read it. Delete it when done.");
    }
    Ok(out)
}

/// A path on a Windows drive seen from Linux (`/mnt/c/...`, WSL): file modes do nothing there.
fn is_windows_drive(p: &Path) -> bool {
    let mut it = p.components().skip(1).map(|c| c.as_os_str().to_string_lossy().into_owned());
    it.next().is_some_and(|m| m == "mnt") && it.next().is_some_and(|d| d.len() == 1 && d.chars().all(|c| c.is_ascii_alphabetic()))
}

// .env files in the repo ---------------------------------------------------------------------------------------------

pub(crate) const SKIP_DIRS: &[&str] = &["node_modules", ".git", "dist", "build", ".next", ".venv", "venv", "__pycache__", "vendor", "target"];

pub fn is_env_file(name: &str) -> bool {
    name == ".env" || (name.starts_with(".env.") && name.len() > 5 && name[5..].chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)))
}

pub fn is_example(name: &str) -> bool {
    ["example", "sample", "template", "dist", "schema", "defaults"].iter().any(|x| name.ends_with(x))
}

/// The real `.env` files of a repo (examples are part of the repo and stay out), up to four folders deep, never in
/// node_modules and the like, never through a link. Paths relative, with `/`.
#[cfg(test)]
pub fn repo_env_files(root: &Path) -> Vec<String> {
    fn walk(root: &Path, rel: &str, depth: usize, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(if rel.is_empty() { root.to_path_buf() } else { root.join(rel) }) else { return };
        for f in rd.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let Ok(meta) = std::fs::symlink_metadata(f.path()) else { continue };
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if meta.is_dir() && depth < 4 && !SKIP_DIRS.contains(&name.as_str()) {
                walk(root, &child, depth + 1, out);
            } else if meta.is_file() && is_env_file(&name) && !is_example(&name) {
                out.push(child);
            }
        }
    }
    let mut out = vec![];
    walk(root, "", 0, &mut out);
    out.sort_by(|a, b| a.matches('/').count().cmp(&b.matches('/').count()).then(a.cmp(b)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine() -> (Engine, std::path::PathBuf, Project) {
        let tmp = std::env::temp_dir().join(format!("forge-envplus-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("shop");
        std::fs::create_dir_all(proj.join("api")).unwrap();
        std::fs::write(proj.join("package.json"), r#"{"scripts":{"dev":"node x.js"}}"#).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        (e, tmp, p)
    }

    #[test]
    fn slugs_and_names() {
        assert_eq!(slug_of_name("QA Europe"), "qa-europe");
        assert_eq!(slug_of_name("2 Staging!"), "staging");
        assert!(valid_slug("qa-2") && !valid_slug("Qa") && !valid_slug("2qa") && !valid_slug(""));
        assert_eq!(title_of("qa-eu"), "Qa eu");
        assert_eq!(title_of("dev"), "Development");
    }

    #[test]
    fn chains_and_loops() {
        let b: BTreeMap<String, String> = [("qa", "staging"), ("staging", "dev")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        assert_eq!(chain_in(&b, "qa"), vec!["staging", "dev"]);
        assert!(chain_in(&b, "dev").is_empty());
        assert!(would_loop(&b, "dev", "qa"));
        assert!(!would_loop(&b, "demo", "qa"));
        let mut l = b.clone();
        l.insert("dev".into(), "qa".into());
        assert_eq!(chain_in(&l, "qa").len(), 2, "a loop stops");
    }

    #[test]
    fn dotenv_format_roundtrips() {
        let v: Vals = [("A", "plain-1"), ("B", "x y"), ("C", "line1\nline2"), ("D", "say \"hi\"")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let t = format_dotenv(&v, &["head".into()]);
        assert!(t.starts_with("# head\nA=plain-1\nB=\"x y\"\n"));
        let back: Vals = crate::vault::parse_dotenv(&t).into_iter().collect();
        assert_eq!(back, v);
    }

    #[test]
    fn env_file_names() {
        assert!(is_env_file(".env") && is_env_file(".env.local") && is_env_file(".env.production.local"));
        assert!(!is_env_file(".envrc") && !is_env_file("env") && !is_env_file(".env."));
        assert!(is_example(".env.example") && !is_example(".env.local"));
    }

    #[test]
    fn keys_tab_changes_are_versioned_as_forge_changes() {
        let (e, _tmp, p) = engine();
        crate::authority::set_caller(crate::authority::Caller::Window);
        let l = Layer::Project(p.id.clone());
        let q = std::collections::BTreeMap::new();
        let put = |name: &str| crate::api::route(&e, &tiny_http::Method::Put, &["api", "projects", "shop", "env", name], &q, &json!({"value": "v-1", "env": "dev"})).unwrap();
        put("STRIPE_SECRET_KEY");
        let vs = list_versions(&e, &l, "dev")["versions"].as_array().unwrap().clone();
        assert_eq!(vs[0]["reason"], "STRIPE_SECRET_KEY set in Forge");
        crate::api::route(&e, &tiny_http::Method::Post, &["api", "projects", "shop", "env", "paste"], &q, &json!({"text": "A=1\nB=2", "env": "dev"})).unwrap();
        assert_eq!(list_versions(&e, &l, "dev")["versions"][0]["reason"], "2 pasted in Forge");
        assert_eq!(watch_tick(&e), 0, "nothing for the watch to call outside");
    }

    #[test]
    fn versions_restore_copy_bases_export() {
        let (e, tmp, p) = engine();
        crate::authority::set_caller(crate::authority::Caller::Window);
        let l = Layer::Project(p.id.clone());
        // Changes through the routes: versions with reasons, names only in the rows.
        set_value(&e, &l, "dev", "API_KEY", "secret-one").unwrap();
        set_value(&e, &l, "dev", "PORT", "3000").unwrap();
        let v = list_versions(&e, &l, "dev");
        let vs = v["versions"].as_array().unwrap();
        assert_eq!(vs.len(), 2);
        assert_eq!(vs[0]["reason"], "PORT set");
        assert_eq!(vs[0]["changes"]["added"], json!(["PORT"]));
        assert!(!v.to_string().contains("secret-one"));
        // A change elsewhere (milestone 1's routes write the vault directly) is caught by the watch.
        e.vault.set("project:shop", "dev", "API_KEY", "secret-two").unwrap();
        assert_eq!(watch_tick(&e), 1);
        let vs = list_versions(&e, &l, "dev")["versions"].as_array().unwrap().clone();
        assert_eq!(vs[0]["reason"], OUTSIDE);
        assert_eq!(vs[0]["changes"]["changed"], json!(["API_KEY"]));
        assert_eq!(watch_tick(&e), 0, "nothing new");
        // Diff and restore version 1 (API_KEY=secret-one, no PORT).
        let d = version_diff(&e, &l, "dev", 1, None).unwrap();
        assert_eq!(d["removed"], json!(["PORT"]));
        assert_eq!(d["changed"], json!(["API_KEY"]));
        assert_eq!(version_diff(&e, &l, "dev", 1, Some(2)).unwrap()["removed"], json!(["PORT"]));
        restore(&e, &l, "dev", 1).unwrap();
        let now = e.vault.values("project:shop", "dev").unwrap();
        assert_eq!(now.get("API_KEY").map(String::as_str), Some("secret-one"));
        assert!(!now.contains_key("PORT"));
        assert_eq!(list_versions(&e, &l, "dev")["versions"][0]["reason"], "restored version 1");
        // A service layer and a combined environment.
        let svc = Layer::parse(&e, &p, Some("service:app")).unwrap();
        set_value(&e, &svc, "dev", "WORKERS", "4").unwrap();
        let r = add_environment(&e, &p, "QA", None, None, Some("dev")).unwrap();
        assert_eq!((r["slug"].as_str(), r["mode"].as_str()), (Some("qa"), Some("combined")));
        set_value(&e, &l, "qa", "API_KEY", "qa-key").unwrap();
        let vals = layered_values(&e, &p, "shop:app", "qa").unwrap();
        assert_eq!(vals.get("API_KEY").map(String::as_str), Some("qa-key"), "own wins");
        assert_eq!(vals.get("WORKERS").map(String::as_str), Some("4"), "inherited from dev");
        let app = e.store.service("shop:app").unwrap();
        assert_eq!(e.env_for(&p, &app, "qa").unwrap()["FORGE_ENV"], "qa", "a service can tell which environment it runs in");
        assert!(add_environment(&e, &p, "QA", None, None, None).is_err(), "there already");
        assert!(set_base(&e, &p, "dev", Some("qa")).is_err(), "loop");
        assert!(delete_environment(&e, &p, "dev").is_err());
        // Copy mode: a one-time copy of every non-group layer.
        let r = add_environment(&e, &p, "Demo", Some("demo"), Some("copy"), Some("dev")).unwrap();
        assert_eq!(r["copied"], 2);
        assert_eq!(e.vault.values("service:shop:app", "demo").unwrap().get("WORKERS").map(String::as_str), Some("4"));
        // Copy between environments: new always, differing with overwrite.
        let rows = copy_plan(&e, std::slice::from_ref(&l), "dev", "qa").unwrap();
        assert_eq!(rows[0].status, "differs");
        let out = copy_apply(&e, rows, "dev", "qa", false, None, false).unwrap();
        assert_eq!(out["saved"], json!([]));
        let rows = copy_plan(&e, std::slice::from_ref(&l), "dev", "qa").unwrap();
        copy_apply(&e, rows, "dev", "qa", true, Some(&["project/API_KEY".to_string()]), false).unwrap();
        assert_eq!(e.vault.values("project:shop", "qa").unwrap()["API_KEY"], "secret-one");
        // Export: refuses relative paths and existing files, writes a .env with inherited values.
        let file = tmp.join("out.txt");
        assert!(export(&e, &svc, "qa", "relative.txt", true, false).is_err());
        let r = export(&e, &svc, "qa", &file.to_string_lossy(), true, false).unwrap();
        assert_eq!(r["count"], 1);
        assert!(std::fs::read_to_string(&file).unwrap().contains("WORKERS=4"));
        assert!(export(&e, &svc, "qa", &file.to_string_lossy(), true, false).is_err());
        // A linked parent folder is refused (L13).
        #[cfg(unix)]
        {
            let real = tmp.join("realdir");
            std::fs::create_dir_all(&real).unwrap();
            std::os::unix::fs::symlink(&real, tmp.join("linkdir")).unwrap();
            let m = export(&e, &svc, "qa", &tmp.join("linkdir").join("x.txt").to_string_lossy(), true, false).unwrap_err();
            assert!(m.contains("is a link"), "{m}");
            assert!(!real.join("x.txt").exists());
            assert!(r.get("warning").is_none(), "a normal folder has no warning");
        }
        assert!(is_windows_drive(Path::new("/mnt/c/Users/x/f")) && is_windows_drive(Path::new("/mnt/D/x")));
        assert!(!is_windows_drive(Path::new("/mnt/data/x")) && !is_windows_drive(Path::new("/home/x")) && !is_windows_drive(Path::new("/tmp/mnt/c/x")));
        // Remove the environment: values and versions go, bases on it are refused first.
        set_base(&e, &p, "demo", Some("qa")).unwrap();
        assert!(delete_environment(&e, &p, "qa").is_err());
        set_base(&e, &p, "demo", None).unwrap();
        delete_environment(&e, &p, "qa").unwrap();
        assert!(e.vault.values("project:shop", "qa").unwrap().is_empty());
        assert!(list_versions(&e, &l, "qa")["versions"].as_array().unwrap().is_empty());
        // Rename: the first three too. The name moves, the values and the slug stay, and it can be found by either.
        rename_environment(&e, &p, "dev", "Local").unwrap();
        rename_environment(&e, &p, "staging", "UAT EU").unwrap();
        assert_eq!(e.vault.values("project:shop", "dev").unwrap()["API_KEY"], "secret-one");
        let dev = env_choices(&e, &p).into_iter().find(|x| x.slug == "dev").unwrap();
        assert_eq!(dev.name, "Local");
        assert_eq!(find_env(&e, &p, "local").as_deref(), Some("dev"));
        assert_eq!(find_env(&e, &p, "dev").as_deref(), Some("dev"));
        assert_eq!(find_env(&e, &p, "uat-eu").as_deref(), Some("staging"));
        assert_eq!(find_env(&e, &p, "nope"), None);
        assert!(rename_environment(&e, &p, "prod", "local").is_err(), "name taken");
        assert!(rename_environment(&e, &p, "prod", "Dev").is_err(), "reads as another's slug");
        assert!(rename_environment(&e, &p, "prod", "  ").is_err());
        assert!(rename_environment(&e, &p, "nope", "Fine").is_err());
        assert!(add_environment(&e, &p, "uat eu", Some("uat2"), None, None).is_err(), "a new one can't take the name either");
        rename_environment(&e, &p, "dev", "LOCAL").unwrap();
        assert_eq!(env_slugs(&e, &p).iter().filter(|x| x.as_str() == "dev").count(), 1);
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn env_files_scan() {
        let (e, tmp, p) = engine();
        let root = Path::new(&p.path);
        std::fs::write(root.join(".env"), "A=1\nB=2\n").unwrap();
        std::fs::write(root.join(".env.example"), "A=\n").unwrap();
        std::fs::write(root.join("api").join(".env.local"), "C=3\n").unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules").join(".env"), "X=1\n").unwrap();
        assert_eq!(repo_env_files(root), vec![".env", "api/.env.local"]);
        drop(e);
        let _ = std::fs::remove_dir_all(tmp);
    }
}
