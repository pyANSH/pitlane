//! A project's deploy defaults (the window's plain controls; only the person changes them, the route is not on the
//! agents' list): the target to pick first. Stored as one setting per project (`deploy.defaults.<project>`).
//!
//!   GET /api/projects/:id/deploy-settings   PUT the same with {targetId?}

use crate::engine::Engine;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Defaults {
    /// The target the Deploy button picks first (an id; none when it was removed).
    pub target: Option<String>,
}

fn key(project: &str) -> String {
    format!("deploy.defaults.{project}")
}

pub fn get(e: &Engine, project: &str) -> Defaults {
    let v = e.store.setting(&key(project)).unwrap_or(Value::Null);
    let target = v["targetId"].as_str().filter(|t| super::db::target(e, t).is_some_and(|t| t.kind != "coolify")).map(String::from);
    Defaults { target }
}

pub fn view(e: &Engine, project: &str) -> Value {
    json!({"targetId": get(e, project).target})
}

/// `targetId: ""` or null clears the default target.
pub fn put(e: &Engine, project: &str, b: &Value) -> Result<Value, String> {
    let p = e.project(project)?;
    let mut d = get(e, &p.id);
    if let Some(t) = b.get("targetId") {
        d.target = match t.as_str().map(str::trim).filter(|x| !x.is_empty()) {
            None => None,
            Some(id) => Some(super::db::find_target(e, id).filter(|t| t.kind != "coolify").ok_or("no such deploy target")?.id),
        };
    }
    e.store.set_setting(&key(&p.id), &json!({"targetId": d.target}))?;
    e.bump();
    Ok(view(e, &p.id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_start_empty() {
        let (e, tmp, p) = crate::ext::devtools::tests::engine();
        assert!(get(&e, &p).target.is_none());
        put(&e, &p, &json!({})).unwrap();
        assert!(get(&e, &p).target.is_none());
        assert!(put(&e, &p, &json!({"targetId": "nope"})).is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
