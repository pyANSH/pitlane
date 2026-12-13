//! Rows of `deploy_targets` and `deploys` (v2 migration 0017, plus `registry`, `arch` and `port`). No secret in
//! either table: SSH uses this computer's own keys (a key's file name at most), env values go from the vault straight
//! to the target.

use super::plan::TargetInput;
use crate::engine::Engine;
use rusqlite::{OptionalExtension, Row, params};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub host: Option<String>,
    pub ssh_user: String,
    pub ssh_port: u16,
    pub ssh_key: Option<String>,
    pub domain: Option<String>,
    pub http_port: u16,
    pub url: Option<String>,
    pub registry: Option<String>,
    pub arch: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Deploy {
    pub id: String,
    pub project_id: String,
    pub service: String,
    pub target_id: Option<String>,
    pub target_name: String,
    pub kind: String,
    pub status: String,
    pub step: String,
    pub image: Option<String>,
    pub version: Option<String>,
    pub sha: Option<String>,
    pub url: Option<String>,
    pub port: Option<u16>,
    pub who: String,
    pub error: Option<String>,
    pub rollback_of: Option<String>,
    /// [{name, bytes}]
    pub artefacts: Value,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    pub duration_ms: Option<i64>,
}

const TCOLS: &str = "id,name,kind,host,ssh_user,ssh_port,ssh_key,domain,http_port,url,registry,arch,created_at";

fn target_row(r: &Row) -> rusqlite::Result<Target> {
    Ok(Target {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        host: r.get(3)?,
        ssh_user: r.get(4)?,
        ssh_port: r.get(5)?,
        ssh_key: r.get(6)?,
        domain: r.get(7)?,
        http_port: r.get(8)?,
        url: r.get(9)?,
        registry: r.get(10)?,
        arch: r.get(11)?,
        created_at: r.get(12)?,
    })
}

const DCOLS: &str = "id,project_id,service,target_id,target_name,kind,status,step,image,version,sha,url,port,who,error,rollback_of,artefacts,started_at,finished_at";

fn deploy_row(r: &Row) -> rusqlite::Result<Deploy> {
    let started: i64 = r.get(17)?;
    let finished: Option<i64> = r.get(18)?;
    Ok(Deploy {
        id: r.get(0)?,
        project_id: r.get(1)?,
        service: r.get(2)?,
        target_id: r.get(3)?,
        target_name: r.get(4)?,
        kind: r.get(5)?,
        status: r.get(6)?,
        step: r.get(7)?,
        image: r.get(8)?,
        version: r.get(9)?,
        sha: r.get(10)?,
        url: r.get(11)?,
        port: r.get(12)?,
        who: r.get(13)?,
        error: r.get(14)?,
        rollback_of: r.get(15)?,
        artefacts: serde_json::from_str(&r.get::<_, String>(16)?).unwrap_or(Value::Array(vec![])),
        started_at: started,
        finished_at: finished,
        duration_ms: finished.map(|f| f - started),
    })
}

pub fn new_id(prefix: &str) -> String {
    format!("{prefix}-{:x}{}", crate::logs::now_ms(), crate::vault::hex(&crate::vault::random_bytes::<3>()))
}

// targets ---------------------------------------------------------------------------------------------------------

pub fn targets(e: &Engine) -> Vec<Target> {
    e.store
        .with(|c| {
            let mut st = c.prepare(&format!("SELECT {TCOLS} FROM deploy_targets ORDER BY created_at, id"))?;
            st.query_map([], target_row)?.collect()
        })
        .unwrap_or_default()
}

pub fn target(e: &Engine, id: &str) -> Option<Target> {
    e.store.with(|c| c.query_row(&format!("SELECT {TCOLS} FROM deploy_targets WHERE id=?"), [id], target_row).optional()).ok().flatten()
}

/// By id or name (the MCP tool takes either).
pub fn find_target(e: &Engine, id_or_name: &str) -> Option<Target> {
    let all = targets(e);
    let n = id_or_name.trim().to_lowercase();
    all.iter().find(|t| t.id == id_or_name).or_else(|| all.iter().find(|t| t.name.to_lowercase() == n)).cloned()
}

pub fn add_target(e: &Engine, t: &TargetInput) -> Result<Target, String> {
    let base = Some(crate::store::slug(&t.name)).filter(|s| !s.is_empty()).unwrap_or_else(|| "target".into());
    let mut id = base.clone();
    let mut n = 2;
    while target(e, &id).is_some() {
        id = format!("{base}-{n}");
        n += 1;
    }
    e.store.with(|c| {
        c.execute(
            &format!("INSERT INTO deploy_targets({TCOLS}) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?)"),
            params![id, t.name, t.kind, t.host, t.ssh_user, t.ssh_port, t.ssh_key, t.domain, t.http_port, t.url, t.registry, t.arch, crate::store::now()],
        )
    })?;
    target(e, &id).ok_or_else(|| "the target was not saved".into())
}

pub fn remove_target(e: &Engine, id: &str) -> Result<bool, String> {
    e.store.with(|c| c.execute("DELETE FROM deploy_targets WHERE id=?", [id])).map(|n| n > 0)
}

// deploys ---------------------------------------------------------------------------------------------------------

pub fn list(e: &Engine, project: &str, limit: usize) -> Vec<Deploy> {
    e.store
        .with(|c| {
            let mut st = c.prepare(&format!("SELECT {DCOLS} FROM deploys WHERE project_id=? ORDER BY started_at DESC, rowid DESC LIMIT ?"))?;
            st.query_map(params![project, limit as i64], deploy_row)?.collect()
        })
        .unwrap_or_default()
}

pub fn get(e: &Engine, id: &str) -> Option<Deploy> {
    e.store.with(|c| c.query_row(&format!("SELECT {DCOLS} FROM deploys WHERE id=?"), [id], deploy_row).optional()).ok().flatten()
}

pub struct NewDeploy<'a> {
    pub id: &'a str,
    pub project: &'a str,
    pub service: &'a str,
    pub target: &'a Target,
    pub step: &'a str,
    pub who: &'a str,
    /// A rollback: the deploy it goes back to (its image, version, sha, url and port are copied).
    pub rollback_of: Option<&'a Deploy>,
}

pub fn insert(e: &Engine, d: &NewDeploy) -> Result<Deploy, String> {
    let r = d.rollback_of;
    e.store.with(|c| {
        c.execute(
            "INSERT INTO deploys(id,project_id,service,target_id,target_name,kind,status,step,who,image,version,sha,url,port,rollback_of,started_at)
             VALUES(?,?,?,?,?,?,'running',?,?,?,?,?,?,?,?,?)",
            params![
                d.id,
                d.project,
                d.service,
                d.target.id,
                d.target.name,
                d.target.kind,
                d.step,
                d.who,
                r.and_then(|x| x.image.clone()),
                r.and_then(|x| x.version.clone()),
                r.and_then(|x| x.sha.clone()),
                r.and_then(|x| x.url.clone()),
                r.and_then(|x| x.port),
                r.map(|x| x.id.clone()),
                crate::store::now()
            ],
        )
    })?;
    get(e, d.id).ok_or_else(|| "the deploy was not saved".into())
}

pub fn set_step(e: &Engine, id: &str, step: &str) {
    let _ = e.store.with(|c| c.execute("UPDATE deploys SET step=? WHERE id=?", params![step, id]));
    e.bump();
}

pub fn set_build(e: &Engine, id: &str, image: Option<&str>, version: &str, sha: Option<&str>, url: Option<&str>, port: Option<u16>) {
    let _ = e.store.with(|c| c.execute("UPDATE deploys SET image=?, version=?, sha=?, url=?, port=? WHERE id=?", params![image, version, sha, url, port, id]));
    e.bump();
}

pub fn set_artefacts(e: &Engine, id: &str, a: &Value) {
    let _ = e.store.with(|c| c.execute("UPDATE deploys SET artefacts=? WHERE id=?", params![a.to_string(), id]));
    e.bump();
}

/// Ends a running deploy; false when it had already ended.
pub fn finish(e: &Engine, id: &str, status: &str, error: Option<&str>) -> bool {
    let n = e
        .store
        .with(|c| c.execute("UPDATE deploys SET status=?, step='done', error=?, finished_at=? WHERE id=? AND status='running'", params![status, error, crate::store::now(), id]))
        .unwrap_or(0);
    e.bump();
    n > 0
}

/// A deploy left `running` by a Forge that stopped mid-way is failed: nothing runs it any more.
pub fn recover(e: &Engine) -> usize {
    e.store
        .with(|c| {
            c.execute(
                "UPDATE deploys SET status='failed', step='done', finished_at=?, error=COALESCE(error, 'Forge stopped during the deploy') WHERE status='running'",
                [crate::store::now()],
            )
        })
        .unwrap_or(0)
}

/// The last healthy deploy of this service on this target with another version: what a rollback goes back to.
pub fn healthy_before(e: &Engine, project: &str, service: &str, target: &str, except_version: Option<&str>) -> Option<Deploy> {
    e.store
        .with(|c| {
            c.query_row(
                &format!(
                    "SELECT {DCOLS} FROM deploys WHERE project_id=? AND service=? AND target_id=? AND status='healthy' AND version IS NOT NULL
                     AND (?4 IS NULL OR version <> ?4) ORDER BY started_at DESC, rowid DESC LIMIT 1"
                ),
                params![project, service, target, except_version],
                deploy_row,
            )
            .optional()
        })
        .ok()
        .flatten()
}

/// What serves now: the newest server deploy that ended healthy, or a Go back that worked (it carries the version it
/// put back). A deploy that rolled itself back is skipped: the healthy one before it is what serves.
pub fn current(list: &[Deploy]) -> Option<&Deploy> {
    list.iter().find(|d| d.kind != "artefact" && (d.status == "healthy" || (d.status == "rolled-back" && d.rollback_of.is_some())))
}

/// The prod URL: what serves now's.
pub fn prod_url(list: &[Deploy]) -> Option<String> {
    current(list).and_then(|d| d.url.clone())
}
