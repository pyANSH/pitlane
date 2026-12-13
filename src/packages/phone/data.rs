//! What the Forge Android app shows: every project's dot (problems first), the open alerts of the kinds switched on,
//! and what agents wait on the person for (approvals). One payload, sent by `GET /api/health` and on every change
//! over the stream.

use crate::engine::Engine;
use crate::supervisor::State;
use serde_json::{Value, json};

/// green: everything runs; amber: degraded (starting, part of it down, restarted lately); red: something crashed;
/// grey: stopped.
pub fn dot(states: &[State], restarts: u32) -> &'static str {
    let any = |s: State| states.contains(&s);
    if states.is_empty() || states.iter().all(|s| *s == State::Stopped) {
        return "grey";
    }
    if any(State::Crashed) {
        return "red";
    }
    if any(State::Starting) || any(State::Stopping) || any(State::Stopped) || restarts > 0 {
        return "amber";
    }
    "green"
}

fn rank(dot: &str) -> u8 {
    match dot {
        "red" => 0,
        "amber" => 1,
        "green" => 2,
        _ => 3,
    }
}

/// Every project with its dot, problems first.
pub fn health(e: &Engine) -> Value {
    let on = super::settings(e).alerts;
    let open: Vec<_> = super::alerts::list(e, true, 200).into_iter().filter(|i| i.kind == "test" || on.iter().any(|k| k == &i.kind)).collect();
    let mut rows: Vec<Value> = e
        .views()
        .into_iter()
        .filter(|v| v.instance.is_none())
        .map(|v| {
            let states: Vec<State> = v.services.iter().map(|s| s.state).collect();
            let restarts: u32 = v.services.iter().filter(|s| s.state == State::Running).map(|s| s.restarts).sum();
            let d = dot(&states, restarts);
            let down: Vec<&str> = v.services.iter().filter(|s| s.state == State::Crashed).map(|s| s.service.name.as_str()).collect();
            let problem = if !down.is_empty() {
                Some(format!("{} crashed", down.join(", ")))
            } else {
                open.iter().find(|i| i.project_id.as_deref() == Some(v.project.id.as_str())).map(|i| i.title.clone())
            };
            json!({
                "id": v.project.id, "name": v.project.name, "dot": d, "env": v.project.run_env,
                "running": states.iter().filter(|s| **s == State::Running).count(), "services": states.len(), "problem": problem,
            })
        })
        .collect();
    rows.sort_by(|a, b| rank(a["dot"].as_str().unwrap_or("")).cmp(&rank(b["dot"].as_str().unwrap_or(""))).then_with(|| a["name"].as_str().unwrap_or("").to_lowercase().cmp(&b["name"].as_str().unwrap_or("").to_lowercase())));
    json!({"projects": rows, "alerts": open.iter().map(|i| i.view(e)).collect::<Vec<_>>(), "approvals": crate::approvals::list(e), "version": e.version()})
}
