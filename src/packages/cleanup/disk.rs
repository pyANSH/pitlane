//! A project's disk (its dev container image, dependencies volumes, containers, databases, worktrees, logs and
//! dependency folders on the host), log retention, and archiving a project.

use super::list::{self, Item, Known, Risk};
use super::parse;
use crate::containers::Cli;
use crate::engine::Engine;
use crate::store::Project;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The folder a project's logs are kept in under `<data>/logs` (the log store's own naming).
pub fn log_folder(project: &str) -> String {
    project.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect()
}

pub fn logs_dir(e: &Engine) -> PathBuf {
    e.data.join("logs")
}

// the disk view ------------------------------------------------------------------------------------------------------------

/// One row of the disk view: what, how big (None: unknown), and the cleanup item that frees it when there is one.
fn row(what: &str, name: &str, bytes: Option<u64>, note: &str, item: Option<&str>) -> Value {
    json!({"what": what, "name": name, "bytes": bytes, "note": note, "item": item})
}

/// Everything of `p` that takes disk, from Docker's report (`df`, when it answered) and the folders.
pub fn view(e: &Engine, cli: &dyn Cli, p: &Project, k: &Known) -> Value {
    let dc = crate::ext::devtools::devcontainer::dc_name(&p.id);
    let mut rows = vec![];
    let mut errors = vec![];
    let df = cli.docker(&["system", "df", "-v", "--format", "{{json .}}"], list::DF).and_then(|o| parse::df(&o));
    let items: Vec<Item> = match &df {
        Ok(df) => list::docker_items(df, k).into_iter().filter(|i| i.project.as_deref() == Some(p.id.as_str())).collect(),
        Err(x) => {
            errors.push(format!("Docker: {}", x.lines().next().unwrap_or("no answer")));
            vec![]
        }
    };
    let item_for = |id: String| items.iter().any(|i| i.id == id).then_some(id);
    if let Ok(df) = &df {
        for i in df.images.iter().filter(|i| i.repo == dc) {
            let used = i.containers.is_some_and(|n| n > 0);
            rows.push(row("image", &format!("{}:{}", i.repo, i.tag), i.size, if used { "its dev container's image" } else { "an older build, unused" }, item_for(format!("image:{}", i.id)).as_deref()));
        }
        for c in df.containers.iter().filter(|c| c.name == dc || c.name.starts_with(&format!("{dc}-")) || c.name.starts_with(&format!("{dc}_")) || parse::label(&c.labels, "forge.project") == Some(p.id.as_str())) {
            rows.push(row("container", &c.name, c.size, &c.state, item_for(format!("container:{}", c.id)).as_deref()));
        }
        for v in df.volumes.iter().filter(|v| v.name.starts_with(&format!("{dc}_")) || parse::label(&v.labels, "com.docker.compose.project") == Some(dc.as_str())) {
            let note = if list::holds_data(&v.name) { "may hold a database" } else { "dependencies" };
            rows.push(row("volume", &v.name, v.size, note, item_for(format!("volume:{}", v.name)).as_deref()));
        }
    }
    // Its databases in Forge's shared containers (measured while those run).
    let running = cli.docker(&["ps", "--format", "{{.Names}}"], Duration::from_secs(15)).unwrap_or_default();
    let mut kinds: Vec<String> = e.store.resources(Some(&p.id)).into_iter().map(|r| r.kind).collect();
    kinds.sort();
    kinds.dedup();
    for kind in kinds {
        let Ok((_, key)) = crate::containers::key(&kind) else { continue };
        if !crate::ext::dbguard::measure::measured(&key) {
            continue;
        }
        if !running.lines().any(|l| l.trim() == crate::containers::name_of(&key)) {
            rows.push(row("database", &key, None, "its container is stopped: measured while it runs", None));
            continue;
        }
        match crate::ext::dbguard::measure::databases(cli, &key, &[(p.id.clone(), p.name.clone())]) {
            Ok(dbs) => {
                for d in dbs.into_iter().filter(|d| d.project.as_deref() == Some(p.name.as_str())) {
                    rows.push(row("database", &format!("{key}/{}", d.name), Some(d.bytes), "kept by checkpoints; never removed here", None));
                }
            }
            Err(x) => errors.push(format!("{key}: {}", x.lines().next().unwrap_or(""))),
        }
    }
    // Worktrees (Forge's copies on other branches).
    for i in crate::instances::children(e, &p.id) {
        if let Some(c) = e.store.project(&i.id) {
            let (n, whole) = list::dir_size(Path::new(&c.path), Duration::from_secs(3));
            rows.push(row("worktree", &i.branch.clone().unwrap_or_else(|| c.name.clone()), Some(n), if whole { &c.path } else { "measuring took too long: at least this" }, None));
        }
    }
    let ld = logs_dir(e).join(log_folder(&p.id));
    if ld.is_dir() {
        rows.push(row("logs", "logs", Some(list::dir_size(&ld, Duration::from_secs(2)).0), &format!("kept {} days", retention(e, Some(p)).0), None));
    }
    for it in list::host_items(&Known { running: Default::default(), ..k.clone() }, Some(&p.id)) {
        let item = (!k.running.contains(&p.id)).then_some(it.id.as_str());
        rows.push(row("deps", &it.name, it.bytes, "dependencies on this computer", item));
    }
    let total: u64 = rows.iter().filter_map(|r| r["bytes"].as_u64()).sum();
    json!({"project": p.id, "rows": rows, "total": total, "errors": errors, "items": items.iter().chain(list::host_items(k, Some(&p.id)).iter()).cloned().collect::<Vec<_>>(), "archived": archived(e, &p.id)})
}

// log retention ------------------------------------------------------------------------------------------------------------

/// (days, megabytes) of logs kept for a project: its `.forge/cleanup.md`, else the global config.
pub fn retention(e: &Engine, p: Option<&Project>) -> (i64, i64) {
    use crate::packages::config;
    let g = config::read(&config::global_path(e, super::NAME)).ok().flatten().map(|d| d.front).unwrap_or_default();
    let pr = p.and_then(|p| config::read(&config::project_path(Path::new(&p.path), super::NAME)).ok().flatten()).map(|d| d.front).unwrap_or_default();
    let get = |k: &str, d: i64| pr.get(k).or(g.get(k)).and_then(|v| v.as_i64()).unwrap_or(d);
    (get("log_retention_days", 14).max(1), get("log_max_mb", 500).max(1))
}

/// Applies retention to one project's log folder: day files older than `days` go, then the oldest until the folder is
/// under `max_mb`. Today's files stay (they are open). Returns (files removed, bytes freed).
pub fn trim_logs(dir: &Path, days: i64, max_mb: i64, today: u64) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(dir) else { return (0, 0) };
    // `<service>.<day>.log`
    let mut files: Vec<(u64, PathBuf, u64)> = rd
        .flatten()
        .filter_map(|f| {
            let n = f.file_name().to_string_lossy().into_owned();
            let day: u64 = n.strip_suffix(".log")?.rsplit('.').next()?.parse().ok()?;
            let len = f.metadata().ok()?.len();
            Some((day, f.path(), len))
        })
        .collect();
    files.sort();
    let (mut n, mut freed) = (0, 0);
    let cutoff = today.saturating_sub(days.max(1) as u64);
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    let max = (max_mb.max(1) as u64) * 1024 * 1024;
    for (day, path, len) in &files {
        if *day >= today {
            continue;
        }
        if (*day < cutoff || total > max) && std::fs::remove_file(path).is_ok() {
            n += 1;
            freed += len;
            total -= len;
        }
    }
    (n, freed)
}

/// Retention for every project's logs (and folders of removed projects, by the global setting).
pub fn apply_retention(e: &Engine) -> (usize, u64) {
    let today = crate::logs::now_ms() / 86_400_000;
    let projects = e.store.projects();
    let Ok(rd) = std::fs::read_dir(logs_dir(e)) else { return (0, 0) };
    let (mut n, mut freed) = (0, 0);
    for f in rd.flatten().filter(|f| f.path().is_dir()) {
        let name = f.file_name().to_string_lossy().into_owned();
        let p = projects.iter().find(|p| log_folder(&p.id) == name);
        let (days, mb) = retention(e, p);
        let (a, b) = trim_logs(&f.path(), days, mb, today);
        n += a;
        freed += b;
    }
    (n, freed)
}

// archive ------------------------------------------------------------------------------------------------------------------

pub fn archived(e: &Engine, pid: &str) -> Value {
    e.store
        .with(|c| c.query_row("SELECT at, checkpoint, freed FROM cleanup_archives WHERE project_id=?", [pid], |r| Ok(json!({"at": r.get::<_, i64>(0)?, "checkpoint": r.get::<_, Option<String>>(1)?, "freed": r.get::<_, i64>(2)?}))))
        .unwrap_or(Value::Null)
}

/// Archive: stop it, a checkpoint, then remove its containers, dev container images, dependencies volumes and
/// dependency folders on the host. Its code, env values and databases stay (databases live in Forge's shared
/// containers; a volume that may hold one is kept unless the checkpoint was taken). Restore = start it again: Forge
/// builds what it needs.
pub fn archive(e: &Engine, cli: &dyn Cli, p: &Project, k: &Known) -> Result<Value, String> {
    if !archived(e, &p.id).is_null() {
        return Err(format!("{} is archived already.", p.name));
    }
    let _ = e.stop(&p.id, None);
    let checkpoint = super::checkpoint_before(e, Some(&p.id), "archive");
    let dc = crate::ext::devtools::devcontainer::dc_name(&p.id);
    let mut removed: Vec<Value> = vec![];
    let mut failed: Vec<Value> = vec![];
    let mut freed: u64 = 0;
    // Its containers (stopped first: an archived project runs nothing).
    let ps = cli.docker(&["ps", "-a", "--no-trunc", "--format", "{{.ID}}\t{{.Names}}\t{{.Labels}}"], Duration::from_secs(15)).unwrap_or_default();
    for l in ps.lines() {
        let f: Vec<&str> = l.splitn(3, '\t').collect();
        if f.len() < 3 || !parse::container_id_ok(f[0]) {
            continue;
        }
        let mine = f[1] == dc || f[1].starts_with(&format!("{dc}-")) || f[1].starts_with(&format!("{dc}_")) || parse::label(f[2], "forge.project") == Some(p.id.as_str()) || parse::label(f[2], "com.docker.compose.project") == Some(dc.as_str());
        if !mine {
            continue;
        }
        let _ = cli.docker(&["stop", "--", f[0]], Duration::from_secs(60));
        match cli.docker(&["rm", "--", f[0]], list::RM) {
            Ok(_) => removed.push(json!({"kind": "container", "name": f[1]})),
            Err(x) => failed.push(json!({"kind": "container", "name": f[1], "error": x.lines().last().unwrap_or("")})),
        }
    }
    // Then what the report says is its own and unused now.
    let df = cli.docker(&["system", "df", "-v", "--format", "{{json .}}"], list::DF).and_then(|o| parse::df(&o));
    if let Ok(df) = df {
        for it in list::docker_items(&df, k).into_iter().filter(|i| i.project.as_deref() == Some(p.id.as_str())) {
            if it.risk == Risk::Data && checkpoint.is_err() {
                failed.push(json!({"kind": it.kind, "name": it.name, "error": "kept: it may hold a database and no checkpoint was taken"}));
                continue;
            }
            match list::remove(cli, k, &it) {
                Ok(b) => {
                    freed += b.unwrap_or(0);
                    removed.push(json!({"kind": it.kind, "name": it.name, "bytes": b}));
                }
                Err(x) => failed.push(json!({"kind": it.kind, "name": it.name, "error": x})),
            }
        }
    }
    let k2 = Known { running: Default::default(), ..k.clone() };
    for it in list::host_items(&k2, Some(&p.id)) {
        match list::remove(cli, &k2, &it) {
            Ok(b) => {
                freed += b.unwrap_or(0);
                removed.push(json!({"kind": "deps", "name": it.name, "bytes": b}));
            }
            Err(x) => failed.push(json!({"kind": "deps", "name": it.name, "error": x})),
        }
    }
    let cp = checkpoint.as_ref().ok().cloned();
    e.store
        .with(|c| c.execute("INSERT OR REPLACE INTO cleanup_archives(project_id, at, checkpoint, removed, freed) VALUES(?, ?, ?, ?, ?)", rusqlite::params![p.id, crate::store::now(), cp, json!(removed).to_string(), freed as i64]))
        .map_err(|x| x.to_string())?;
    e.store.add_event("cleanup.archived", Some(&p.id), Some("cleanup"), &format!("{} archived: {} removed, {} freed", p.name, removed.len(), crate::disk::gb(freed)));
    e.bump();
    Ok(json!({"removed": removed, "failed": failed, "freed": freed, "checkpoint": cp, "checkpointError": checkpoint.err()}))
}

/// Restore: the archive mark goes and the project starts (Forge builds its container and dependencies again).
pub fn restore(e: &Engine, p: &Project, start: bool) -> Result<Value, String> {
    if archived(e, &p.id).is_null() {
        return Err(format!("{} isn't archived.", p.name));
    }
    e.store.with(|c| c.execute("DELETE FROM cleanup_archives WHERE project_id=?", [&p.id])).map_err(|x| x.to_string())?;
    e.store.add_event("cleanup.restored", Some(&p.id), Some("cleanup"), &format!("{} restored", p.name));
    e.bump();
    if start {
        let (e2, id) = (e.clone(), p.id.clone());
        std::thread::spawn(move || {
            let _ = e2.start(&id, None, None);
        });
    }
    Ok(json!({"restored": true, "starting": start}))
}
