//! `.forge/project.yml`: what a teammate's Forge needs to run a project (services, databases, env names per
//! environment, base branches, the pipeline file). Names only, never a value. Written by the owner's Forge from what
//! it knows, committed, and read by a teammate's Forge on clone or import (`apply`): it adds the services it lacks
//! and asks only for the keys its vault does not have yet.

use crate::engine::Engine;
use crate::packages::{config, frontmatter};
use crate::store::Project;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

pub const DEFAULT_FILE: &str = ".forge/project.yml";
const HEADER: &str = "# Forge project file: what a teammate's Forge needs to run this project.\n# Names only, never values: keys live in each person's Forge vault. Written by Forge (team package); commit it.\n";
/// Top-level keys, in the order they are written.
const ORDER: &[&str] = &["version", "name", "services", "databases", "env", "base_branches", "pipeline"];

/// The project file's path in a repo (the `project_file` setting, relative to the repo; never outside it).
pub fn path(e: &Engine, repo: &Path) -> PathBuf {
    let rel = config::read(&config::global_path(e, "team"))
        .ok()
        .flatten()
        .and_then(|d| d.front.get("project_file").and_then(|v| v.as_str()).map(String::from))
        .filter(|s| !s.is_empty() && !s.starts_with('/') && !s.contains("..") && !s.contains('\\'))
        .unwrap_or_else(|| DEFAULT_FILE.to_string());
    repo.join(rel)
}

/// sha256 of the file's bytes, hex.
pub fn hash(bytes: &[u8]) -> String {
    crate::vault::hex(&crate::hash::sha256(bytes))
}

/// The database connection names of a project (Forge writes those values itself on `connect`): name -> kind.
fn databases(e: &Engine, p: &Project) -> Map<String, Value> {
    let res = e.store.resources(Some(&p.id));
    let mut m = Map::new();
    for x in e.store.edges(Some(&p.id)) {
        if let Some(r) = res.iter().find(|r| r.id == x.resource_id) {
            m.insert(x.env_name.clone(), json!(r.kind));
        }
    }
    m
}

/// Base branches: the worktrees package's (project config, else global), else `{dev: <current default branch>}`.
fn base_branches(e: &Engine, p: &Project) -> Map<String, Value> {
    let repo = Path::new(&p.path);
    for path in [config::project_path(repo, "worktrees"), config::global_path(e, "worktrees")] {
        if let Some(m) = config::read(&path).ok().flatten().and_then(|d| d.front.get("base_branches").and_then(|v| v.as_object().cloned()))
            && !m.is_empty()
        {
            return m;
        }
    }
    let mut m = Map::new();
    if let Some(b) = default_branch(repo) {
        m.insert("dev".into(), json!(b));
    }
    m
}

/// origin's default branch, else the branch checked out.
pub fn default_branch(repo: &Path) -> Option<String> {
    if !repo.join(".git").exists() {
        return None;
    }
    let out = |args: &[&str]| crate::ext::git::git(repo, args, 10).ok().filter(|o| o.ok()).map(|o| o.out.trim().to_string()).filter(|s| !s.is_empty());
    out(&["symbolic-ref", "--short", "refs/remotes/origin/HEAD"]).map(|s| s.trim_start_matches("origin/").to_string()).or_else(|| out(&["rev-parse", "--abbrev-ref", "HEAD"]).filter(|s| s != "HEAD"))
}

/// What the file says for this project now (built from Forge's own state).
pub fn build(e: &Engine, p: &Project) -> Map<String, Value> {
    let mut services = Map::new();
    for s in e.store.services(Some(&p.id)) {
        let mut m = Map::new();
        m.insert("command".into(), json!(s.command));
        m.insert("cwd".into(), json!(s.cwd));
        if let Some(port) = s.port {
            m.insert("port".into(), json!(port));
        }
        m.insert("kind".into(), json!(s.kind));
        if s.internal_only {
            m.insert("internal".into(), json!(true));
        }
        services.insert(s.name.clone(), Value::Object(m));
    }
    let dbs = databases(e, p);
    let owner = e.vault_owner(&p.id);
    let mut env = Map::new();
    for slug in e.vault.envs(&owner) {
        let names: Vec<String> = e.vault.names(&owner, &slug).unwrap_or_default().into_iter().map(|n| n.name).filter(|n| !dbs.contains_key(n)).collect();
        if !names.is_empty() {
            env.insert(slug, json!(names));
        }
    }
    let mut m = Map::new();
    m.insert("version".into(), json!(1));
    m.insert("name".into(), json!(p.name));
    m.insert("services".into(), Value::Object(services));
    m.insert("databases".into(), Value::Object(dbs));
    m.insert("env".into(), Value::Object(env));
    m.insert("base_branches".into(), Value::Object(base_branches(e, p)));
    if Path::new(&p.path).join(".forge/pipeline.yml").exists() {
        m.insert("pipeline".into(), json!(".forge/pipeline.yml"));
    }
    m
}

/// The file's text: a header comment, top-level keys in a fixed order, maps of maps and lists one entry per line.
pub fn render(m: &Map<String, Value>) -> String {
    let mut out = String::from(HEADER);
    let mut keys: Vec<&String> = ORDER.iter().filter_map(|k| m.get_key_value(*k).map(|x| x.0)).collect();
    let mut rest: Vec<&String> = m.keys().filter(|k| !ORDER.contains(&k.as_str())).collect();
    rest.sort();
    keys.extend(rest);
    for k in keys {
        match &m[k.as_str()] {
            Value::Object(inner) if !inner.is_empty() && inner.values().any(|v| v.is_object() || v.is_array()) => {
                out.push_str(&format!("{k}:\n"));
                for (ik, iv) in inner {
                    out.push_str(&format!("  {}: {}\n", frontmatter::inline(&json!(ik)), frontmatter::inline(iv)));
                }
            }
            v => out.push_str(&format!("{k}: {}\n", frontmatter::inline(v))),
        }
    }
    out
}

/// Reads a project file's text.
pub fn parse(text: &str) -> Result<Map<String, Value>, String> {
    let m = frontmatter::parse(text)?;
    if m.get("version").and_then(|v| v.as_i64()).unwrap_or(1) != 1 {
        return Err("this project file is from a newer Forge (version is not 1)".into());
    }
    for k in ["services", "databases", "env", "base_branches"] {
        if let Some(v) = m.get(k)
            && !v.is_null()
            && !v.is_object()
        {
            return Err(format!("`{k}` must be a map"));
        }
    }
    if let Some(env) = m.get("env").and_then(|v| v.as_object()) {
        for (slug, names) in env {
            for n in names.as_array().ok_or_else(|| format!("env.{slug} must be a list of names"))? {
                if !n.as_str().is_some_and(config::vault_name) {
                    return Err(format!("env.{slug}: {n} is not an env var name (names only, never values)"));
                }
            }
        }
    }
    Ok(m)
}

/// Refuses a file that would carry something that looks like a secret (a token in a command, a URL with a password).
pub fn check_no_values(m: &Map<String, Value>) -> Result<(), String> {
    fn walk(path: &str, v: &Value, bad: &mut Vec<String>) {
        match v {
            Value::String(s) if config::looks_secret(path.rsplit('.').next().unwrap_or(path), s) => bad.push(path.to_string()),
            Value::Array(a) => a.iter().for_each(|x| walk(path, x, bad)),
            Value::Object(o) => o.iter().for_each(|(k, x)| walk(&format!("{path}.{k}"), x, bad)),
            _ => {}
        }
    }
    let mut bad = vec![];
    for (k, v) in m {
        walk(k, v, &mut bad);
    }
    if bad.is_empty() { Ok(()) } else { Err(format!("not written: {} look like secret values (the file is committed; keep values in the vault)", bad.join(", "))) }
}

/// A project file read: its keys, or what is wrong with it.
pub type Parsed = Result<Map<String, Value>, String>;

/// The file on disk: parsed, its hash, problems.
pub fn read(e: &Engine, p: &Project) -> Option<(Parsed, String)> {
    let bytes = std::fs::read(path(e, Path::new(&p.path))).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some((parse(&text), hash(&bytes)))
}

/// Writes the file from Forge's state; the hash is recorded as applied (the owner's own file asks nothing).
pub fn write(e: &Engine, p: &Project) -> Result<Value, String> {
    let m = build(e, p);
    check_no_values(&m)?;
    let text = render(&m);
    let file = path(e, Path::new(&p.path));
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d).map_err(|x| format!("{}: {x}", d.display()))?;
    }
    let tmp = file.with_extension("yml.tmp");
    std::fs::write(&tmp, &text).map_err(|x| format!("{}: {x}", tmp.display()))?;
    std::fs::rename(&tmp, &file).map_err(|x| format!("{}: {x}", file.display()))?;
    let h = hash(text.as_bytes());
    record_applied(e, &p.id, &h);
    e.store.add_event("team.project-file", Some(&p.id), Some(&file.to_string_lossy()), "Project file written");
    e.bump();
    Ok(json!({"path": file, "hash": h, "file": m}))
}

pub fn record_applied(e: &Engine, project: &str, h: &str) {
    let _ = e.store.with(|c| c.execute("INSERT OR REPLACE INTO team_imports(project_id, hash, applied_at) VALUES(?, ?, ?)", rusqlite::params![project, h, crate::store::now()]));
}

pub fn applied_hash(e: &Engine, project: &str) -> Option<String> {
    e.store.with(|c| c.query_row("SELECT hash FROM team_imports WHERE project_id=?", [project], |r| r.get::<_, String>(0))).ok()
}

/// The file's env names the vault does not have: env slug -> names.
pub fn missing(e: &Engine, p: &Project, file: &Map<String, Value>) -> Map<String, Value> {
    let owner = e.vault_owner(&p.id);
    let mut out = Map::new();
    for (slug, names) in file.get("env").and_then(|v| v.as_object()).into_iter().flatten() {
        let have: Vec<String> = e.vault.names(&owner, slug).unwrap_or_default().into_iter().map(|n| n.name).collect();
        let miss: Vec<&str> = names.as_array().into_iter().flatten().filter_map(|n| n.as_str()).filter(|n| !have.iter().any(|h| h == n)).collect();
        if !miss.is_empty() {
            out.insert(slug.clone(), json!(miss));
        }
    }
    out
}

/// Status for the window and `team_project_file`: the file on disk vs what Forge would write now.
pub fn status(e: &Engine, p: &Project) -> Value {
    let fresh = build(e, p);
    let file = path(e, Path::new(&p.path));
    match read(e, p) {
        None => json!({"path": file, "exists": false, "upToDate": false, "fresh": fresh}),
        Some((Err(x), h)) => json!({"path": file, "exists": true, "hash": h, "problem": x, "upToDate": false, "fresh": fresh}),
        Some((Ok(m), h)) => {
            let up = m == fresh;
            json!({"path": file, "exists": true, "hash": h, "file": m, "upToDate": up, "fresh": fresh, "missing": missing(e, p, &m), "applied": applied_hash(e, &p.id).as_deref() == Some(h.as_str())})
        }
    }
}

/// Reads the project file and acts on it: adds services Forge does not have (as an agent would, so each command is
/// approved at its first start), asks for the keys missing in the environment the project runs in (`ask`), and
/// records the file's hash. Never reads or writes a value.
pub fn apply(e: &Engine, p: &Project, ask: bool) -> Result<Value, String> {
    let (m, h) = match read(e, p) {
        None => return Err(format!("{} has no project file", p.name)),
        Some((r, h)) => (r?, h),
    };
    let have: Vec<String> = e.store.services(Some(&p.id)).into_iter().map(|s| s.name).collect();
    let mut added = vec![];
    let mut problems = vec![];
    for (name, s) in m.get("services").and_then(|v| v.as_object()).into_iter().flatten() {
        if have.iter().any(|x| x == &crate::store::slug(name)) {
            continue;
        }
        let Some(cmd) = s.get("command").and_then(|v| v.as_str()).filter(|c| !c.trim().is_empty()) else { continue };
        let cwd = Path::new(&p.path).join(s.get("cwd").and_then(|v| v.as_str()).unwrap_or("."));
        let port = s.get("port").and_then(|v| v.as_u64()).and_then(|x| u16::try_from(x).ok());
        // As an agent: the command is marked unapproved and asks the person at its first start.
        match crate::authority::with_caller(crate::authority::Caller::agent(), || e.add_service(&p.id, name, cmd, &cwd.to_string_lossy(), port)) {
            Ok(s) => added.push(s.name),
            Err(x) => problems.push(format!("{name}: {x}")),
        }
    }
    let miss = missing(e, p, &m);
    let mut asked = vec![];
    if ask && let Some(names) = miss.get(&p.run_env).and_then(|v| v.as_array()) {
        for n in names.iter().filter_map(|n| n.as_str()) {
            e.ask_secret(&p.id, n, Some("Listed in the project file: a teammate has this key. Ask them, or have them share it with Forge's key sharing."));
            asked.push(n.to_string());
        }
    }
    record_applied(e, &p.id, &h);
    if !added.is_empty() || !asked.is_empty() {
        e.store.add_event("team.applied", Some(&p.id), None, &format!("Project file read: {} service(s) added, {} key(s) asked for", added.len(), asked.len()));
    }
    e.bump();
    Ok(json!({"hash": h, "servicesAdded": added, "missing": miss, "asked": asked, "problems": problems}))
}

/// The background job's round: every project whose project file changed since it was last applied.
pub fn sweep(e: &Engine) -> usize {
    let mut n = 0;
    for p in e.store.projects() {
        let Some((Ok(_), h)) = read(e, &p) else { continue };
        if applied_hash(e, &p.id).as_deref() == Some(h.as_str()) {
            continue;
        }
        if apply(e, &p, true).is_ok() {
            n += 1;
        }
    }
    n
}
