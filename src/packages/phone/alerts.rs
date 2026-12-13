//! Incidents and alerts.
//!
//! An **incident** is one thing going wrong (a service crashed, a deploy failed, the disk is nearly full); it gets one
//! alert however many log lines or events it produces, and stays open until the condition clears. Incidents come from
//! the engine's events (read from a cursor) and from state checks each round:
//!
//! | kind | from | closes when |
//! | --- | --- | --- |
//! | `crash` | event `service.crashed` | the service is no longer crashed |
//! | `crash-loop` | 3 `service.crashed` of one service within 10 minutes, or core health's `health.crash-loop` | the service is no longer crashed |
//! | `health` | events `health.down` / `health.degraded` (core health checks) | `health.healthy` for it, or it runs |
//! | `deploy-failed` | event `deploy.failed` (deploy package) | after [`SHOWN_MS`] (one alert per deploy) |
//! | `secret-found` | events `security.secret*` (security package) | after [`SHOWN_MS`] |
//! | `disk-low` | free space of Forge's data drive under `disk_low_percent` | free space is back |
//! | `test` | `phone_test_alert` / Send a test alert | after [`SHOWN_MS`] |
//!
//! Delivery: open incidents of the kinds in `alerts` ride the health payload ([`super::data::health`]) that the Forge
//! Android app holds open over `/api/stream`; the app posts a notification for each one it has not seen yet. One-shot
//! incidents stay open for [`SHOWN_MS`] so a connected app sees them.

use super::Settings;
use crate::engine::Engine;
use crate::supervisor::State;
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};

pub const KINDS: &[&str] = &["crash", "crash-loop", "health", "deploy-failed", "disk-low", "secret-found"];
const CURSOR: &str = "phone.eventCursor";
/// How long a one-shot incident (a failed deploy, a secret found, a test) stays open: the app sees it on its stream.
pub const SHOWN_MS: i64 = 10 * 60_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Incident {
    pub id: i64,
    pub key: String,
    pub kind: String,
    pub project_id: Option<String>,
    pub title: String,
    pub body: String,
    pub opened_at: i64,
    pub closed_at: Option<i64>,
}

impl Incident {
    pub fn view(&self, e: &Engine) -> Value {
        json!({
            "id": self.id, "kind": self.kind, "project": self.project_id,
            "projectName": self.project_id.as_deref().and_then(|p| e.store.project(p)).map(|p| p.name),
            "service": self.key.split(':').nth(2), "title": self.title, "body": self.body,
            "openedAt": self.opened_at, "closedAt": self.closed_at,
        })
    }
}

const COLS: &str = "id, key, kind, project_id, title, body, opened_at, closed_at";

fn row(r: &rusqlite::Row) -> rusqlite::Result<Incident> {
    Ok(Incident { id: r.get(0)?, key: r.get(1)?, kind: r.get(2)?, project_id: r.get(3)?, title: r.get(4)?, body: r.get(5)?, opened_at: r.get(6)?, closed_at: r.get(7)? })
}

/// Incidents, newest first (`open_only`: those not closed).
pub fn list(e: &Engine, open_only: bool, limit: usize) -> Vec<Incident> {
    e.store
        .with(|c| {
            let mut st = c.prepare(&format!("SELECT {COLS} FROM phone_incidents WHERE (?1 = 0 OR closed_at IS NULL) ORDER BY id DESC LIMIT ?2"))?;
            st.query_map(params![open_only as i64, limit as i64], row)?.collect()
        })
        .unwrap_or_default()
}

fn open_by_key(e: &Engine, key: &str) -> Option<Incident> {
    e.store.with(|c| c.query_row(&format!("SELECT {COLS} FROM phone_incidents WHERE key=? AND closed_at IS NULL"), [key], row).optional()).ok().flatten()
}

/// Opens an incident unless one with this key is open (one alert per incident). `once`: an event that is over when it
/// happens (a failed deploy): a new incident each time, closed by [`close_shown`] after [`SHOWN_MS`]. Returns the new
/// incident's id.
pub fn open(e: &Engine, key: &str, kind: &str, project: Option<&str>, title: &str, body: &str, once: bool) -> Option<i64> {
    if !once && open_by_key(e, key).is_some() {
        return None;
    }
    let now = crate::store::now();
    let id = e
        .store
        .with(|c| {
            c.execute(
                "INSERT INTO phone_incidents(key, kind, project_id, title, body, opened_at) VALUES(?, ?, ?, ?, ?, ?)",
                params![key, kind, project, title, crate::logs::clip(body, 2000).to_string(), now],
            )?;
            // Bounded: the newest 2000.
            c.execute("DELETE FROM phone_incidents WHERE id < (SELECT MAX(id) - 2000 FROM phone_incidents)", [])?;
            Ok(c.last_insert_rowid())
        })
        .ok()?;
    e.bump();
    Some(id)
}

pub fn close(e: &Engine, key: &str) -> bool {
    let n = e.store.with(|c| c.execute("UPDATE phone_incidents SET closed_at=? WHERE key=? AND closed_at IS NULL", params![crate::store::now(), key])).unwrap_or(0);
    if n > 0 {
        e.bump();
    }
    n > 0
}

// one round -------------------------------------------------------------------------------------------------------------

/// The newest event id (where a fresh install starts reading: old events are history, not incidents).
pub fn start_cursor(e: &Engine) {
    if e.store.setting(CURSOR).is_none() {
        let max: i64 = e.store.with(|c| c.query_row("SELECT COALESCE(MAX(id), 0) FROM events", [], |r| r.get(0))).unwrap_or(0);
        let _ = e.store.set_setting(CURSOR, &json!(max));
    }
}

/// (id, at, kind, project, subject, summary) of an event.
type EventRow = (i64, i64, String, Option<String>, Option<String>, String);

/// Opens incidents from events after the cursor. Returns how many it opened.
pub fn read_events(e: &Engine) -> usize {
    start_cursor(e);
    let cursor = e.store.setting(CURSOR).and_then(|v| v.as_i64()).unwrap_or(0);
    let evs: Vec<EventRow> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT id, at, kind, project_id, subject, summary FROM events WHERE id > ? ORDER BY id LIMIT 500")?;
            st.query_map([cursor], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect()
        })
        .unwrap_or_default();
    let mut n = 0;
    let mut last = cursor;
    for (id, at, kind, project, subject, summary) in evs {
        last = id;
        let p = project.as_deref();
        let pname = p.and_then(|p| e.store.project(p)).map(|x| x.name).unwrap_or_else(|| "Forge".into());
        let sub = subject.clone().unwrap_or_default();
        let opened = match kind.as_str() {
            "service.crashed" => {
                let recent: i64 = e
                    .store
                    .with(|c| c.query_row("SELECT count(*) FROM events WHERE kind='service.crashed' AND project_id IS ? AND subject IS ? AND at > ?", params![p, subject, at - 10 * 60_000], |r| r.get(0)))
                    .unwrap_or(1);
                if recent >= 3 {
                    // A loop replaces the single crash: one alert for the loop.
                    close(e, &format!("crash:{}:{sub}", p.unwrap_or("")));
                    open(e, &format!("crash-loop:{}:{sub}", p.unwrap_or("")), "crash-loop", p, &format!("{pname}: {sub} keeps crashing"), &summary, false)
                } else if open_by_key(e, &format!("crash-loop:{}:{sub}", p.unwrap_or(""))).is_some() {
                    None
                } else {
                    open(e, &format!("crash:{}:{sub}", p.unwrap_or("")), "crash", p, &format!("{pname}: {sub} crashed"), &summary, false)
                }
            }
            "health.crash-loop" => {
                close(e, &format!("crash:{}:{sub}", p.unwrap_or("")));
                open(e, &format!("crash-loop:{}:{sub}", p.unwrap_or("")), "crash-loop", p, &format!("{pname}: {sub} keeps crashing"), &summary, false)
            }
            "health.failing" | "health.down" | "health.degraded" => open(e, &format!("health:{}:{sub}", p.unwrap_or("")), "health", p, &format!("{pname}: {sub} is not healthy"), &summary, false),
            "health.ok" | "health.healthy" => {
                close(e, &format!("health:{}:{sub}", p.unwrap_or("")));
                None
            }
            "deploy.failed" => open(e, &format!("deploy-failed:{sub}"), "deploy-failed", p, &format!("{pname}: deploy failed"), &summary, true),
            k if k.starts_with("security.secret") => open(e, &format!("secret-found:{}:{sub}", p.unwrap_or("")), "secret-found", p, &format!("{pname}: a secret was found"), &summary, true),
            _ => None,
        };
        n += opened.is_some() as usize;
    }
    if last != cursor {
        let _ = e.store.set_setting(CURSOR, &json!(last));
    }
    n
}

/// Closes crash / health incidents whose service is no longer crashed (running again, or stopped on purpose).
pub fn close_cleared(e: &Engine) -> usize {
    let mut n = 0;
    for i in list(e, true, 500) {
        if !matches!(i.kind.as_str(), "crash" | "crash-loop" | "health") {
            continue;
        }
        let mut parts = i.key.splitn(3, ':');
        let (_, p, s) = (parts.next(), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        let st = e.sup.status(p, s);
        let state = st.as_ref().map(|st| st.state).unwrap_or(State::Stopped);
        // Up for two minutes: a loop is over (a restart alone is not).
        let stable = st.as_ref().is_some_and(|x| x.state == State::Running && x.started_at.is_some_and(|t| crate::logs::now_ms().saturating_sub(t) > 120_000));
        let gone = e.store.project(p).is_none();
        // A health incident clears through `health.ok`, or when the service was stopped.
        let clear = gone
            || match i.kind.as_str() {
                "health" => state == State::Stopped,
                "crash-loop" => stable || state == State::Stopped,
                _ => state != State::Crashed,
            };
        if clear && close(e, &i.key) {
            n += 1;
        }
    }
    n
}

/// Opens / closes `disk-low` from the free space of the drive holding Forge's data.
pub fn check_disk(e: &Engine, percent: i64) {
    let Some(d) = crate::disk::free_at(&e.data) else { return };
    if d.total == 0 {
        return;
    }
    let free = (d.free as f64 / d.total as f64 * 100.0) as i64;
    if free < percent {
        open(e, "disk-low", "disk-low", None, &format!("Disk nearly full: {free}% free"), &format!("{} has {} free of {}.", d.label, crate::disk::gb(d.free), crate::disk::gb(d.total)), false);
    } else {
        close(e, "disk-low");
    }
}

/// Closes one-shot incidents ([`open`] with `once`, and tests) open longer than [`SHOWN_MS`].
pub fn close_shown(e: &Engine) -> usize {
    let cut = crate::store::now() - SHOWN_MS;
    let n = e
        .store
        .with(|c| c.execute("UPDATE phone_incidents SET closed_at=? WHERE closed_at IS NULL AND opened_at < ? AND kind IN ('deploy-failed', 'secret-found', 'test')", params![crate::store::now(), cut]))
        .unwrap_or(0);
    if n > 0 {
        e.bump();
    }
    n
}

/// A test alert: a fresh `test` incident (the previous one closed), so every connected app notifies once.
pub fn open_test(e: &Engine) -> Option<i64> {
    close(e, "test");
    open(e, "test", "test", None, "Forge: test alert", "Your phone gets Forge's alerts.", false)
}

/// One round of the alert job.
pub fn tick(e: &Engine, s: &Settings) {
    read_events(e);
    close_cleared(e);
    close_shown(e);
    check_disk(e, s.disk_low_percent);
}
