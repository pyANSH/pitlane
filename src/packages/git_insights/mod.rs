//! Package `git-insights` (PLAN-v5 §4): commit graph per project across branches and worktrees, coloured by git
//! profile; contribution calendar and frequency per day / week / profile / project / host; streaks, busiest hours,
//! top projects. Data: local repos (`git log`, cached in SQLite) plus the GitHub / GitLab APIs of signed-in accounts
//! (package `git`), refreshed on a timer.
//!
//!   GET  /api/insights?project=&profile=&host=&weeks=&since=&until=   the numbers and the calendar
//!   GET  /api/insights/graph?project=&limit=                         a project's commit graph with lanes
//!   POST /api/insights/refresh {remote?}                              read every repo (and the hosts) now
//!
//! MCP: `commit_stats`.

pub mod collect;
pub mod stats;

use super::{Field, Kind, Migration, Package, PageHook, Routed, UiHooks};
use crate::engine::Engine;
use crate::mcp::{arg, b, n, s, tool};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};
use tiny_http::Method;

pub struct GitInsights;

fn conf(e: &Engine) -> serde_json::Map<String, Value> {
    super::config::read(&super::config::global_path(e, "git-insights")).ok().flatten().map(|d| d.front).unwrap_or_default()
}

fn authors(c: &serde_json::Map<String, Value>) -> HashMap<String, String> {
    c.get("authors").and_then(|v| v.as_object()).map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|v| (k.to_ascii_lowercase(), v.to_ascii_lowercase()))).collect()).unwrap_or_default()
}

/// Today's day index, in the time zone of the person's latest commit (the engine has no zone of its own).
fn today(d: &collect::Data) -> i64 {
    let tz = d.rows.iter().max_by_key(|r| r.at).map(|r| r.tz).unwrap_or(0);
    stats::day_of(crate::store::now() / 1000, tz)
}

/// The numbers for a filter (the arguments of `commit_stats` / the query of `/api/insights`).
pub fn compute(e: &Engine, get: &dyn Fn(&str) -> Option<String>) -> Result<Value, String> {
    let c = conf(e);
    let data = collect::load(e, &authors(&c));
    let t = today(&data);
    let project = match get("project").or_else(|| get("projectId")) {
        Some(p) => Some(e.project(&p)?.id),
        None => None,
    };
    let weeks = get("weeks").and_then(|w| w.parse::<u32>().ok()).or_else(|| c.get("calendar_weeks").and_then(|v| v.as_u64()).map(|v| v as u32)).unwrap_or(52).clamp(1, 260);
    let day = |k: &str| -> Result<Option<i64>, String> {
        match get(k) {
            Some(s) => stats::day_index(&s).map(Some).ok_or_else(|| format!("{k}: a date like 2026-01-31")),
            None => Ok(None),
        }
    };
    let f = stats::Filter { profile: get("profile"), host: get("host"), project, since: day("since")?, until: day("until")? };
    let mut v = stats::stats(&data.rows, &data.remote, &f, t, weeks, &data.names);
    let refreshed: Option<i64> = e.store.with(|c| c.query_row("SELECT MAX(refreshed_at) FROM insights_state", [], |r| r.get(0))).ok().flatten();
    v["filters"] = json!({
        "profiles": data.profiles,
        "hosts": data.hosts,
        "projects": data.names.iter().map(|(id, name)| json!({"id": id, "name": name})).collect::<Vec<_>>(),
    });
    v["refreshedAt"] = json!(refreshed);
    Ok(v)
}

fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, body: &Value) -> Routed {
    use Method::*;
    let get = |k: &str| q.get(k).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let r = match (m, seg) {
        (Get, ["api", "insights"]) => compute(e, &get).map_err(|x| (400, x)),
        (Get, ["api", "insights", "graph"]) => match get("project") {
            Some(p) => e.project(&p).map_err(|x| (404, x)).and_then(|p| collect::graph(e, &p, get("limit").and_then(|l| l.parse().ok()).unwrap_or(300)).map_err(|x| (409, x))),
            None => Err((400, "project is required".into())),
        },
        (Post, ["api", "insights", "refresh"]) => {
            let remote = body.get("remote").and_then(|v| v.as_bool()).unwrap_or(conf(e).get("remote").and_then(|v| v.as_bool()).unwrap_or(true));
            Ok(collect::refresh_all(e, crate::packages::git::http(), true, remote))
        }
        _ => return None,
    };
    Some(r)
}

fn background(e: &Engine) {
    let (e, job) = (e.clone(), super::job(e, "git-insights"));
    std::thread::spawn(move || {
        let mut remote_at: Option<Instant> = None;
        while job.alive() {
            let c = conf(&e);
            let remote_on = c.get("remote").and_then(|v| v.as_bool()).unwrap_or(true);
            let due_remote = remote_on && remote_at.is_none_or(|t| t.elapsed() > Duration::from_secs(6 * 3600));
            if due_remote {
                remote_at = Some(Instant::now());
            }
            // Local reads skip repos whose refs did not move, so this is cheap.
            let _ = collect::refresh_all(&e, crate::packages::git::http(), false, due_remote);
            e.bump();
            let mins = c.get("refresh_minutes").and_then(|v| v.as_u64()).unwrap_or(30).max(1);
            if !job.sleep(Duration::from_secs(mins * 60)) {
                return;
            }
        }
    });
}

impl Package for GitInsights {
    fn name(&self) -> &'static str {
        "git-insights"
    }
    fn title(&self) -> &'static str {
        "Git insights"
    }
    fn summary(&self) -> &'static str {
        "Commit graph, contribution calendar and commit frequency per project, profile and host."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn needs(&self) -> &'static [&'static str] {
        &["git"]
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "calendar_weeks", kind: Kind::Int, default: "52", about: "weeks the calendar shows" },
            Field { key: "authors", kind: Kind::Map, default: "{}", about: "other e-mail -> the e-mail it counts as (one person, several addresses)" },
            Field { key: "refresh_minutes", kind: Kind::Int, default: "30", about: "minutes between reads of the repos" },
            Field { key: "remote", kind: Kind::Bool, default: "true", about: "also count commits GitHub / GitLab report for signed-in accounts" },
        ]
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration { id: "1", sql: collect::SCHEMA }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["insights_commits", "insights_remote", "insights_state"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["commit_stats"]
    }
    fn tools(&self) -> Vec<Value> {
        vec![tool(
            "commit_stats",
            "Commit numbers from every project's local repos (all branches and worktrees) plus GitHub / GitLab activity of signed-in accounts: total, per week, per profile / project / host, streaks, busiest hour and weekday, top projects, and days with commits. Filters: projectId, profile, host, since / until (YYYY-MM-DD), weeks.",
            json!({"projectId": s("only this project"), "profile": s("only this git profile"), "host": s("only this host (github.com...)"), "since": s("YYYY-MM-DD"), "until": s("YYYY-MM-DD"), "weeks": n("weeks back (default the config's calendar_weeks)"), "refresh": b("read the repos again first")}),
            &[],
        )]
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        if name != "commit_stats" {
            return None;
        }
        if a.get("refresh").and_then(|v| v.as_bool()) == Some(true) {
            collect::refresh_all(e, crate::packages::git::http(), false, false);
        }
        let get = |k: &str| match a.get(k) {
            Some(Value::Number(x)) => Some(x.to_string()),
            _ => arg(a, k).map(String::from),
        };
        Some(compute(e, &get).map(|mut v| {
            // Agents get the days that had commits, not a year of zeros.
            let days: Vec<Value> = v["calendar"].as_array().into_iter().flatten().filter(|d| d["count"].as_u64().unwrap_or(0) > 0).cloned().collect();
            v["calendar"] = json!(days);
            if let Some(o) = v.as_object_mut() {
                o.remove("filters");
            }
            v
        }))
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "insights", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
        route(e, m, seg, q, b)
    }
    fn background(&self, e: &Engine) {
        background(e);
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[PageHook { id: "insights", title: "Insights" }], project_tab: None, settings: None }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["commit-streak"]
    }
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::insights::page(app, ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_stats_tool() {
        let tmp = std::env::temp_dir().join(format!("forge-insights-pkg-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        assert!(crate::packages::call(&e, "commit_stats", &json!({})).unwrap().unwrap_err().contains("not installed"));
        crate::packages::install(&e, "git-insights", None).unwrap();
        assert!(crate::packages::installed(&e, "git"), "installed with it");
        let repo = tmp.join("app");
        std::fs::create_dir_all(&repo).unwrap();
        let g = |a: &[&str]| assert!(crate::ext::git::git(&repo, a, 30).unwrap().ok(), "{a:?}");
        g(&["init", "-q"]);
        for i in 0..3 {
            std::fs::write(repo.join("f"), i.to_string()).unwrap();
            g(&["add", "."]);
            g(&["commit", "-q", "-m", &format!("c{i}")]);
        }
        let p = e.add_project(&repo.to_string_lossy()).unwrap();
        let v = crate::packages::call(&e, "commit_stats", &json!({"refresh": true})).unwrap().unwrap();
        assert_eq!(v["total"], 3, "{v}");
        assert_eq!(v["streak"]["current"], 1);
        assert_eq!(v["calendar"].as_array().unwrap().len(), 1);
        assert!(v.get("filters").is_none());
        let v = crate::packages::call(&e, "commit_stats", &json!({"projectId": p.id, "since": "2000-01-01", "weeks": 4})).unwrap().unwrap();
        assert_eq!(v["total"], 3);
        assert!(crate::packages::call(&e, "commit_stats", &json!({"since": "yesterday"})).unwrap().is_err());
        let seg = ["api", "insights", "graph"];
        let q: BTreeMap<String, String> = [("project".to_string(), p.id.clone())].into();
        let gr = crate::packages::route(&e, &Method::Get, &seg, &q, &Value::Null).unwrap().unwrap();
        assert_eq!(gr["lanes"].as_array().unwrap().len(), 3);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
