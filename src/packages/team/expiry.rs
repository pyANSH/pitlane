//! Key expiry (PLAN-v5 §11 "Rotation reminders"): any vault entry can carry an expiry date. A daily job warns once
//! when a key comes within `key_expiry_days` of it (`team.key-expiring`) and once when it has passed
//! (`team.key-expired`); changing the date starts over. Names and dates only.

use crate::engine::Engine;
use serde_json::{Value, json};

const DAY: i64 = 86_400_000;

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `YYYY-MM-DD` to ms (00:00 UTC).
pub fn parse_date(s: &str) -> Result<i64, String> {
    let bad = || format!("`{s}` is not a date (YYYY-MM-DD)");
    let p: Vec<&str> = s.trim().split('-').collect();
    let [y, m, d] = p.as_slice() else { return Err(bad()) };
    let (y, m, d): (i64, i64, i64) = (y.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?, d.parse().map_err(|_| bad())?);
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(bad());
    }
    let ms = days_from_civil(y, m, d) * DAY;
    if date(ms) != format!("{y:04}-{m:02}-{d:02}") {
        return Err(bad());
    }
    Ok(ms)
}

/// ms to `YYYY-MM-DD` (UTC).
pub fn date(ms: i64) -> String {
    let z = ms.div_euclid(DAY) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Sets (or with None clears) a key's expiry. The key must exist in the vault.
pub fn set(e: &Engine, project: &str, env: &str, name: &str, expires: Option<&str>, note: Option<&str>) -> Result<Value, String> {
    let p = e.project(project)?;
    let owner = e.vault_owner(&p.id);
    if !crate::vault::valid_name(name) {
        return Err(format!("`{name}` is not an env var name"));
    }
    match expires {
        None => {
            e.store.with(|c| c.execute("DELETE FROM team_key_expiry WHERE owner=? AND env=? AND name=?", rusqlite::params![owner, env, name]))?;
            e.bump();
            Ok(json!({"cleared": name}))
        }
        Some(d) => {
            let at = parse_date(d)?;
            if !e.vault.names(&owner, env)?.iter().any(|n| n.name == name) {
                return Err(format!("{} has no key {name} in {env}", p.name));
            }
            let note: Option<String> = note.map(|n| n.chars().filter(|c| !c.is_control()).take(200).collect());
            if let Some(n) = &note
                && crate::packages::config::looks_secret("note", n)
            {
                return Err("the note looks like it holds a secret value".into());
            }
            e.store.with(|c| {
                c.execute(
                    "INSERT INTO team_key_expiry(owner, env, name, expires_at, note, warned) VALUES(?, ?, ?, ?, ?, 0)
                     ON CONFLICT(owner, env, name) DO UPDATE SET warned = CASE WHEN expires_at = excluded.expires_at THEN warned ELSE 0 END,
                       expires_at = excluded.expires_at, note = excluded.note",
                    rusqlite::params![owner, env, name, at, note],
                )
            })?;
            e.bump();
            Ok(json!({"name": name, "env": env, "expires": date(at)}))
        }
    }
}

fn rows(e: &Engine) -> Vec<(String, String, String, i64, Option<String>, i64)> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT owner, env, name, expires_at, note, warned FROM team_key_expiry ORDER BY expires_at")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect()
        })
        .unwrap_or_default()
}

fn project_of(owner: &str) -> Option<String> {
    owner.split_once(':').map(|(_, id)| id.to_string())
}

fn view(e: &Engine, r: &(String, String, String, i64, Option<String>, i64), now: i64) -> Value {
    let pid = project_of(&r.0);
    let pname = pid.as_deref().and_then(|id| e.store.project(id)).map(|p| p.name);
    json!({"project": pid, "projectName": pname, "env": r.1, "name": r.2, "expires": date(r.3), "expiresAt": r.3, "note": r.4, "days": (r.3 - now).div_euclid(DAY), "expired": r.3 <= now})
}

/// Keys that expire within `within_days` (and those already expired), soonest first. For the window and the phone's
/// daily digest.
pub fn expiring(e: &Engine, within_days: i64) -> Vec<Value> {
    let now = crate::store::now();
    rows(e).iter().filter(|r| r.3 - now <= within_days * DAY).map(|r| view(e, r, now)).collect()
}

/// Every expiry of one project.
pub fn of_project(e: &Engine, project: &str) -> Vec<Value> {
    let owner = e.vault_owner(project);
    let now = crate::store::now();
    rows(e).iter().filter(|r| r.0 == owner).map(|r| view(e, r, now)).collect()
}

/// One round of the warning job at `now`: an event per key that reached a new stage (1 expiring, 2 expired).
pub fn warn(e: &Engine, within_days: i64, now: i64) -> usize {
    let mut n = 0;
    for r in rows(e) {
        let stage = if r.3 <= now { 2 } else if r.3 - now <= within_days * DAY { 1 } else { 0 };
        if stage <= r.5 {
            continue;
        }
        let pid = project_of(&r.0);
        let (kind, text) = if stage == 2 { ("team.key-expired", format!("{} ({}) expired on {}: rotate it", r.2, r.1, date(r.3))) } else { ("team.key-expiring", format!("{} ({}) expires on {}: rotate it soon", r.2, r.1, date(r.3))) };
        e.store.add_event(kind, pid.as_deref(), Some(&r.2), &text);
        let _ = e.store.with(|c| c.execute("UPDATE team_key_expiry SET warned=? WHERE owner=? AND env=? AND name=?", rusqlite::params![stage, r.0, r.1, r.2]));
        n += 1;
    }
    if n > 0 {
        e.bump();
    }
    n
}
