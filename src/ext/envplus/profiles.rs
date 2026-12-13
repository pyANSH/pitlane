//! Environment profiles (track T1a): what an environment of a project owns besides its values.
//!
//! - Safety per (project, environment): `local` | `shared` | `production`, by slug when nobody set it (`local`, `dev`,
//!   `test` -> local; `prod`, `production`, `live` -> production; anything else -> shared). Every service gets it as
//!   `FORGE_ENV_SAFETY`; hooks run only where it is `local`; starting a `production` environment needs the person.
//! - Hooks: commands run in order before the services start (migrations, seeds), in a service's folder with its values.
//! - Per-service overrides (`service_env`): off in this environment, another command, another port.
//! - Readiness: what stops a start before it touches anything (Docker), as one plain
//!   sentence each. The decision (`decide`) is pure; `facts` asks the machine through a `Probe` (a fake in tests).
//! - Derived names: a connection's URL split into the names an app wants (`{host}`, `{port}`...), and S3 buckets.

use crate::engine::Engine;
use crate::store::Project;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub type R<T> = Result<T, String>;

pub const SCHEMA: &str = r#"
CREATE TABLE env_profiles (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, env TEXT NOT NULL,
  safety TEXT CHECK (safety IS NULL OR safety IN ('local','shared','production')),
  aws_mode TEXT NOT NULL DEFAULT 'inherit' CHECK (aws_mode IN ('inherit','none','own')),
  aws_profile TEXT, aws_region TEXT, hooks TEXT NOT NULL DEFAULT '[]', updated_at INTEGER NOT NULL,
  PRIMARY KEY (project_id, env));
CREATE TABLE service_env (
  service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE, env TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1, command TEXT, port INTEGER CHECK (port IS NULL OR port BETWEEN 1 AND 65535),
  PRIMARY KEY (service_id, env));
"#;

pub const HOOK_TIMEOUT_DEFAULT: u64 = 600;
const MAX_HOOKS: usize = 20;

// safety -------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Safety {
    Local,
    Shared,
    Production,
}

impl Safety {
    pub fn as_str(self) -> &'static str {
        match self {
            Safety::Local => "local",
            Safety::Shared => "shared",
            Safety::Production => "production",
        }
    }
    pub fn parse(s: &str) -> Option<Safety> {
        match s {
            "local" => Some(Safety::Local),
            "shared" => Some(Safety::Shared),
            "production" => Some(Safety::Production),
            _ => None,
        }
    }
}

/// Names Forge knows the meaning of.
pub fn known_slug(slug: &str) -> bool {
    matches!(slug, "local" | "dev" | "development" | "test" | "ci" | "prod" | "production" | "live")
}

/// The safety an environment has until someone sets one: the known local names are local, the known production
/// names production, and every other name production until the person picks (R5: an unknown name is never "shared").
pub fn default_safety(slug: &str) -> Safety {
    match slug {
        "local" | "dev" | "development" | "test" | "ci" => Safety::Local,
        _ => Safety::Production,
    }
}

/// The environment's safety is only a guess: nobody picked one, the name isn't one Forge knows, and nothing it
/// builds on is production. The window shows the chooser (Local / Shared / Production); until it is answered the
/// window can still start it (as before), and an agent can't.
pub fn safety_unset(e: &Engine, pid: &str, env: &str) -> bool {
    !known_slug(env) && !profile(e, pid, env).safety_set && chain_safety(e, pid, env) < Safety::Production
}

// the profile --------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Hook {
    pub name: String,
    pub service: String,
    pub command: String,
    #[serde(default = "before_start")]
    pub when: String,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

fn before_start() -> String {
    "before-start".into()
}
fn default_timeout() -> u64 {
    HOOK_TIMEOUT_DEFAULT
}

#[derive(Clone, Debug, PartialEq)]
pub struct Profile {
    pub env: String,
    pub safety: Safety,
    /// Someone chose `safety` (false: it is the slug's default).
    pub safety_set: bool,
    pub hooks: Vec<Hook>,
}

pub fn profile(e: &Engine, pid: &str, env: &str) -> Profile {
    type Row = (Option<String>, String);
    let row: Result<Option<Row>, ()> = e
        .store
        .with(|c| {
            c.query_row(
                "SELECT safety, hooks FROM env_profiles WHERE project_id=? AND env=?",
                params![pid, env],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
        })
        .map_err(|_| ());
    let row = match row {
        Ok(r) => r,
        // The guard fails closed: a row Forge can't read means production.
        Err(()) => return Profile { env: env.into(), safety: Safety::Production, safety_set: false, hooks: vec![] },
    };
    let Some((safety, hooks)) = row else {
        return Profile { env: env.into(), safety: default_safety(env), safety_set: false, hooks: vec![] };
    };
    let set = safety.as_deref().and_then(Safety::parse);
    Profile { env: env.into(), safety: set.unwrap_or_else(|| default_safety(env)), safety_set: set.is_some(), hooks: serde_json::from_str(&hooks).unwrap_or_default() }
}

/// The highest safety of the environments `env` builds on (Local when none; Production when they can't be read).
pub fn chain_safety(e: &Engine, pid: &str, env: &str) -> Safety {
    let bases: Result<BTreeMap<String, String>, String> = e.store.with(|c| {
        let mut st = c.prepare("SELECT env, base FROM env_bases WHERE project_id=?")?;
        st.query_map([pid], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    });
    let Ok(bases) = bases else { return Safety::Production };
    super::layers::chain_in(&bases, env).iter().map(|b| profile(e, pid, b).safety).max().unwrap_or(Safety::Local)
}

/// An environment's safety: its own (set, or by slug) or, when higher, that of an environment it builds on. A
/// `test` built on `prod` is production.
pub fn safety(e: &Engine, pid: &str, env: &str) -> Safety {
    profile(e, pid, env).safety.max(chain_safety(e, pid, env))
}

/// Sets only the safety row (a copied environment takes its source's; a deleted one keeps what it was).
pub fn pin_safety(e: &Engine, pid: &str, env: &str, s: Safety) -> R<()> {
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO env_profiles(project_id, env, safety, updated_at) VALUES(?,?,?,?) ON CONFLICT(project_id, env) DO UPDATE SET safety=excluded.safety",
                params![pid, env, s.as_str(), crate::store::now()],
            )
        })
        .map(|_| ())
}

/// An environment goes: its hooks and per-service overrides go with it, its safety stays (as high as it was), so
/// removing and adding it again can't make it less protected.
pub fn on_delete(e: &Engine, pid: &str, env: &str) -> R<()> {
    let s = safety(e, pid, env);
    pin_safety(e, pid, env, s)?;
    e.store
        .with(|c| {
            c.execute("UPDATE env_profiles SET hooks='[]' WHERE project_id=? AND env=?", params![pid, env])?;
            c.execute("DELETE FROM service_env WHERE env=? AND service_id IN (SELECT id FROM services WHERE project_id=?)", params![env, pid])
        })
        .map(|_| ())
}

/// The hook names an environment of the project uses (a service can't take one).
pub fn hook_names(e: &Engine, pid: &str) -> Vec<String> {
    let rows: Vec<String> = e.store.with(|c| c.prepare("SELECT hooks FROM env_profiles WHERE project_id=?")?.query_map([pid], |r| r.get(0))?.collect()).unwrap_or_default();
    rows.iter().flat_map(|h| serde_json::from_str::<Vec<Hook>>(h).unwrap_or_default()).map(|h| h.name).collect()
}

/// What each service runs in `env`: (service, command, from this environment's override, on).
pub fn commands(e: &Engine, p: &Project, env: &str) -> Vec<(String, String, bool, bool)> {
    e.store
        .services(Some(&p.id))
        .into_iter()
        .map(|s| {
            let o = service_env(e, &s.id, env);
            let over = o.command.is_some();
            (s.name, o.command.unwrap_or(s.command), over, o.enabled)
        })
        .collect()
}

fn save(e: &Engine, pid: &str, p: &Profile) -> R<()> {
    e.store
        .with(|c| {
            c.execute(
                "INSERT INTO env_profiles(project_id, env, safety, hooks, updated_at) VALUES(?,?,?,?,?)
                 ON CONFLICT(project_id, env) DO UPDATE SET safety=excluded.safety, hooks=excluded.hooks, updated_at=excluded.updated_at",
                params![pid, p.env, p.safety_set.then(|| p.safety.as_str()), serde_json::to_string(&p.hooks).unwrap_or_else(|_| "[]".into()), crate::store::now()],
            )
        })
        .map(|_| ())
}

// per-service overrides ----------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceEnv {
    pub enabled: bool,
    pub command: Option<String>,
    pub port: Option<u16>,
}

impl Default for ServiceEnv {
    fn default() -> Self {
        ServiceEnv { enabled: true, command: None, port: None }
    }
}

pub fn service_env(e: &Engine, service_id: &str, env: &str) -> ServiceEnv {
    e.store
        .with(|c| {
            c.query_row("SELECT enabled, command, port FROM service_env WHERE service_id=? AND env=?", params![service_id, env], |r| {
                Ok(ServiceEnv { enabled: r.get::<_, i64>(0)? != 0, command: r.get(1)?, port: r.get::<_, Option<i64>>(2)?.and_then(|p| u16::try_from(p).ok()) })
            })
            .optional()
        })
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn put_service_env(e: &Engine, service_id: &str, env: &str, v: Option<&ServiceEnv>) -> R<()> {
    e.store
        .with(|c| match v {
            Some(v) if *v != ServiceEnv::default() => c.execute(
                "INSERT INTO service_env(service_id, env, enabled, command, port) VALUES(?,?,?,?,?)
                 ON CONFLICT(service_id, env) DO UPDATE SET enabled=excluded.enabled, command=excluded.command, port=excluded.port",
                params![service_id, env, v.enabled as i64, v.command, v.port.map(i64::from)],
            ),
            _ => c.execute("DELETE FROM service_env WHERE service_id=? AND env=?", params![service_id, env]),
        })
        .map(|_| ())
}

// setup-run Undo ----------------------------------------------------------------------------------------------------

/// Every profile and override row of a project, as they are now (for a setup run's Undo).
pub fn snapshot(e: &Engine, pid: &str) -> Value {
    let profiles: Vec<Value> = e
        .store
        .with(|c| {
            c.prepare("SELECT env, safety, aws_mode, aws_profile, aws_region, hooks FROM env_profiles WHERE project_id=? ORDER BY env")?
                .query_map([pid], |r| {
                    Ok(json!({"env": r.get::<_, String>(0)?, "safety": r.get::<_, Option<String>>(1)?, "awsMode": r.get::<_, String>(2)?, "awsProfile": r.get::<_, Option<String>>(3)?, "awsRegion": r.get::<_, Option<String>>(4)?, "hooks": r.get::<_, String>(5)?}))
                })?
                .collect()
        })
        .unwrap_or_default();
    let services: Vec<Value> = e
        .store
        .with(|c| {
            c.prepare("SELECT se.service_id, se.env, se.enabled, se.command, se.port FROM service_env se JOIN services s ON s.id=se.service_id WHERE s.project_id=? ORDER BY se.service_id, se.env")?
                .query_map([pid], |r| {
                    Ok(json!({"service": r.get::<_, String>(0)?, "env": r.get::<_, String>(1)?, "enabled": r.get::<_, i64>(2)?, "command": r.get::<_, Option<String>>(3)?, "port": r.get::<_, Option<i64>>(4)?}))
                })?
                .collect()
        })
        .unwrap_or_default();
    json!({"profiles": profiles, "services": services})
}

/// The environments a project has a service override for. (Not its profile rows: a removed environment keeps its
/// safety row on purpose, and must not come back in the list because of it.)
pub fn profiled_envs(e: &Engine, pid: &str) -> Vec<String> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT DISTINCT env FROM service_env WHERE service_id IN (SELECT id FROM services WHERE project_id=?1)")?;
            st.query_map([pid], |r| r.get::<_, String>(0))?.collect()
        })
        .unwrap_or_default()
}

/// Puts a project's profile and override rows back as `snapshot` saw them (rows made since are removed), except
/// safety: an environment never comes back less protected than it is now.
pub fn restore(e: &Engine, pid: &str, snap: &Value) -> R<()> {
    let list = |k: &str| snap[k].as_array().cloned().unwrap_or_default();
    // Own safety now, per environment with a row (set or not, its own level).
    let now: Vec<(String, Safety)> = e
        .store
        .with(|c| c.prepare("SELECT env FROM env_profiles WHERE project_id=?")?.query_map([pid], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>())?
        .into_iter()
        .map(|env| {
            let s = profile(e, pid, &env).safety;
            (env, s)
        })
        .collect();
    let keep = |env: &str, snap_safety: Option<&str>| -> Option<String> {
        let then = snap_safety.and_then(Safety::parse).unwrap_or_else(|| default_safety(env));
        match now.iter().find(|(x, _)| x == env) {
            Some((_, cur)) if *cur > then => Some(cur.as_str().to_string()),
            _ => snap_safety.map(String::from),
        }
    };
    e.store.with(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM env_profiles WHERE project_id=?", [pid])?;
        tx.execute("DELETE FROM service_env WHERE service_id IN (SELECT id FROM services WHERE project_id=?)", [pid])?;
        let mut done: Vec<String> = vec![];
        for x in list("profiles") {
            let env = x["env"].as_str().unwrap_or("").to_string();
            tx.execute(
                "INSERT INTO env_profiles(project_id, env, safety, aws_mode, aws_profile, aws_region, hooks, updated_at) VALUES(?,?,?,?,?,?,?,?)",
                params![pid, env, keep(&env, x["safety"].as_str()), x["awsMode"].as_str().unwrap_or("inherit"), x["awsProfile"].as_str(), x["awsRegion"].as_str(), x["hooks"].as_str().unwrap_or("[]"), crate::store::now()],
            )?;
            done.push(env);
        }
        for (env, cur) in now.iter().filter(|(env, _)| !done.contains(env)) {
            if *cur > default_safety(env) {
                tx.execute("INSERT INTO env_profiles(project_id, env, safety, updated_at) VALUES(?,?,?,?)", params![pid, env, cur.as_str(), crate::store::now()])?;
            }
        }
        for x in list("services") {
            // A service the Undo removed again takes its overrides with it.
            tx.execute(
                "INSERT INTO service_env(service_id, env, enabled, command, port) SELECT ?1,?2,?3,?4,?5 WHERE EXISTS (SELECT 1 FROM services WHERE id=?1)",
                params![x["service"].as_str(), x["env"].as_str(), x["enabled"].as_i64().unwrap_or(1), x["command"].as_str(), x["port"].as_i64()],
            )?;
        }
        tx.commit()
    })
}

// validation (pure) --------------------------------------------------------------------------------------------------

fn hook_name_ok(n: &str) -> bool {
    (1..=40).contains(&n.len()) && n.starts_with(|c: char| c.is_ascii_lowercase()) && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// Hooks from a request: `[{name, service, command, when?, timeoutSeconds?}]`. `services` are the project's service
/// names: a hook names one of them, and can't take one's name (its output goes to the logs under the hook's name).
pub fn parse_hooks(v: &Value, services: &[String]) -> R<Vec<Hook>> {
    let list = v.as_array().ok_or("hooks: a list of {name, service, command}")?;
    if list.len() > MAX_HOOKS {
        return Err(format!("at most {MAX_HOOKS} hooks"));
    }
    let mut out: Vec<Hook> = vec![];
    for (i, h) in list.iter().enumerate() {
        let n = i + 1;
        let st = |k: &str| h.get(k).and_then(|x| x.as_str()).map(str::trim).unwrap_or("");
        let name = st("name");
        if !hook_name_ok(name) {
            return Err(format!("hook {n}: a name of lowercase letters, digits, - and _, starting with a letter (up to 40)"));
        }
        if out.iter().any(|x| x.name == name) {
            return Err(format!("hook {n}: two hooks are called {name}"));
        }
        if services.iter().any(|s| s == name) {
            return Err(format!("hook {n}: {name} is already a service's name: pick another (the logs show the hook under its name)"));
        }
        let service = st("service");
        if !services.iter().any(|s| s == service) {
            return Err(if service.is_empty() { format!("hook {n}: name the service it runs as (its folder and values)") } else { format!("hook {n}: there is no service {service}") });
        }
        let command = st("command");
        if command.is_empty() || command.len() > 2000 {
            return Err(format!("hook {n}: a command (up to 2000 characters)"));
        }
        let when = match st("when") {
            "" | "before-start" => "before-start",
            w => return Err(format!("hook {n}: when `{w}`: only before-start")),
        };
        let timeout = match h.get("timeoutSeconds") {
            None | Some(Value::Null) => HOOK_TIMEOUT_DEFAULT,
            Some(t) => t.as_u64().filter(|t| (5..=3600).contains(t)).ok_or_else(|| format!("hook {n}: timeoutSeconds from 5 to 3600"))?,
        };
        out.push(Hook { name: name.into(), service: service.into(), command: command.into(), when: when.into(), timeout_seconds: timeout });
    }
    Ok(out)
}

const PLACEHOLDERS: &[&str] = &["url", "host", "port", "user", "password", "database"];

/// Each piece of a template: literal text, or a placeholder name (checked against `PLACEHOLDERS`).
fn pieces(t: &str) -> R<Vec<(bool, &str)>> {
    let mut out = vec![];
    let mut rest = t;
    while let Some(i) = rest.find('{') {
        if i > 0 {
            out.push((false, &rest[..i]));
        }
        let after = &rest[i + 1..];
        let end = after.find('}').ok_or_else(|| format!("`{t}`: a {{ without its }}"))?;
        let name = &after[..end];
        if !PLACEHOLDERS.contains(&name) {
            return Err(format!("`{{{name}}}` isn't something Forge knows: use {{url}}, {{host}}, {{port}}, {{user}}, {{password}} or {{database}}"));
        }
        out.push((true, name));
        rest = &after[end + 1..];
    }
    if !rest.is_empty() {
        out.push((false, rest));
    }
    Ok(out)
}

/// `{host}:{port}` with the pieces of `url`.
pub fn render(template: &str, url: &str) -> R<String> {
    let parts = crate::containers::url_parts(url).ok_or("the connection's URL can't be read")?;
    let mut s = String::new();
    for (ph, x) in pieces(template)? {
        if !ph {
            s.push_str(x);
            continue;
        }
        match x {
            "url" => s.push_str(url),
            "host" => s.push_str(&parts.host),
            "port" => {
                if parts.port != 0 {
                    s.push_str(&parts.port.to_string())
                }
            }
            "user" => s.push_str(&parts.user),
            "password" => s.push_str(&parts.password),
            _ => s.push_str(&parts.database),
        }
    }
    Ok(s)
}

/// A name a connection or link may set: an env var name that doesn't steer the shell, the loader, the runtime, git,
/// Forge or which AWS credentials are used. `AWS_ENDPOINT_URL` / `AWS_ENDPOINT_URL_<SERVICE>` stay allowed (an S3
/// emulator needs `AWS_ENDPOINT_URL_S3`).
pub fn settable_name(n: &str) -> bool {
    const EXACT: &[&str] = &[
        "PATH", "HOME", "SHELL", "USER", "NODE_OPTIONS", "PYTHONPATH", "PYTHONSTARTUP", "RUBYOPT", "PERL5OPT", "BASH_ENV", "ENV", "PROMPT_COMMAND",
        "AWS_PROFILE", "AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_SDK_LOAD_CONFIG", "AWS_CONFIG_FILE",
        "AWS_SHARED_CREDENTIALS_FILE", "AWS_ROLE_ARN", "AWS_WEB_IDENTITY_TOKEN_FILE", "AWS_REGION", "AWS_DEFAULT_REGION",
    ];
    const PREFIX: &[&str] = &["LD_", "DYLD_", "GIT_", "FORGE_"];
    let shape = n.len() <= 128 && n.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    shape && !EXACT.contains(&n) && !PREFIX.iter().any(|p| n.starts_with(p))
}

/// `derive` from a request: `{NAME: template}`; names are env var names, templates use known placeholders only.
pub fn parse_derive(v: &Value) -> R<BTreeMap<String, String>> {
    let o = match v {
        Value::Null => return Ok(BTreeMap::new()),
        Value::Object(o) => o,
        _ => return Err("derive: an object of NAME -> template, like {\"DB_HOST\": \"{host}\"}".into()),
    };
    if o.len() > 30 {
        return Err("derive: at most 30 names".into());
    }
    let mut out = BTreeMap::new();
    for (k, t) in o {
        if !settable_name(k) {
            return Err(format!("derive: `{k}` isn't a name Forge can set (it changes how programs run or which credentials they use)"));
        }
        let t = t.as_str().filter(|t| !t.is_empty() && t.len() <= 500).ok_or_else(|| format!("derive: {k} needs a template (up to 500 characters)"))?;
        if !pieces(t).map_err(|x| format!("derive {k}: {x}"))?.iter().any(|(ph, _)| *ph) {
            return Err(format!("derive: {k} needs at least one of {{url}} {{host}} {{port}} {{user}} {{password}} {{database}}"));
        }
        out.insert(k.clone(), t.to_string());
    }
    Ok(out)
}

/// Every derived name with its value (a template that can't be filled is left out and named in the second list).
pub fn derived(derive: &BTreeMap<String, String>, url: &str) -> (BTreeMap<String, String>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut bad = vec![];
    for (k, t) in derive {
        match render(t, url) {
            Ok(v) => {
                out.insert(k.clone(), v);
            }
            Err(_) => bad.push(k.clone()),
        }
    }
    (out, bad)
}

fn bucket_ok(b: &str) -> bool {
    (3..=63).contains(&b.len())
        && b.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
        && b.starts_with(|c: char| c.is_ascii_alphanumeric())
        && b.ends_with(|c: char| c.is_ascii_alphanumeric())
}

/// `buckets` from a request: bucket names, or `$NAME` (the value the service has for NAME at start).
pub fn parse_buckets(v: &Value) -> R<Vec<String>> {
    let list = match v {
        Value::Null => return Ok(vec![]),
        Value::Array(a) => a,
        _ => return Err("buckets: a list of bucket names or $NAME".into()),
    };
    if list.len() > 20 {
        return Err("buckets: at most 20".into());
    }
    let mut out: Vec<String> = vec![];
    for b in list {
        let b = b.as_str().map(str::trim).unwrap_or("");
        let ok = match b.strip_prefix('$') {
            Some(n) => crate::vault::valid_name(n),
            None => bucket_ok(b),
        };
        if !ok {
            return Err(format!("buckets: `{b}` is neither a bucket name (3-63 of a-z 0-9 . -) nor $NAME"));
        }
        if !out.iter().any(|x| x == b) {
            out.push(b.to_string());
        }
    }
    Ok(out)
}

/// A bucket entry to the bucket's name at start (`$NAME` from the service's values); None when it can't be one.
pub fn resolve_bucket(b: &str, vals: &BTreeMap<String, String>) -> Option<String> {
    let name = match b.strip_prefix('$') {
        Some(n) => vals.get(n)?.trim().to_string(),
        None => b.to_string(),
    };
    bucket_ok(&name).then_some(name)
}

// read and set (API and MCP) -----------------------------------------------------------------------------------------

pub fn view(e: &Engine, p: &Project, env: &str) -> Value {
    let pr = profile(e, &p.id, env);
    let services: serde_json::Map<String, Value> = e
        .store
        .services(Some(&p.id))
        .into_iter()
        .map(|s| {
            let o = service_env(e, &s.id, env);
            (s.name, json!(o))
        })
        .collect();
    let edges = e.store.edges(Some(&p.id));
    let res = e.store.resources(Some(&p.id));
    let connections: Vec<Value> = edges
        .iter()
        .map(|x| {
            let kind = res.iter().find(|r| r.id == x.resource_id).map(|r| r.kind.clone()).unwrap_or_default();
            json!({"id": x.id, "envName": x.env_name, "kind": kind, "envs": x.envs, "applies": crate::deps::applies(&x.envs, env), "derived": x.derive.keys().collect::<Vec<_>>(), "buckets": x.buckets})
        })
        .collect();
    // What starting there runs (commands are settings, not values), so a confirm can show them.
    let commands: Vec<Value> = commands(e, p, env).into_iter().map(|(n, c, over, on)| json!({"service": n, "command": c, "override": over, "enabled": on})).collect();
    json!({
        "projectId": p.id, "environment": env, "safety": safety(e, &p.id, env), "ownSafety": pr.safety, "safetySet": pr.safety_set, "safetyUnset": safety_unset(e, &p.id, env),
        "builtOnSafety": chain_safety(e, &p.id, env), "commands": commands,
        "hooks": pr.hooks, "services": services, "connections": connections,
        "active": p.run_env == env,
    })
}

/// Changes the profile: `safety` (null: back to the slug's default), `hooks`
/// (the whole list), `services` (`{name: {enabled, command, port}}`, null removes the override). Not from the window
/// (an agent), safety may only go up: lowering it would let hooks run against a shared database, or skip the
/// production guard.
pub fn set(e: &Engine, p: &Project, env: &str, b: &Value, from_window: bool) -> R<Value> {
    if !crate::ext::envplus::layers::env_slugs(e, p).iter().any(|x| x == env) {
        return Err(format!("{} has no {env} environment: add it first", p.name));
    }
    let mut pr = profile(e, &p.id, env);
    let before = pr.clone();
    let base = chain_safety(e, &p.id, env);
    let eff_before = pr.safety.max(base);
    let ask = |what: &str| format!("{what} in {env} ({}): ask the person to change this in the Forge window", eff_before.as_str());
    if !from_window {
        // An agent may only touch what runs where nothing is shared.
        let local = eff_before == Safety::Local;
        if b.get("hooks").is_some() && !local {
            return Err(ask("Hooks"));
        }
        if b.get("services").is_some() && !local {
            return Err(ask("Service changes"));
        }
    }
    if let Some(v) = b.get("safety") {
        let (s, chosen) = match v {
            Value::Null => (default_safety(env), false),
            Value::String(x) if x.is_empty() => (default_safety(env), false),
            Value::String(x) => (Safety::parse(x).ok_or("safety: local, shared or production")?, true),
            _ => return Err("safety: local, shared or production".into()),
        };
        if s.max(base) < eff_before && !from_window {
            return Err(format!("{env} is {}: only the person can make it less protected, in the Forge window", eff_before.as_str()));
        }
        pr.safety = s;
        pr.safety_set = chosen;
    }
    let names: Vec<String> = e.store.services(Some(&p.id)).into_iter().map(|s| s.name).collect();
    if let Some(h) = b.get("hooks") {
        pr.hooks = if h.is_null() { vec![] } else { parse_hooks(h, &names)? };
    }
    // Overrides are checked whole before any is written.
    let mut overrides: Vec<(String, Option<ServiceEnv>)> = vec![];
    if let Some(o) = b.get("services").filter(|v| !v.is_null()) {
        let o = o.as_object().ok_or("services: {name: {enabled, command, port}}")?;
        for (name, v) in o {
            let svc = e.store.services(Some(&p.id)).into_iter().find(|s| s.name == *name).ok_or_else(|| format!("{} has no service {name}", p.name))?;
            if v.is_null() {
                overrides.push((svc.id, None));
                continue;
            }
            let mut cur = service_env(e, &svc.id, env);
            if let Some(x) = v.get("enabled") {
                cur.enabled = x.as_bool().ok_or_else(|| format!("services.{name}.enabled: true or false"))?;
            }
            if let Some(x) = v.get("command") {
                cur.command = match x {
                    Value::Null => None,
                    Value::String(c) if c.trim().is_empty() => None,
                    Value::String(c) if c.len() <= 2000 => Some(c.trim().to_string()),
                    _ => return Err(format!("services.{name}.command: a command (up to 2000 characters) or null")),
                };
            }
            if let Some(x) = v.get("port") {
                cur.port = match x {
                    Value::Null => None,
                    _ => Some(x.as_u64().and_then(|p| u16::try_from(p).ok()).filter(|p| *p >= 1).ok_or_else(|| format!("services.{name}.port: 1 to 65535 or null"))?),
                };
            }
            overrides.push((svc.id, Some(cur)));
        }
    }
    if pr != before {
        save(e, &p.id, &pr)?;
    }
    // Setup steps run with the environment's values: the person's are approved, an agent's wait for the person
    // (the start that would run them asks), once per content (H1).
    if b.get("hooks").is_some() {
        crate::authority::note_hooks(e, &p.id, env, &pr.hooks, from_window);
    }
    for (sid, o) in &overrides {
        let was = service_env(e, sid, env).command;
        put_service_env(e, sid, env, o.as_ref())?;
        // A command this environment runs instead of the service's own: the person's is approved, an agent's waits
        // for the person (the start that gives it values asks).
        if let Some(c) = o.as_ref().and_then(|o| o.command.clone()).filter(|c| was.as_ref() != Some(c))
            && let Some(mut svc) = e.store.services(Some(&p.id)).into_iter().find(|s| s.id == *sid)
        {
            svc.command = c;
            crate::authority::note_command_env(e, &svc, env, from_window);
        }
    }
    let mut what = vec![];
    if pr.safety != before.safety || pr.safety_set != before.safety_set {
        what.push(format!("safety {}", pr.safety.as_str()));
    }
    if pr.hooks != before.hooks {
        what.push(format!("{} hook{}", pr.hooks.len(), if pr.hooks.len() == 1 { "" } else { "s" }));
    }
    if !overrides.is_empty() {
        what.push(format!("{} service override{}", overrides.len(), if overrides.len() == 1 { "" } else { "s" }));
    }
    if !what.is_empty() {
        e.store.add_event("env.profile", Some(&p.id), None, &format!("{}: environment {env}: {}", p.name, what.join(", ")));
        e.bump();
    }
    Ok(view(e, p, env))
}

// readiness ----------------------------------------------------------------------------------------------------------

/// One reason a start can't go ahead, in one plain sentence, and what fixes it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Blocker {
    /// `docker`
    pub kind: String,
    pub message: String,
    pub fix: String,
    /// What the fix acts on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

fn blocker(kind: &str, message: String, fix: String, target: Option<String>) -> Blocker {
    Blocker { kind: kind.into(), message, fix, target }
}

/// What an environment needs from this computer (read from Forge's own tables only).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Needs {
    pub env: String,
    /// The environment's name, for sentences (empty: the slug).
    pub name: String,
    /// Container kinds its connections use there.
    pub containers: Vec<String>,
}

/// What the machine says (asked through a `Probe`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    /// None: Docker isn't installed.
    pub docker: Option<bool>,
}

pub fn needs(e: &Engine, p: &Project, env: &str) -> Needs {
    let mut n = Needs { env: env.into(), name: super::layers::env_name(e, p, env), ..Default::default() };
    let res = e.store.resources(Some(&p.id));
    for x in e.store.edges(Some(&p.id)).into_iter().filter(|x| crate::deps::applies(&x.envs, env)) {
        if let Some(r) = res.iter().find(|r| r.id == x.resource_id && r.mode == "shared")
            && !n.containers.contains(&r.kind)
        {
            n.containers.push(r.kind.clone());
        }
    }
    n
}

/// The machine, as readiness sees it. `RealProbe` asks Docker; tests use a fake.
pub trait Probe: Send + Sync {
    fn docker(&self) -> Option<bool>;
}

pub struct RealProbe;

impl Probe for RealProbe {
    fn docker(&self) -> Option<bool> {
        crate::containers::daemon_up(std::time::Duration::from_secs(8))
    }
}

/// Asks only what `n` needs: no Docker call without a container.
pub fn facts(probe: &dyn Probe, n: &Needs) -> Facts {
    let mut f = Facts { docker: Some(true) };
    if !n.containers.is_empty() {
        f.docker = probe.docker();
    }
    f
}

/// The blockers, from what is needed and what the machine said. Pure.
pub fn decide(n: &Needs, f: &Facts) -> Vec<Blocker> {
    let mut out = vec![];
    let env = if n.name.is_empty() { &n.env } else { &n.name };
    if !n.containers.is_empty() {
        let what = n.containers.join(", ");
        match f.docker {
            None => out.push(blocker("docker", format!("Docker is not installed, and {env} uses {what} from Forge."), "Install Docker (Setup), then try again.".into(), None)),
            Some(false) => out.push(blocker("docker", format!("Docker isn't answering, and {env} uses {what} from Forge."), crate::containers::start_hint(), None)),
            Some(true) => {}
        }
    }
    out
}

/// Blockers and notes in one pass (one set of machine checks). Nothing here only notes now.
pub fn readiness_full(e: &Engine, p: &Project, env: &str) -> (Vec<Blocker>, Vec<String>) {
    let n = needs(e, p, env);
    let f = facts(e.probe.as_ref(), &n);
    (decide(&n, &f), vec![])
}

/// Blockers as one error line (each sentence, then its fix).
pub fn sentence(project: &str, env: &str, b: &[Blocker]) -> String {
    let list: Vec<String> = b.iter().map(|x| format!("{} {}", x.message, x.fix)).collect();
    format!("{project} can't start in {env}: {}", list.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safety_defaults_by_slug() {
        for s in ["local", "dev", "development", "test", "ci"] {
            assert_eq!(default_safety(s), Safety::Local, "{s}");
        }
        // Every name Forge doesn't know is production until the person picks (R5).
        for s in ["prod", "production", "live", "staging", "prod-eu", "prd", "sandbox", "uat", "qa", "local-2"] {
            assert_eq!(default_safety(s), Safety::Production, "{s}");
        }
        assert!(Safety::Local < Safety::Shared && Safety::Shared < Safety::Production);
        assert_eq!(Safety::parse("shared"), Some(Safety::Shared));
        assert_eq!(Safety::parse("Shared"), None);
    }

    #[test]
    fn hooks_are_checked() {
        let svcs = vec!["api".to_string(), "web".to_string()];
        let h = parse_hooks(&json!([{"name": "migrate", "service": "api", "command": "npm run migrate"}, {"name": "seed", "service": "api", "command": "npm run seed", "timeoutSeconds": 30}]), &svcs).unwrap();
        assert_eq!(h.len(), 2);
        assert_eq!((h[0].timeout_seconds, h[0].when.as_str()), (HOOK_TIMEOUT_DEFAULT, "before-start"));
        assert_eq!(h[1].timeout_seconds, 30);
        let bad = |v: Value| parse_hooks(&v, &svcs).unwrap_err();
        assert!(bad(json!([{"name": "Migrate", "service": "api", "command": "x"}])).contains("name"));
        assert!(bad(json!([{"name": "m", "service": "nope", "command": "x"}])).contains("no service nope"));
        assert!(bad(json!([{"name": "m", "service": "", "command": "x"}])).contains("name the service"));
        assert!(bad(json!([{"name": "m", "service": "api", "command": "  "}])).contains("command"));
        assert!(bad(json!([{"name": "m", "service": "api", "command": "x", "timeoutSeconds": 4}])).contains("5 to 3600"));
        assert!(bad(json!([{"name": "m", "service": "api", "command": "x", "timeoutSeconds": 3601}])).contains("5 to 3600"));
        assert!(bad(json!([{"name": "m", "service": "api", "command": "x", "when": "after-start"}])).contains("before-start"));
        assert!(bad(json!([{"name": "web", "service": "api", "command": "x"}])).contains("service's name"));
        assert!(bad(json!([{"name": "m", "service": "api", "command": "x"}, {"name": "m", "service": "api", "command": "y"}])).contains("two hooks"));
        assert!(bad(json!({"name": "m"})).contains("list"));
        assert!(parse_hooks(&json!([{"name": "m", "service": "api", "command": "x", "timeoutSeconds": 5}]), &svcs).is_ok());
        assert!(parse_hooks(&json!([{"name": "m", "service": "api", "command": "x", "timeoutSeconds": 3600}]), &svcs).is_ok());
    }

    #[test]
    fn derived_names_from_a_url() {
        let url = "postgres://storefront:p%40ss%3Aw0rd@127.0.0.1:18032/storefront_dev?sslmode=disable";
        assert_eq!(render("{host}", url).unwrap(), "127.0.0.1");
        assert_eq!(render("{port}", url).unwrap(), "18032");
        assert_eq!(render("{user}", url).unwrap(), "storefront");
        assert_eq!(render("{password}", url).unwrap(), "p@ss:w0rd", "decoded");
        assert_eq!(render("{database}", url).unwrap(), "storefront_dev");
        assert_eq!(render("{url}", url).unwrap(), url);
        assert_eq!(render("jdbc:postgresql://{host}:{port}/{database}", url).unwrap(), "jdbc:postgresql://127.0.0.1:18032/storefront_dev");
        assert_eq!(render("plain } text", url).unwrap(), "plain } text");
        assert!(render("{secret}", url).unwrap_err().contains("{secret}"));
        assert!(render("{host", url).unwrap_err().contains("without"));
        assert_eq!(render("{port}", "redis://127.0.0.1").unwrap(), "", "no port: empty");
        let d = parse_derive(&json!({"POSTGRES_DB_HOST": "{host}", "POSTGRES_DB_PASS": "{password}"})).unwrap();
        let (vals, bad) = derived(&d, url);
        assert_eq!(vals["POSTGRES_DB_PASS"], "p@ss:w0rd");
        assert!(bad.is_empty());
        assert!(parse_derive(&json!({"X": "{nope}"})).unwrap_err().contains("{nope}"));
        assert!(parse_derive(&json!({"bad name": "{host}"})).is_err());
        assert!(parse_derive(&json!({"FORGE_ENV": "{host}"})).is_err());
        assert!(parse_derive(&json!({"X": ""})).is_err());
        assert!(parse_derive(&json!(["X"])).is_err());
        assert!(parse_derive(&Value::Null).unwrap().is_empty());
    }

    #[test]
    fn buckets_are_names_or_variables() {
        assert_eq!(parse_buckets(&json!(["storefront-files", "$S3_BUCKET", "storefront-files"])).unwrap(), ["storefront-files", "$S3_BUCKET"]);
        assert!(parse_buckets(&json!(["Storefront"])).is_err());
        assert!(parse_buckets(&json!(["ab"])).is_err());
        assert!(parse_buckets(&json!(["$bad name"])).is_err());
        let vals: BTreeMap<String, String> = [("S3_BUCKET".to_string(), "uploads-1".to_string()), ("BAD".to_string(), "No_Way".to_string())].into();
        assert_eq!(resolve_bucket("$S3_BUCKET", &vals).as_deref(), Some("uploads-1"));
        assert_eq!(resolve_bucket("$BAD", &vals), None);
        assert_eq!(resolve_bucket("$MISSING", &vals), None);
        assert_eq!(resolve_bucket("plain-one", &vals).as_deref(), Some("plain-one"));
    }

    fn needs_all() -> Needs {
        Needs { env: "sandbox".into(), containers: vec!["postgres".into()], ..Default::default() }
    }

    #[test]
    fn readiness_blocks_for_each_kind() {
        let ok = Facts { docker: Some(true) };
        assert!(decide(&needs_all(), &ok).is_empty());
        let kinds = |f: Facts| decide(&needs_all(), &f).into_iter().map(|b| b.kind).collect::<Vec<_>>();
        assert_eq!(kinds(Facts { docker: Some(false) }), ["docker"]);
        assert_eq!(kinds(Facts { docker: None }), ["docker"]);
        // Nothing needed: nothing blocks, whatever the machine says.
        let none = Needs { env: "local".into(), ..Default::default() };
        assert!(decide(&none, &Facts::default()).is_empty());
        let b = decide(&needs_all(), &Facts { docker: None });
        assert!(sentence("storefront", "sandbox", &b).starts_with("storefront can't start in sandbox: Docker is not installed"));
    }

    struct Counting(std::sync::Mutex<Vec<&'static str>>);
    impl Probe for Counting {
        fn docker(&self) -> Option<bool> {
            self.0.lock().unwrap().push("docker");
            Some(true)
        }
    }

    #[test]
    fn names_a_connection_may_set() {
        for ok in ["DATABASE_URL", "POSTGRES_DB_HOST", "_X", "AWS_ENDPOINT_URL", "AWS_ENDPOINT_URL_S3", "S3_BUCKET"] {
            assert!(settable_name(ok), "{ok}");
        }
        for no in ["PATH", "HOME", "LD_PRELOAD", "DYLD_INSERT_LIBRARIES", "NODE_OPTIONS", "GIT_SSH_COMMAND", "FORGE_ENV", "AWS_PROFILE", "AWS_SECRET_ACCESS_KEY", "AWS_REGION", "BASH_ENV", "1X", "A-B", ""] {
            assert!(!settable_name(no), "{no}");
        }
        assert!(parse_derive(&json!({"DB_HOST": "localhost"})).unwrap_err().contains("at least one"), "a template without a placeholder");
        assert!(parse_derive(&json!({"LD_PRELOAD": "{host}"})).is_err());
        assert!(parse_derive(&json!({"AWS_ENDPOINT_URL_S3": "{url}"})).is_ok());
    }

    #[test]
    fn facts_ask_only_what_is_needed() {
        let p = Counting(Default::default());
        facts(&p, &Needs { env: "local".into(), ..Default::default() });
        assert!(p.0.lock().unwrap().is_empty(), "nothing needed, nothing asked");
        facts(&p, &Needs { env: "local".into(), containers: vec!["postgres".into()], ..Default::default() });
        assert_eq!(*p.0.lock().unwrap(), ["docker"]);
    }
}
