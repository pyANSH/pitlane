//! What could go, and removing exactly that. Sources: Docker's disk report (stopped containers, images nothing uses,
//! volumes no container references, build cache), project folders (node_modules, .venv / venv, target left on the
//! host) and Forge's log folders of projects that are gone.
//!
//! Each item has a size (Docker's or measured; None when unknown, never guessed), the project it belongs to (when
//! known) and a risk: `none` (nothing lost), `rebuild` (made again on the next start or build), `data` (may hold a
//! database: removed only after a checkpoint, `checkpoint_before`). Removal is one narrow command per item
//! (`docker rm --`, `docker rmi --`, `docker volume rm --`, `docker builder prune -f`); never `-f` on rm/rmi/volume,
//! never `system prune`, so Docker itself refuses a container that runs, an image or volume in use.

use super::parse::{self, Df};
use crate::containers::Cli;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Risk {
    None,
    Rebuild,
    Data,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Item {
    /// `container:<id>`, `image:<id>`, `volume:<name>`, `build-cache`, `deps:<project>:<folder>`, `logs:<folder>`.
    pub id: String,
    /// container | image | volume | build-cache | deps | logs
    pub kind: &'static str,
    pub name: String,
    /// The Forge project it belongs to.
    pub project: Option<String>,
    pub bytes: Option<u64>,
    pub risk: Risk,
    pub why: String,
}

/// What Forge knows beside Docker: its projects (id, folder), which run now, the data folder (logs).
#[derive(Clone, Debug, Default)]
pub struct Known {
    pub projects: Vec<(String, PathBuf)>,
    pub running: HashSet<String>,
    pub logs_dir: Option<PathBuf>,
}

impl Known {
    /// The project a Forge dev container name (or a compose project / volume made from it) belongs to.
    fn project_of_dc(&self, name: &str) -> Option<String> {
        self.projects.iter().find(|(id, _)| {
            let dc = crate::ext::devtools::devcontainer::dc_name(id);
            name == dc || name.starts_with(&format!("{dc}_")) || name.starts_with(&format!("{dc}-")) || name.starts_with(&format!("{dc}:"))
        }).map(|x| x.0.clone())
    }
}

/// Words in a volume name that say it may hold a database's files.
const DATA_WORDS: &[&str] = &["postgres", "pgdata", "pg", "mysql", "mariadb", "mongo", "mongodb", "redis", "valkey", "db", "data", "database", "opensearch", "elasticsearch", "clickhouse", "minio", "s3", "kafka", "rabbitmq", "nats", "meili", "meilisearch", "sqlite"];

/// Forge's own database volumes (`forge-postgres`, `forge-postgres-16`), and any volume whose name says database.
pub fn holds_data(name: &str) -> bool {
    let forge_db = crate::containers::KINDS.iter().any(|k| {
        let n = crate::containers::name_of(k.kind);
        name == n || name.starts_with(&format!("{n}-"))
    });
    let l = name.to_ascii_lowercase();
    forge_db || l.split(['-', '_', '.']).any(|w| DATA_WORDS.contains(&w)) || ["postgres", "mysql", "mongo", "redis", "valkey"].iter().any(|w| l.contains(w))
}

fn forge_dc(name: &str) -> bool {
    name.starts_with("forge-dc-")
}

/// The items from Docker's report.
pub fn docker_items(df: &Df, k: &Known) -> Vec<Item> {
    let mut out = vec![];
    for c in &df.containers {
        if !c.stopped() || !parse::container_id_ok(&c.id) {
            continue;
        }
        // Forge's database containers come and go with use (the engine stops idle ones): not clutter.
        if c.forge() {
            continue;
        }
        let project = parse::label(&c.labels, "forge.project").map(String::from).or_else(|| k.project_of_dc(&c.name)).or_else(|| parse::label(&c.labels, "com.docker.compose.project").and_then(|p| k.project_of_dc(p)));
        out.push(Item {
            id: format!("container:{}", c.id),
            kind: "container",
            name: c.name.clone(),
            project,
            bytes: c.size,
            risk: Risk::None,
            why: format!("stopped ({}); its volumes stay", if c.status.is_empty() { c.state.clone() } else { c.status.clone() }),
        });
    }
    for i in &df.images {
        if i.containers != Some(0) || !parse::image_id_ok(&i.id) {
            continue;
        }
        let dangling = i.repo == "<none>" || i.repo.is_empty();
        if dangling {
            out.push(Item { id: format!("image:{}", i.id), kind: "image", name: format!("unnamed image {}", &i.id.trim_start_matches("sha256:")[..12]), project: None, bytes: i.size, risk: Risk::None, why: "no name and no container uses it (a leftover of a rebuild)".into() });
        } else if forge_dc(&i.repo) {
            let project = k.project_of_dc(&i.repo);
            let why = if project.is_some() { "an older build of the project's dev container: no container uses it" } else { "the dev container image of a project that is no longer in Forge" };
            out.push(Item { id: format!("image:{}", i.id), kind: "image", name: format!("{}:{}", i.repo, i.tag), project, bytes: i.size, risk: Risk::Rebuild, why: why.into() });
        }
    }
    for v in &df.volumes {
        if v.links != Some(0) || !parse::volume_ok(&v.name) {
            continue;
        }
        let compose = parse::label(&v.labels, "com.docker.compose.project").unwrap_or("");
        let project = k.project_of_dc(&v.name).or_else(|| (!compose.is_empty()).then(|| k.project_of_dc(compose)).flatten());
        let (risk, why) = if holds_data(&v.name) {
            (Risk::Data, "no container uses it, but it may hold a database: a checkpoint comes first".to_string())
        } else if forge_dc(&v.name) || forge_dc(compose) {
            (Risk::Rebuild, if project.is_some() { "a dependencies volume no container uses: made again on the next start".to_string() } else { "a dependencies volume of a project that is no longer in Forge".to_string() })
        } else if parse::anonymous_name(&v.name) {
            (Risk::Rebuild, "an unnamed volume no container uses (scratch space of a removed container)".to_string())
        } else {
            (Risk::Data, "a named volume no container uses: it may hold data, a checkpoint comes first".to_string())
        };
        out.push(Item { id: format!("volume:{}", v.name), kind: "volume", name: v.name.clone(), project, bytes: v.size, risk, why });
    }
    let unused: Vec<&parse::Cache> = df.cache.iter().filter(|c| !c.in_use).collect();
    if !unused.is_empty() {
        let bytes = unused.iter().map(|c| c.size).sum::<Option<u64>>();
        out.push(Item { id: "build-cache".into(), kind: "build-cache", name: "Docker build cache".into(), project: None, bytes, risk: Risk::Rebuild, why: format!("{} cached build steps nothing uses now: builds take longer once", unused.len()) });
    }
    out
}

// host folders -------------------------------------------------------------------------------------------------------------

/// Dependency folders left on the host: (folder, kind of folder) relative to the project, three folders deep.
pub fn host_deps(root: &Path) -> Vec<String> {
    fn walk(root: &Path, rel: &str, depth: usize, out: &mut Vec<String>) {
        let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| e.file_name());
        for f in ents {
            let name = f.file_name().to_string_lossy().into_owned();
            let Ok(m) = std::fs::symlink_metadata(f.path()) else { continue };
            if !m.is_dir() {
                continue;
            }
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if deps_folder(&dir, &name) {
                out.push(child);
            } else if depth < 3 && !matches!(name.as_str(), ".git" | "dist" | "build" | ".next" | "vendor") && !name.starts_with('.') {
                walk(root, &child, depth + 1, out);
            }
        }
    }
    let mut out = vec![];
    walk(root, "", 0, &mut out);
    out
}

/// `node_modules`; `.venv` / `venv` with a `pyvenv.cfg`; `target` next to a `Cargo.toml`.
pub fn deps_folder(parent: &Path, name: &str) -> bool {
    match name {
        "node_modules" => true,
        ".venv" | "venv" => parent.join(name).join("pyvenv.cfg").is_file(),
        "target" => parent.join("Cargo.toml").is_file(),
        _ => false,
    }
}

/// Bytes under a folder (links not followed). Second: false when it stopped early (`budget` or 400 000 entries).
pub fn dir_size(p: &Path, budget: Duration) -> (u64, bool) {
    let end = Instant::now() + budget;
    let mut stack = vec![p.to_path_buf()];
    let (mut total, mut n) = (0u64, 0usize);
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for f in rd.flatten() {
            n += 1;
            if n % 2048 == 0 && (Instant::now() > end || n > 400_000) {
                return (total, false);
            }
            let Ok(m) = std::fs::symlink_metadata(f.path()) else { continue };
            if m.is_dir() {
                stack.push(f.path());
            } else {
                total += m.len();
            }
        }
    }
    (total, true)
}

/// Sizes measured lately (a folder with 200 000 files takes seconds): kept 10 minutes.
fn sized(p: &Path) -> Option<u64> {
    static C: Mutex<Option<HashMap<PathBuf, (Instant, u64)>>> = Mutex::new(None);
    if let Some((at, n)) = C.lock().unwrap().get_or_insert_with(HashMap::new).get(p)
        && at.elapsed() < Duration::from_secs(600)
    {
        return Some(*n);
    }
    let (n, whole) = dir_size(p, Duration::from_secs(4));
    if whole {
        C.lock().unwrap().get_or_insert_with(HashMap::new).insert(p.to_path_buf(), (Instant::now(), n));
    }
    whole.then_some(n)
}

/// Dependency folders of projects that don't run now.
pub fn host_items(k: &Known, only: Option<&str>) -> Vec<Item> {
    let mut out = vec![];
    for (id, root) in &k.projects {
        if only.is_some_and(|o| o != id) || k.running.contains(id) {
            continue;
        }
        for rel in host_deps(root) {
            out.push(Item {
                id: format!("deps:{id}:{rel}"),
                kind: "deps",
                name: rel.clone(),
                project: Some(id.clone()),
                bytes: sized(&root.join(&rel)),
                risk: Risk::Rebuild,
                why: "dependencies on this computer: installed again on the next start".into(),
            });
        }
    }
    out
}

/// Log folders of projects that are no longer in Forge.
pub fn log_items(k: &Known) -> Vec<Item> {
    let Some(dir) = &k.logs_dir else { return vec![] };
    let Ok(rd) = std::fs::read_dir(dir) else { return vec![] };
    let known: HashSet<String> = k.projects.iter().map(|(id, _)| super::disk::log_folder(id)).collect();
    let mut out: Vec<Item> = rd
        .flatten()
        .filter(|f| f.path().is_dir())
        .map(|f| f.file_name().to_string_lossy().into_owned())
        .filter(|n| !known.contains(n))
        .map(|n| Item { id: format!("logs:{n}"), kind: "logs", name: format!("logs of {n}"), project: None, bytes: Some(dir_size(&dir.join(&n), Duration::from_secs(2)).0), risk: Risk::None, why: "its project is no longer in Forge".into() })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

// the list ---------------------------------------------------------------------------------------------------------------

pub const DF: Duration = Duration::from_secs(60);

/// Every item (or one project's), Docker's first. `errors`: what couldn't be looked at.
pub fn list(cli: &dyn Cli, k: &Known, only: Option<&str>) -> (Vec<Item>, Vec<String>) {
    let mut errors = vec![];
    let mut items = match cli.docker(&["system", "df", "-v", "--format", "{{json .}}"], DF).and_then(|o| parse::df(&o)) {
        Ok(df) => docker_items(&df, k),
        Err(x) => {
            errors.push(format!("Docker: {}", x.lines().next().unwrap_or("no answer")));
            vec![]
        }
    };
    if let Some(p) = only {
        items.retain(|i| i.project.as_deref() == Some(p));
    } else {
        items.extend(log_items(k));
    }
    items.extend(host_items(k, only));
    (items, errors)
}

pub fn totals(items: &[Item]) -> Value {
    let sum = |r: Option<Risk>| items.iter().filter(|i| r.is_none_or(|r| i.risk == r)).filter_map(|i| i.bytes).sum::<u64>();
    json!({"count": items.len(), "bytes": sum(None), "none": sum(Some(Risk::None)), "rebuild": sum(Some(Risk::Rebuild)), "data": sum(Some(Risk::Data))})
}

/// `ids` from the list (unknown ones dropped); none given: every item but `data` ones.
pub fn pick<'a>(items: &'a [Item], ids: Option<&[String]>) -> Vec<&'a Item> {
    match ids {
        Some(ids) => items.iter().filter(|i| ids.iter().any(|x| x == &i.id)).collect(),
        None => items.iter().filter(|i| i.risk != Risk::Data).collect(),
    }
}

// removal ------------------------------------------------------------------------------------------------------------------

pub const RM: Duration = Duration::from_secs(60);
pub const RMI: Duration = Duration::from_secs(120);
pub const PRUNE: Duration = Duration::from_secs(300);

/// Removes one item. Ok(bytes freed, when known).
pub fn remove(cli: &dyn Cli, k: &Known, it: &Item) -> Result<Option<u64>, String> {
    let gone_ok = |kind: &str, r: Result<String, String>| match r {
        Ok(_) => Ok(it.bytes),
        Err(x) if parse::gone(kind, &x) => Ok(Some(0)),
        Err(x) => Err(crate::containers::scrub(x.trim(), &[]).lines().last().unwrap_or("Docker refused").to_string()),
    };
    match it.kind {
        "container" => {
            let id = it.id.strip_prefix("container:").filter(|x| parse::container_id_ok(x)).ok_or("not a container id")?;
            gone_ok("container", cli.docker(&["rm", "--", id], RM))
        }
        "image" => {
            let id = it.id.strip_prefix("image:").filter(|x| parse::image_id_ok(x)).ok_or("not an image id")?;
            gone_ok("image", cli.docker(&["rmi", "--", id], RMI))
        }
        "volume" => {
            let name = it.id.strip_prefix("volume:").filter(|x| parse::volume_ok(x)).ok_or("not a volume name")?;
            gone_ok("volume", cli.docker(&["volume", "rm", "--", name], RM))
        }
        "build-cache" => cli.docker(&["builder", "prune", "-f"], PRUNE).map(|o| parse::reclaimed(&o).or(it.bytes)).map_err(|x| x.lines().last().unwrap_or("").to_string()),
        "deps" => {
            let rest = it.id.strip_prefix("deps:").ok_or("not a folder")?;
            let (pid, rel) = rest.split_once(':').ok_or("not a folder")?;
            let root = &k.projects.iter().find(|(id, _)| id == pid).ok_or("its project is not in Forge")?.1;
            if k.running.contains(pid) {
                return Err("the project runs: stop it first".into());
            }
            remove_deps_dir(root, rel).map(|_| it.bytes)
        }
        "logs" => {
            let n = it.id.strip_prefix("logs:").ok_or("not a log folder")?;
            let dir = k.logs_dir.as_ref().ok_or("no log folder")?;
            if n.is_empty() || n.contains(['/', '\\']) || n == "." || n == ".." || k.projects.iter().any(|(id, _)| super::disk::log_folder(id) == n) {
                return Err("not a log folder of a removed project".into());
            }
            std::fs::remove_dir_all(dir.join(n)).map(|_| it.bytes).map_err(|x| x.to_string())
        }
        _ => Err("unknown kind".into()),
    }
}

/// A dependency folder inside the project, never a link, never anything else.
pub fn remove_deps_dir(root: &Path, rel: &str) -> Result<(), String> {
    if rel.is_empty() || rel.split('/').any(|s| s.is_empty() || s == "." || s == "..") || rel.contains('\\') {
        return Err("not a folder inside the project".into());
    }
    let path = root.join(rel);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let parent = path.parent().ok_or("no parent")?;
    if !deps_folder(parent, &name) {
        return Err(format!("{rel} is not a dependencies folder"));
    }
    let meta = std::fs::symlink_metadata(&path).map_err(|x| x.to_string())?;
    if !meta.is_dir() {
        return Err(format!("{rel} is a link or a file, not a folder"));
    }
    let real = path.canonicalize().map_err(|x| x.to_string())?;
    let real_root = root.canonicalize().map_err(|x| x.to_string())?;
    if !real.starts_with(&real_root) || real == real_root {
        return Err(format!("{rel} is outside the project"));
    }
    std::fs::remove_dir_all(&real).map_err(|x| x.to_string())
}

/// Takes a checkpoint for a project (None: not a project's) before `item` goes: its id.
pub type Checkpoint<'a> = &'a dyn Fn(Option<&str>, &Item) -> Result<String, String>;

/// Removes the picked items: `data` ones only after `checkpoint` answered Ok for their project. Returns what was
/// removed, skipped and failed, and the bytes freed.
pub fn run(cli: &dyn Cli, k: &Known, items: &[&Item], checkpoint: Checkpoint) -> Value {
    let (mut removed, mut skipped, mut failed) = (vec![], vec![], vec![]);
    let mut freed = 0u64;
    let mut checkpoints: BTreeMap<String, String> = BTreeMap::new();
    for it in items {
        if it.risk == Risk::Data {
            let key = it.project.clone().unwrap_or_default();
            if !checkpoints.contains_key(&key) {
                match checkpoint(it.project.as_deref(), it) {
                    Ok(id) => {
                        checkpoints.insert(key.clone(), id);
                    }
                    Err(x) => {
                        skipped.push(json!({"id": it.id, "name": it.name, "why": x}));
                        continue;
                    }
                }
            }
        }
        match remove(cli, k, it) {
            Ok(b) => {
                freed += b.unwrap_or(0);
                removed.push(json!({"id": it.id, "name": it.name, "bytes": b}));
            }
            Err(x) => failed.push(json!({"id": it.id, "name": it.name, "error": x})),
        }
    }
    json!({"removed": removed, "skipped": skipped, "failed": failed, "freed": freed, "checkpoints": checkpoints})
}
