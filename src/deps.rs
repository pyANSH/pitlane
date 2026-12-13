//! Projects that need other projects running first: `storefront` needs `storefront-local` (its OpenSearch and S3). Starting a
//! project starts what it depends on and waits until their services answer, on every way in, because the check sits in
//! `Engine::start`. Stopping a project leaves its dependencies alone: something else may be using them.

use crate::engine::Engine;
use crate::store::Project;
use crate::supervisor::State;
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use tiny_http::Method;

pub const SCHEMA: &str = "CREATE TABLE project_deps (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  depends_on TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  position INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (project_id, depends_on));";

/// All dependencies together, under the 120 s a window or agent waits for an answer from the engine.
const WAIT: Duration = Duration::from_secs(100);
const POLL: Duration = Duration::from_millis(300);
/// A service that crashed this many times isn't going to come up in the time left.
const GIVE_UP_RESTARTS: u32 = 3;

/// Dependencies limited to some environments: `storefront` needs `storefront-local` (its own database) only in `local`, while
/// `dev` reaches the cloud database through a Session Manager tunnel. Comma-separated slugs; empty = every environment.
pub const SCHEMA_ENVS: &str = "ALTER TABLE project_deps ADD COLUMN envs TEXT NOT NULL DEFAULT '';";

/// One thing a project needs: the project, and the environments (of the project that needs it) it's needed in.
#[derive(Clone, Debug, PartialEq)]
pub struct Dep {
    pub id: String,
    pub envs: Vec<String>,
}

/// (project, depends on, environments).
type Edges = Vec<(String, String, Vec<String>)>;

// environment lists (shared with the AWS tunnels) ---------------------------------------------------------------------

pub fn parse_envs(s: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for x in s.split(',').map(str::trim).filter(|x| !x.is_empty()) {
        if !out.iter().any(|o| o == x) {
            out.push(x.to_string());
        }
    }
    out
}

pub fn join_envs(v: &[String]) -> String {
    v.join(",")
}

/// Whether something limited to `envs` applies when running in `env`.
pub fn applies(envs: &[String], env: &str) -> bool {
    envs.is_empty() || envs.iter().any(|x| x == env)
}

/// `["local", "dev"]` or `"local, dev"`; anything else is no limit. Only plain names survive (no commas, short).
pub fn envs_from_json(v: &Value) -> Vec<String> {
    let raw: Vec<String> = match v {
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
        Value::String(s) => s.split(',').map(String::from).collect(),
        _ => vec![],
    };
    let ok: Vec<String> = raw
        .into_iter()
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty() && x.chars().count() <= 60 && !x.contains(',') && !x.chars().any(char::is_control))
        .collect();
    parse_envs(&ok.join(","))
}

/// Names or slugs the person gave, as `p`'s environment slugs. Refuses one `p` doesn't have.
pub fn env_slugs_for(e: &Engine, p: &Project, said: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = vec![];
    for x in said {
        let slug = crate::ext::envplus::find_env(e, p, x).ok_or_else(|| format!("{} has no environment called {x}", p.name))?;
        if !out.contains(&slug) {
            out.push(slug);
        }
    }
    Ok(out)
}

fn all_edges(e: &Engine) -> Edges {
    e.store
        .with(|c| {
            let mut q = c.prepare("SELECT project_id, depends_on, envs FROM project_deps ORDER BY project_id, position")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, parse_envs(&r.get::<_, String>(2)?))))?;
            rows.collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
fn of(e: &Engine, id: &str) -> Vec<String> {
    all_edges(e).into_iter().filter(|(p, ..)| p == id).map(|(_, d, _)| d).collect()
}

/// The chain that would make `project` depend on itself if it depended on `deps`, as project ids. Environments are
/// ignored on purpose: a loop in any environment is still a loop once someone switches.
fn cycle(edges: &Edges, project: &str, deps: &[String]) -> Option<Vec<String>> {
    fn walk(edges: &Edges, at: &str, target: &str, path: &mut Vec<String>, seen: &mut Vec<String>) -> bool {
        path.push(at.to_string());
        if at == target {
            return true;
        }
        if !seen.iter().any(|s| s == at) {
            seen.push(at.to_string());
            for (_, next, _) in edges.iter().filter(|(p, ..)| p == at) {
                if walk(edges, next, target, path, seen) {
                    return true;
                }
            }
        }
        path.pop();
        false
    }
    // The project's own current edges are being replaced, so they can't be part of the loop.
    let others: Edges = edges.iter().filter(|(p, ..)| p != project).cloned().collect();
    for d in deps {
        let mut path = vec![project.to_string()];
        if walk(&others, d, project, &mut path, &mut vec![]) {
            return Some(path);
        }
    }
    None
}

type EnvOf<'a> = &'a dyn Fn(&str, &str) -> String;

/// Everything `project` needs when it runs in `env`, dependencies before what depends on them, each once, without
/// `project` itself, with the environment each one starts in. `env_of(dep, wanted)` picks that environment: the same
/// one when the dependency has it, else the dependency's own.
fn order(edges: &Edges, project: &str, env: &str, env_of: EnvOf) -> Vec<(String, String)> {
    fn visit(edges: &Edges, at: &str, env: &str, env_of: EnvOf, seen: &mut Vec<String>, out: &mut Vec<(String, String)>) {
        if seen.iter().any(|s| s == at) {
            return;
        }
        seen.push(at.to_string());
        for (_, d, envs) in edges.iter().filter(|(p, ..)| p == at) {
            if applies(envs, env) {
                visit(edges, d, &env_of(d, env), env_of, seen, out);
            }
        }
        out.push((at.to_string(), env.to_string()));
    }
    let (mut seen, mut out) = (vec![], vec![]);
    visit(edges, project, env, env_of, &mut seen, &mut out);
    out.retain(|(x, _)| x != project);
    out
}

/// Replaces what `project` depends on. Refuses a project that doesn't exist, itself, a loop, and an environment the
/// project doesn't have.
pub fn set(e: &Engine, project: &str, deps: &[Dep]) -> Result<Vec<String>, String> {
    let p = e.project(project)?;
    let mut list: Vec<Dep> = vec![];
    for d in deps {
        let id = e.project(&d.id)?.id;
        if id == p.id {
            return Err(format!("{} can't depend on itself.", p.name));
        }
        let envs = env_slugs_for(e, &p, &d.envs)?;
        if !list.iter().any(|x| x.id == id) {
            list.push(Dep { id, envs });
        }
    }
    let ids: Vec<String> = list.iter().map(|d| d.id.clone()).collect();
    if let Some(path) = cycle(&all_edges(e), &p.id, &ids) {
        let names: Vec<String> = path.iter().map(|id| e.project(id).map(|x| x.name).unwrap_or_else(|_| id.clone())).collect();
        return Err(format!("That would make a loop: {}.", names.join(" needs ")));
    }
    e.store.with(|c| {
        let tx = c.unchecked_transaction()?;
        tx.execute("DELETE FROM project_deps WHERE project_id=?", [&p.id])?;
        for (i, d) in list.iter().enumerate() {
            tx.execute(
                "INSERT INTO project_deps(project_id, depends_on, position, envs) VALUES(?, ?, ?, ?)",
                rusqlite::params![p.id, d.id, i as i64, join_envs(&d.envs)],
            )?;
        }
        tx.commit()
    })?;
    e.bump();
    Ok(ids)
}

// starting ------------------------------------------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
pub(crate) enum Ready {
    Yes,
    Waiting(Vec<String>),
    Failed(Vec<String>),
}

/// (service name, state, restarts). `Running` already means the port answers (the supervisor's readiness check).
pub(crate) fn readiness(services: &[(String, State, u32)]) -> Ready {
    let failed: Vec<String> = services.iter().filter(|(_, st, r)| *st == State::Crashed && *r >= GIVE_UP_RESTARTS).map(|(n, ..)| n.clone()).collect();
    if !failed.is_empty() {
        return Ready::Failed(failed);
    }
    let waiting: Vec<String> = services.iter().filter(|(_, st, _)| *st != State::Running).map(|(n, ..)| n.clone()).collect();
    if waiting.is_empty() { Ready::Yes } else { Ready::Waiting(waiting) }
}

fn dep_states(e: &Engine, id: &str) -> Vec<(String, State, u32)> {
    e.store
        .services(Some(id))
        .into_iter()
        .filter(|s| !s.command.trim().is_empty())
        .map(|s| {
            let v = e.service_view(s);
            (v.service.name, v.state, v.restarts)
        })
        .collect()
}

/// The environment a dependency starts in when its project runs in `wanted`: the same one if it has it (by slug or
/// name), else its own current one.
fn env_of(e: &Engine, dep: &str, wanted: &str) -> String {
    let Ok(d) = e.project(dep) else { return wanted.to_string() };
    crate::ext::envplus::find_env(e, &d, wanted).unwrap_or(d.run_env)
}

/// The projects a start of `p` in `env` needs first, in order: (project name, environment name, safety word),
/// started there unless already running. An approval card lists them (Phase 4: allowing "start shop in staging" also
/// started auth in an environment treated as production, and the card never said so). Running or not, so the card
/// reads the same when it is checked again on Allow.
pub fn also_starts(e: &Engine, p: &Project, env: &str) -> Vec<(String, String, &'static str)> {
    order(&all_edges(e), &p.id, env, &|d, w| env_of(e, d, w))
        .into_iter()
        .filter_map(|(id, denv)| {
            let dep = e.project(&id).ok()?;
            if dep_states(e, &dep.id).is_empty() {
                return None;
            }
            let safety = crate::ext::envplus::profiles::safety(e, &dep.id, &denv);
            let word = if crate::ext::envplus::profiles::safety_unset(e, &dep.id, &denv) { "production until the person picks" } else { safety.as_str() };
            Some((dep.name.clone(), e.env_label(&dep, &denv), word))
        })
        .collect()
}

/// Starts everything `p` needs in `env` and waits for it. Called by `Engine::start` for every start; `opts` (force,
/// the person's confirm) carry over to the dependencies, each checked on its own.
pub fn before_start(e: &Engine, p: &Project, env: &str, opts: crate::engine::StartOpts) -> Result<(), String> {
    prepare(e, p, env, WAIT, opts)
}

fn prepare(e: &Engine, p: &Project, env: &str, wait: Duration, opts: crate::engine::StartOpts) -> Result<(), String> {
    let chain = order(&all_edges(e), &p.id, env, &|d, w| env_of(e, d, w));
    let deadline = Instant::now() + wait;
    for (id, denv) in chain {
        let Ok(dep) = e.project(&id) else { continue };
        let states = dep_states(e, &dep.id);
        if states.is_empty() {
            continue;
        }
        if states.iter().any(|(_, st, _)| !matches!(st, State::Running | State::Starting)) {
            e.logs.push(&p.id, "forge", &format!("[forge] starting {} first ({denv})", dep.name), false);
            e.start_direct_full(&dep.id, None, Some(&denv), opts).map_err(|x| format!("{} needs {}, but it couldn't start: {}", p.name, dep.name, x.message))?;
        } else if dep.run_env != denv {
            // Restarting it could pull it from under something else using it: say so instead.
            e.logs.push(&p.id, "forge", &format!("[forge] {} is already running in {}, not {denv}: restart it there to switch", dep.name, dep.run_env), true);
        }
        loop {
            match readiness(&dep_states(e, &dep.id)) {
                Ready::Yes => break,
                Ready::Failed(names) => return Err(format!("{} needs {}, but {} keeps crashing there.{}", p.name, dep.name, names.join(", "), crash_why(e, &dep.id, &names))),
                Ready::Waiting(names) => {
                    if Instant::now() >= deadline {
                        return Err(format!("{} needs {}, but it didn't come up in {} s ({} not ready).", p.name, dep.name, wait.as_secs(), names.join(", ")));
                    }
                    std::thread::sleep(POLL);
                }
            }
        }
    }
    Ok(())
}

/// " Why: JWT_SECRET isn't set: ..." from the crashed services' diagnosis (Phase 4: "keeps crashing there" alone left
/// the person and the agent guessing), else where to look.
fn crash_why(e: &Engine, dep: &str, names: &[String]) -> String {
    let hints: Vec<String> = names
        .iter()
        .filter_map(|n| e.diagnose(dep, n).ok())
        .filter_map(|d| d["hints"].as_array().and_then(|h| h.first()).and_then(|h| h.as_str()).map(String::from))
        .collect();
    why_words(&hints, dep)
}

fn why_words(hints: &[String], dep: &str) -> String {
    let mut seen: Vec<&String> = vec![];
    for h in hints {
        if !seen.contains(&h) {
            seen.push(h);
        }
    }
    if seen.is_empty() {
        return format!(" Its logs say why (Logs, or `diagnose` on {dep}).");
    }
    format!(" Why: {}.", seen.iter().map(|h| h.as_str()).collect::<Vec<_>>().join("; "))
}

// the API and MCP -----------------------------------------------------------------------------------------------------

fn view(e: &Engine, id: &str) -> Value {
    let run_env = e.project(id).map(|p| p.run_env).unwrap_or_default();
    let brief = |id: &String, envs: &[String], active: bool| {
        let name = e.project(id).map(|p| p.name).unwrap_or_else(|_| id.clone());
        json!({"id": id, "name": name, "running": matches!(readiness(&dep_states(e, id)), Ready::Yes), "envs": envs, "active": active})
    };
    let edges = all_edges(e);
    let needed_by: Vec<Value> = edges
        .iter()
        .filter(|(_, d, _)| d == id)
        .map(|(p, _, envs)| {
            let their = e.project(p).map(|x| x.run_env).unwrap_or_default();
            brief(p, envs, applies(envs, &their))
        })
        .collect();
    json!({
        "projectId": id,
        "runEnv": run_env,
        "dependsOn": edges.iter().filter(|(p, ..)| p == id).map(|(_, d, envs)| brief(d, envs, applies(envs, &run_env))).collect::<Vec<_>>(),
        "neededBy": needed_by,
    })
}

/// `["a", "b"]` (every environment) or `[{"id": "a", "envs": ["local"]}, ...]`.
fn deps_in(v: &Value) -> Vec<Dep> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| match x {
            Value::String(s) => Some(Dep { id: s.clone(), envs: vec![] }),
            Value::Object(_) => x["id"].as_str().map(|id| Dep { id: id.to_string(), envs: envs_from_json(&x["envs"]) }),
            _ => None,
        })
        .collect()
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], b: &Value) -> Option<Result<Value, (u16, String)>> {
    let bad = |x: String| (400u16, x);
    match (m, seg) {
        (Method::Get, ["api", "projects", id, "dependencies"]) => Some(e.project(id).map(|p| view(e, &p.id)).map_err(bad)),
        (Method::Put, ["api", "projects", id, "dependencies"]) => Some(set(e, id, &deps_in(&b["dependsOn"])).map(|_| view(e, id)).map_err(bad)),
        _ => None,
    }
}

/// MCP `project_dependencies`: reads them, or replaces them when `dependsOn` is given (ids, or `{id, envs}` to limit
/// one to some environments).
pub fn mcp(e: &Engine, a: &Value) -> Result<Value, String> {
    let id = e.project(a["projectId"].as_str().ok_or("missing projectId")?)?.id;
    if !a["dependsOn"].is_null() {
        set(e, &id, &deps_in(&a["dependsOn"]))?;
    }
    Ok(view(e, &id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crashing_dependency_says_why() {
        let h = vec!["JWT_SECRET isn't set: add it on the Keys and settings tab".to_string(), "JWT_SECRET isn't set: add it on the Keys and settings tab".to_string()];
        assert_eq!(why_words(&h, "auth"), " Why: JWT_SECRET isn't set: add it on the Keys and settings tab.");
        assert!(why_words(&[], "auth").contains("diagnose"));
    }

    fn edges(list: &[(&str, &str)]) -> Edges {
        list.iter().map(|(a, b)| (a.to_string(), b.to_string(), vec![])).collect()
    }

    fn same(_: &str, w: &str) -> String {
        w.to_string()
    }

    fn ids(v: Vec<(String, String)>) -> Vec<String> {
        v.into_iter().map(|(i, _)| i).collect()
    }

    #[test]
    fn a_loop_is_found_with_its_path() {
        let e = edges(&[("b", "c"), ("c", "a")]);
        assert_eq!(cycle(&e, "a", &["b".into()]), Some(vec!["a".to_string(), "b".into(), "c".into(), "a".into()]));
        assert_eq!(cycle(&e, "a", &["z".into()]), None);
        assert_eq!(cycle(&edges(&[("a", "b")]), "a", &["c".into()]), None, "the edge being replaced doesn't count");
    }

    #[test]
    fn dependencies_come_first_and_only_once() {
        // storefront -> local -> db, storefront -> db
        let e = edges(&[("storefront", "local"), ("storefront", "db"), ("local", "db")]);
        assert_eq!(ids(order(&e, "storefront", "dev", &same)), ["db", "local"]);
        assert!(order(&e, "db", "dev", &same).is_empty());
        assert_eq!(ids(order(&edges(&[("a", "b"), ("b", "a")]), "a", "dev", &same)), ["b"], "a loop in old data can't hang a start");
    }

    #[test]
    fn a_dependency_limited_to_an_environment_starts_only_there() {
        // storefront needs storefront-local (its own database) in local only; both need auth everywhere.
        let mut e = edges(&[("storefront", "auth"), ("storefront-local", "auth")]);
        e.push(("storefront".into(), "storefront-local".into(), vec!["local".into()]));
        assert_eq!(ids(order(&e, "storefront", "local", &same)), ["auth", "storefront-local"]);
        assert_eq!(ids(order(&e, "storefront", "dev", &same)), ["auth"], "dev reaches the cloud database instead");
        // A dependency without the environment runs in its own.
        let own = |d: &str, w: &str| if d == "auth" { "dev".to_string() } else { w.to_string() };
        assert_eq!(order(&e, "storefront", "local", &own), [("auth".to_string(), "dev".to_string()), ("storefront-local".into(), "local".into())]);
    }

    #[test]
    fn environment_lists() {
        assert_eq!(envs_from_json(&json!(["local", " dev ", "local", ""])), ["local", "dev"]);
        assert_eq!(envs_from_json(&json!("local, uat")), ["local", "uat"]);
        assert!(envs_from_json(&Value::Null).is_empty());
        assert_eq!(parse_envs(&join_envs(&["a".into(), "b".into()])), ["a", "b"]);
        assert!(applies(&[], "x") && applies(&["x".into()], "x") && !applies(&["y".into()], "x"));
    }

    #[test]
    fn readiness_waits_for_every_service_and_gives_up_on_crashes() {
        let s = |n: &str, st, r| (n.to_string(), st, r);
        assert_eq!(readiness(&[s("a", State::Running, 0), s("b", State::Running, 0)]), Ready::Yes);
        assert_eq!(readiness(&[s("a", State::Running, 0), s("b", State::Starting, 0)]), Ready::Waiting(vec!["b".into()]));
        assert_eq!(readiness(&[s("a", State::Crashed, 1)]), Ready::Waiting(vec!["a".into()]), "it may still recover");
        assert_eq!(readiness(&[s("a", State::Crashed, 3), s("b", State::Starting, 0)]), Ready::Failed(vec!["a".into()]));
        assert_eq!(readiness(&[]), Ready::Yes);
    }

    #[cfg(unix)]
    mod engine {
        use super::*;
        use std::path::PathBuf;

        fn d(id: &str) -> Dep {
            Dep { id: id.to_string(), envs: vec![] }
        }

        fn setup() -> (Engine, PathBuf) {
            let tmp = std::env::temp_dir().join(format!("forge-deps-{}", crate::vault::random_hex(4)));
            let e = Engine::open(tmp.join("d")).unwrap();
            (e, tmp)
        }

        fn project(e: &Engine, tmp: &std::path::Path, name: &str, cmd: &str, port: Option<u16>) -> String {
            let dir = tmp.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            let p = e.add_project(&dir.to_string_lossy()).unwrap();
            for s in e.store.services(Some(&p.id)) {
                e.store.delete_service(&s.id).unwrap();
            }
            e.add_service(&p.id, "main", cmd, ".", port).unwrap();
            p.id
        }

        #[test]
        fn loops_and_unknown_projects_are_refused() {
            let (e, tmp) = setup();
            let (a, b, c) = (project(&e, &tmp, "a", "sleep 30", None), project(&e, &tmp, "b", "sleep 30", None), project(&e, &tmp, "c", "sleep 30", None));
            set(&e, &a, std::slice::from_ref(&d(&b))).unwrap();
            set(&e, &b, std::slice::from_ref(&d(&c))).unwrap();
            let m = set(&e, &c, std::slice::from_ref(&d(&a))).unwrap_err();
            assert!(m.contains("loop") && m.contains("c needs"), "{m}");
            assert!(set(&e, &a, std::slice::from_ref(&d(&a))).unwrap_err().contains("itself"));
            assert!(set(&e, &a, &[d("nope")]).is_err());
            assert_eq!(of(&e, &a), std::slice::from_ref(&b), "a refused change leaves things as they were");
            set(&e, &a, &[]).unwrap();
            assert!(of(&e, &a).is_empty());
            let _ = std::fs::remove_dir_all(tmp);
        }

        #[test]
        fn a_shared_start_card_names_what_starts_first() {
            let (e, tmp) = setup();
            let (shop, auth) = (project(&e, &tmp, "shop", "sleep 30", None), project(&e, &tmp, "auth", "sleep 30", None));
            set(&e, &shop, std::slice::from_ref(&d(&auth))).unwrap();
            let p = e.project(&shop).unwrap();
            let sp = crate::authority::shared_spec(&e, &p, "prod", None);
            assert!(sp.lines.iter().any(|l| l.starts_with("Needs auth: Forge starts it first in ") && l.contains("(production)")), "{:?}", sp.lines);
            assert!(also_starts(&e, &e.project(&auth).unwrap(), "dev").is_empty());
            let _ = std::fs::remove_dir_all(tmp);
        }

        #[test]
        fn removing_a_project_removes_the_edge() {
            let (e, tmp) = setup();
            let (a, b) = (project(&e, &tmp, "a", "sleep 30", None), project(&e, &tmp, "b", "sleep 30", None));
            set(&e, &a, std::slice::from_ref(&d(&b))).unwrap();
            e.store.with(|c| c.execute("DELETE FROM projects WHERE id=?", [&b])).unwrap();
            assert!(of(&e, &a).is_empty());
            let _ = std::fs::remove_dir_all(tmp);
        }

        #[test]
        fn starting_a_project_starts_its_dependency_first_and_stopping_leaves_it() {
            let (e, tmp) = setup();
            let (storefront, local) = (project(&e, &tmp, "storefront", "sleep 30", None), project(&e, &tmp, "storefront-local", "sleep 30", None));
            set(&e, &storefront, std::slice::from_ref(&d(&local))).unwrap();
            e.start(&storefront, None, None).unwrap();
            assert_eq!(dep_states(&e, &local)[0].1, State::Running, "ready before the project itself started");
            assert_ne!(dep_states(&e, &storefront)[0].1, State::Stopped);
            e.stop(&storefront, None).unwrap();
            assert_eq!(dep_states(&e, &storefront)[0].1, State::Stopped);
            assert_eq!(dep_states(&e, &local)[0].1, State::Running, "the dependency keeps running");
            e.shutdown();
            let _ = std::fs::remove_dir_all(tmp);
        }

        #[test]
        fn a_dependency_that_never_answers_names_itself_and_the_project_stays_down() {
            let (e, tmp) = setup();
            let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
            let (storefront, local) = (project(&e, &tmp, "storefront", "sleep 30", None), project(&e, &tmp, "storefront-local", "sleep 30", Some(port)));
            set(&e, &storefront, std::slice::from_ref(&d(&local))).unwrap();
            let m = prepare(&e, &e.project(&storefront).unwrap(), "dev", Duration::from_secs(1), Default::default()).unwrap_err();
            assert!(m.contains("storefront needs storefront-local") && m.contains("main not ready"), "{m}");
            assert_eq!(dep_states(&e, &storefront)[0].1, State::Stopped);
            e.shutdown();
            let _ = std::fs::remove_dir_all(tmp);
        }

        #[test]
        fn a_local_only_dependency_is_skipped_in_dev_and_refuses_unknown_environments() {
            let (e, tmp) = setup();
            let (storefront, local) = (project(&e, &tmp, "storefront", "sleep 30", None), project(&e, &tmp, "storefront-local", "sleep 30", None));
            assert!(set(&e, &storefront, &[Dep { id: local.clone(), envs: vec!["nowhere".into()] }]).unwrap_err().contains("no environment"));
            e.store
                .with(|c| c.execute("INSERT INTO env_environments(project_id, slug, name, mode, created_at) VALUES(?, 'uat', 'UAT', 'standalone', 0)", [&storefront]))
                .unwrap();
            crate::ext::envplus::profiles::pin_safety(&e, &storefront, "uat", crate::ext::envplus::profiles::Safety::Shared).unwrap();
            set(&e, &storefront, &[Dep { id: local.clone(), envs: vec!["UAT".into()] }]).unwrap();
            e.start(&storefront, None, Some("dev")).unwrap();
            assert_eq!(dep_states(&e, &local)[0].1, State::Stopped, "not needed in dev");
            let v = mcp(&e, &json!({"projectId": storefront})).unwrap();
            assert_eq!(v["dependsOn"][0]["envs"], json!(["uat"]));
            assert_eq!(v["dependsOn"][0]["active"], false);
            e.stop(&storefront, None).unwrap();
            // uat is shared: the person starts it (an agent's start asks first).
            crate::api::as_window(|| e.start(&storefront, None, Some("uat"))).unwrap();
            assert_eq!(dep_states(&e, &local)[0].1, State::Running, "needed in uat");
            e.shutdown();
            let _ = std::fs::remove_dir_all(tmp);
        }

        #[test]
        fn a_dependency_running_in_another_environment_is_left_as_it_is() {
            let (e, tmp) = setup();
            let (storefront, local) = (project(&e, &tmp, "storefront", "sleep 30", None), project(&e, &tmp, "storefront-local", "sleep 30", None));
            for id in [&storefront, &local] {
                let p = e.project(id).unwrap();
                crate::ext::envplus::layers::add_environment(&e, &p, "local", None, None, None).unwrap();
            }
            set(&e, &storefront, std::slice::from_ref(&d(&local))).unwrap();
            e.start(&local, None, Some("dev")).unwrap();
            e.start(&storefront, None, Some("local")).unwrap();
            assert_eq!(e.project(&local).unwrap().run_env, "dev", "not restarted under what else uses it");
            assert!(e.logs.tail(&storefront, Some("forge"), 20).iter().any(|l| l.text.contains("storefront-local is already running in dev, not local")));
            e.shutdown();
            let _ = std::fs::remove_dir_all(tmp);
        }

        #[test]
        fn the_route_and_the_tool_read_and_set() {
            let (e, tmp) = setup();
            let (a, b) = (project(&e, &tmp, "a", "sleep 30", None), project(&e, &tmp, "b", "sleep 30", None));
            let v = mcp(&e, &json!({"projectId": a, "dependsOn": [b]})).unwrap();
            assert_eq!(v["dependsOn"][0]["id"], b.as_str());
            let v = route(&e, &Method::Get, &["api", "projects", &b, "dependencies"], &Value::Null).unwrap().unwrap();
            assert_eq!(v["neededBy"][0]["id"], a.as_str());
            let v = mcp(&e, &json!({"projectId": a})).unwrap();
            assert_eq!(v["dependsOn"].as_array().unwrap().len(), 1, "reading doesn't change them");
            route(&e, &Method::Put, &["api", "projects", &a, "dependencies"], &json!({"dependsOn": []})).unwrap().unwrap();
            assert!(of(&e, &a).is_empty());
            let _ = std::fs::remove_dir_all(tmp);
        }
    }
}
