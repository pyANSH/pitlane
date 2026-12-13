//! Extras: features that are parked (hidden unless switched on). Setting `extras` is a JSON object of booleans keyed
//! by the names in [`NAMES`]. A name that was never set is ON when the feature already has data on this install
//! (so nothing the person uses disappears) and OFF otherwise.
//!
//! When an extra is off, its agent tools are not listed by `more` and a call answers with one sentence ([`refusal`]).
//! Setting `agentTools` (`"essential"` | `"all"`, default essential) decides what `tools/list` shows agents.
//!
//!   GET  /api/extras   {extras: {name: bool}, set: {name: bool}, agentTools, list: [{id, label, what, tools}]}
//!   POST /api/extras   {extras?: {name: bool}, agentTools?}  -> the GET answer. The window at this computer only.

use crate::engine::Engine;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use tiny_http::Method;

/// Every extra, in the order the window shows them.
// Deploy was one; it is the `deploy` package now (packages/deploy), installed from Settings > Packages.
pub const NAMES: &[&str] = &["design", "templates", "codeIndex"];

/// (extra, label for the window and the refusal sentence, one line about it).
const ABOUT: &[(&str, &str, &str)] = &[
    ("design", "Design", "Designs (blueprints) for new projects."),
    ("templates", "Templates", "Starter templates for new projects."),
    ("codeIndex", "Code index tools", "Re-index code by hand. Code search always works."),
];

/// The extra a tool belongs to, if any. Tools of no extra are always callable.
pub fn of_tool(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "propose_blueprint" | "get_blueprint" => "design",
        "list_templates" => "templates",
        "code_index" => "codeIndex",
        _ => return None,
    })
}

pub fn label(name: &str) -> &'static str {
    ABOUT.iter().find(|a| a.0 == name).map(|a| a.1).unwrap_or("This feature")
}

/// Whether the extra is on: the person's choice, else whether the feature has data here.
pub fn on(e: &Engine, name: &str) -> bool {
    match e.store.setting("extras").as_ref().and_then(|v| v.get(name)).and_then(|v| v.as_bool()) {
        Some(b) => b,
        None => has_data(e, name),
    }
}

/// Every extra with its resolved state.
pub fn resolved(e: &Engine) -> BTreeMap<String, bool> {
    NAMES.iter().map(|n| (n.to_string(), on(e, n))).collect()
}

/// The sentence a call to a switched-off extra's tool (or a tool of a package that is not installed) answers with;
/// None when the tool may run.
pub fn refusal(e: &Engine, tool: &str) -> Option<String> {
    if let Some(m) = crate::packages::refusal(e, tool) {
        return Some(m);
    }
    let x = of_tool(tool)?;
    (!on(e, x)).then(|| format!("{} is switched off in Forge (Settings > Extras). Ask the person to switch it on.", label(x)))
}

/// `agentTools` is `"all"`: agents get every tool listed, as before extras.
pub fn all_tools(e: &Engine) -> bool {
    e.store.setting("agentTools").and_then(|v| v.as_str().map(|s| s == "all")) == Some(true)
}

/// Whether the feature already has data on this install (the default for an extra that was never set).
fn has_data(e: &Engine, name: &str) -> bool {
    let sql = match name {
        "design" | "templates" => "SELECT COUNT(*) FROM blueprints",
        // Code is indexed on its own (and code_search always works), so the index's rows say nothing.
        _ => return false,
    };
    e.store.with(|c| c.query_row(sql, [], |r| r.get::<_, i64>(0))).map(|n| n > 0).unwrap_or(false)
}

fn answer(e: &Engine) -> Value {
    let set = e.store.setting("extras").filter(|v| v.is_object()).unwrap_or_else(|| json!({}));
    json!({
        "extras": resolved(e),
        "set": set,
        "agentTools": if all_tools(e) { "all" } else { "essential" },
        "list": ABOUT.iter().map(|(id, label, what)| json!({"id": id, "label": label, "what": what,
            "tools": crate::mcp::all_tool_names().into_iter().filter(|t| of_tool(t) == Some(*id)).collect::<Vec<_>>()})).collect::<Vec<_>>(),
    })
}

/// Saves the person's changes: `extras` (known names, booleans) and `agentTools`.
pub fn apply(e: &Engine, b: &Value) -> Result<(), String> {
    if let Some(x) = b.get("extras") {
        let x = x.as_object().ok_or("`extras` must be an object of true/false")?;
        let mut cur: Map<String, Value> = e.store.setting("extras").and_then(|v| v.as_object().cloned()).unwrap_or_default();
        for (k, v) in x {
            if !NAMES.contains(&k.as_str()) {
                return Err(format!("no extra named {k}"));
            }
            match v {
                Value::Bool(_) => cur.insert(k.clone(), v.clone()),
                // null: back to the default (on when the feature has data).
                Value::Null => cur.remove(k),
                _ => return Err(format!("`{k}` must be true or false")),
            };
        }
        e.store.set_setting("extras", &Value::Object(cur)).map_err(|x| x.to_string())?;
    }
    if let Some(t) = b.get("agentTools") {
        match t.as_str() {
            Some("essential" | "all") => e.store.set_setting("agentTools", t).map_err(|x| x.to_string())?,
            _ => return Err("`agentTools` is \"essential\" or \"all\"".into()),
        }
    }
    e.bump();
    Ok(())
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, b: &Value) -> crate::ext::Routed {
    match (m, seg) {
        (Method::Get, ["api", "extras"]) => Some(Ok(answer(e))),
        (Method::Post, ["api", "extras"]) => Some(if crate::authority::caller() != crate::authority::Caller::Window {
            Err((403, "Only the person at the Forge window on this computer can switch extras.".into()))
        } else {
            apply(e, b).map(|_| answer(e)).map_err(|m| (400, m))
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authority::{Caller, with_caller};

    fn engine() -> (Engine, std::path::PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-extras-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        (e, tmp)
    }

    #[test]
    fn defaults_follow_data_and_choices_win() {
        let (e, tmp) = engine();
        assert!(NAMES.iter().all(|n| !on(&e, n)), "{:?}", resolved(&e));
        assert_eq!(refusal(&e, "propose_blueprint").unwrap(), "Design is switched off in Forge (Settings > Extras). Ask the person to switch it on.");
        assert!(refusal(&e, "code_search").is_none() && refusal(&e, "start").is_none());
        // Deploy is a package now: not an extra; its tools follow the package.
        assert!(apply(&e, &json!({"extras": {"deploy": true}})).is_err());
        assert!(refusal(&e, "deploy").unwrap().contains("Deploy is a Forge package that is not installed"));
        crate::packages::install(&e, "deploy", None).unwrap();
        assert!(refusal(&e, "deploy").is_none());
        // The person's choice wins; null goes back to the default.
        apply(&e, &json!({"extras": {"design": false, "templates": true}})).unwrap();
        assert!(!on(&e, "design") && on(&e, "templates"));
        apply(&e, &json!({"extras": {"templates": null}})).unwrap();
        assert!(!on(&e, "templates"));
        assert!(apply(&e, &json!({"extras": {"nope": true}})).is_err());
        assert!(apply(&e, &json!({"agentTools": "some"})).is_err());
        assert!(!all_tools(&e));
        apply(&e, &json!({"agentTools": "all"})).unwrap();
        assert!(all_tools(&e));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn route_reads_for_anyone_and_changes_from_the_window_only() {
        let (e, tmp) = engine();
        let q = BTreeMap::new();
        let body = json!({"extras": {"design": true}});
        let r = with_caller(Caller::agent(), || route(&e, &Method::Post, &["api", "extras"], &q, &body)).unwrap();
        assert_eq!(r.unwrap_err().0, 403);
        assert!(!on(&e, "design"));
        let r = with_caller(Caller::Window, || route(&e, &Method::Post, &["api", "extras"], &q, &body)).unwrap().unwrap();
        assert_eq!(r["extras"]["design"], true);
        let g = route(&e, &Method::Get, &["api", "extras"], &q, &json!({})).unwrap().unwrap();
        assert_eq!(g["agentTools"], "essential");
        assert_eq!(g["list"].as_array().unwrap().len(), NAMES.len());
        assert!(g["list"][0]["tools"].as_array().unwrap().iter().any(|t| t == "propose_blueprint"), "{g}");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
