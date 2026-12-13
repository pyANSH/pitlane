//! The activity timeline (PLAN-v5 §11 "Agents under control"): per project, who (the person, an agent, automation)
//! did what and when, with the checkpoint that undoes it. Table `agent_activity` (this package's migration "1").
//!
//! Any package records with [`record`]; the project tab "Activity" and MCP `activity` read it back.

use crate::engine::Engine;
use serde_json::{Value, json};

/// Who did it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    /// The person, from the window or the CLI.
    Person,
    /// An agent, by name (`t3`, `claude-code`, or a thread / session id).
    Agent(String),
    /// Forge on its own (the automation package, a package's background job).
    Automation,
}

impl Actor {
    pub fn kind(&self) -> &'static str {
        match self {
            Actor::Person => "person",
            Actor::Agent(_) => "agent",
            Actor::Automation => "automation",
        }
    }
    pub fn name(&self) -> String {
        match self {
            Actor::Person => "You".into(),
            Actor::Agent(n) => n.clone(),
            Actor::Automation => "Automation".into(),
        }
    }
    /// The caller of the request this thread serves: the window is the person, anything else an agent.
    pub fn of_caller() -> Actor {
        if crate::authority::is_person() { Actor::Person } else { Actor::Agent("agent".into()) }
    }
}

/// One line on a project's timeline. `checkpoint`: what undoes it (a checkpoint id from the checkpoints package, or
/// `envmove:<op>` for an env file move, which Forge undoes itself). Returns the row id (0 when it could not write).
/// Text is scrubbed of anything that looks like a secret.
pub fn record(e: &Engine, project: Option<&str>, actor: Actor, what: &str, checkpoint: Option<&str>) -> i64 {
    record_with_link(e, project, actor, what, checkpoint, None)
}

/// [`record`] with a link (an agent thread, a job).
pub fn record_with_link(e: &Engine, project: Option<&str>, actor: Actor, what: &str, checkpoint: Option<&str>, link: Option<&str>) -> i64 {
    let what = crate::redact::scrub(what);
    let id = e
        .store
        .with(|c| {
            c.execute(
                "INSERT INTO agent_activity(project_id,at,actor_kind,actor,what,checkpoint,link) VALUES(?,?,?,?,?,?,?)",
                rusqlite::params![project, crate::store::now(), actor.kind(), actor.name(), what, checkpoint, link],
            )?;
            Ok(c.last_insert_rowid())
        })
        .unwrap_or(0);
    e.bump();
    id
}

/// A project's timeline, newest first (all projects with `None`).
pub fn list(e: &Engine, project: Option<&str>, limit: usize) -> Vec<Value> {
    e.store
        .with(|c| {
            let mut st = c.prepare(
                "SELECT id,project_id,at,actor_kind,actor,what,checkpoint,link,undone_at FROM agent_activity WHERE ?1 IS NULL OR project_id=?1 ORDER BY id DESC LIMIT ?2",
            )?;
            st.query_map(rusqlite::params![project, limit as i64], |r| {
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "projectId": r.get::<_, Option<String>>(1)?,
                    "at": r.get::<_, i64>(2)?,
                    "actorKind": r.get::<_, String>(3)?,
                    "actor": r.get::<_, String>(4)?,
                    "what": r.get::<_, String>(5)?,
                    "checkpoint": r.get::<_, Option<String>>(6)?,
                    "link": r.get::<_, Option<String>>(7)?,
                    "undoneAt": r.get::<_, Option<i64>>(8)?,
                }))
            })?
            .collect()
        })
        .unwrap_or_default()
}

/// Undoes a timeline entry through its checkpoint: an env file move with Forge's own undo, anything else with the
/// checkpoints hook ([`super::hooks`]). Records the undo itself.
pub fn undo(e: &Engine, id: i64) -> Result<Value, String> {
    type Row = (Option<String>, Option<String>, Option<i64>, String);
    let row: Option<Row> = e
        .store
        .with(|c| {
            use rusqlite::OptionalExtension;
            c.query_row("SELECT project_id,checkpoint,undone_at,what FROM agent_activity WHERE id=?", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).optional()
        })
        .map_err(|x| x.to_string())?;
    let Some((project, checkpoint, undone, what)) = row else { return Err(format!("no activity {id}")) };
    if undone.is_some() {
        return Err("Already undone.".into());
    }
    let Some(cp) = checkpoint else { return Err("This step has nothing to undo it with.".into()) };
    let r = match cp.strip_prefix("envmove:") {
        Some(op) => crate::ext::envplus::files::undo_move(e, op).map_err(|x| x.1)?,
        None => super::hooks::checkpoints().restore(e, project.as_deref(), &cp)?,
    };
    let _ = e.store.with(|c| c.execute("UPDATE agent_activity SET undone_at=? WHERE id=?", rusqlite::params![crate::store::now(), id]));
    record(e, project.as_deref(), Actor::of_caller(), &format!("Undid: {what}"), None);
    Ok(json!({"undone": id, "result": r}))
}
