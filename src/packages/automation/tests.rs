use super::*;
use crate::packages::agents::launch::{self, LaunchReq, Launched, Launcher, RunState, Tool};
use crate::packages::agents::{jobs, timeline};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Mock {
    launched: Mutex<Vec<LaunchReq>>,
}

impl Launcher for Mock {
    fn launch(&self, _e: &Engine, r: &LaunchReq) -> Result<Launched, String> {
        let mut g = self.launched.lock().unwrap();
        g.push(r.clone());
        Ok(Launched { thread: format!("t-{}", g.len()), link: None })
    }
    fn status(&self, _e: &Engine, _tool: Tool, _thread: &str) -> Option<RunState> {
        Some(RunState::Done)
    }
}

fn engine(tag: &str) -> (Engine, PathBuf, Arc<Mock>) {
    let tmp = std::env::temp_dir().join(format!("forge-auto-{tag}-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    crate::packages::install(&e, "automation", None).unwrap();
    let m = Arc::new(Mock::default());
    launch::set_launcher(&e, m.clone());
    crate::packages::config_set(&e, crate::packages::get("agents").unwrap(), None, &json!({"preferred": "t3", "max_agents_per_project": 5}), None, false).unwrap();
    (e, tmp, m)
}

fn set(e: &Engine, project: Option<&Project>, values: Value) {
    crate::packages::config_set(e, &Automation, project, &values, None, false).unwrap();
}

fn add(e: &Engine, tmp: &std::path::Path, name: &str, env: Option<&str>) -> Project {
    let repo = tmp.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("package.json"), r#"{"scripts":{"dev":"node s.js"}}"#).unwrap();
    if let Some(t) = env {
        std::fs::write(repo.join(".env"), t).unwrap();
    }
    e.add_project(&repo.to_string_lossy()).unwrap()
}

fn lines(e: &Engine, p: &Project) -> Vec<String> {
    timeline::list(e, Some(&p.id), 100).iter().filter_map(|x| x["what"].as_str().map(String::from)).collect()
}

#[test]
fn off_by_default_and_per_project() {
    let (e, tmp, _m) = engine("modes");
    let p = add(&e, &tmp, "shop", None);
    assert_eq!(mode(&e, Some(&p), "new_project"), "off", "off until switched on");
    set(&e, None, json!({"enabled": true}));
    assert_eq!(mode(&e, Some(&p), "new_project"), "ask");
    assert_eq!(mode(&e, Some(&p), "worktree_done"), "agent");
    assert_eq!(mode(&e, Some(&p), "dep_update"), "off");
    // The project's own file wins.
    set(&e, Some(&p), json!({"enabled": false}));
    assert_eq!(mode(&e, Some(&p), "crash"), "off");
    assert!(std::path::Path::new(&p.path).join(".forge/automation.md").is_file());
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn a_new_project_gets_its_secrets_moved_and_an_agent() {
    let (e, tmp, m) = engine("new");
    set(&e, None, json!({"enabled": true, "on_new_project": "agent"}));
    let old = add(&e, &tmp, "old", Some("A=1\n"));
    tick(&e); // the first round only notes what is there
    assert!(std::path::Path::new(&old.path).join(".env").exists(), "projects from before are left alone");
    let p = add(&e, &tmp, "shop", Some("API_KEY=supersecretvalue1\n"));
    tick(&e);
    let env = std::path::Path::new(&p.path).join(".env");
    assert!(!env.exists(), "the env file went into the vault");
    assert!(e.vault.values(&format!("project:{}", p.id), "dev").map(|v| v.values().any(|x| x == "supersecretvalue1")).unwrap_or(false) || crate::ext::envplus::files::only_in_vault(&e, &p.id).contains(&".env".to_string()));
    let l = lines(&e, &p);
    assert!(l.iter().any(|x| x.starts_with("Moved 1 env file into the vault")), "{l:?}");
    assert!(l.iter().any(|x| x.starts_with("Asked T3 Code to set up")), "{l:?}");
    let launched = m.launched.lock().unwrap().clone();
    assert_eq!(launched.len(), 1);
    assert!(launched[0].brief.contains("Forge just added the project **shop**") && !launched[0].brief.contains("supersecretvalue1"));
    // The move's undo is on the timeline: Undo puts the file back.
    let row = timeline::list(&e, Some(&p.id), 100).into_iter().find(|x| x["what"].as_str().unwrap().starts_with("Moved")).unwrap();
    assert!(row["checkpoint"].as_str().unwrap().starts_with("envmove:"));
    timeline::undo(&e, row["id"].as_i64().unwrap()).unwrap();
    assert!(env.exists(), "undo put the env file back");
    assert!(timeline::undo(&e, row["id"].as_i64().unwrap()).is_err(), "once");
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn ask_mode_offers_and_the_person_does_it() {
    let (e, tmp, m) = engine("ask");
    set(&e, None, json!({"enabled": true, "on_new_project": "off", "on_dotenv": "ask"}));
    let p = add(&e, &tmp, "shop", None);
    tick(&e);
    tick(&e);
    std::fs::write(std::path::Path::new(&p.path).join(".env.local"), "X=1\n").unwrap();
    tick(&e);
    tick(&e);
    let o = offers(&e, Some(&p.id));
    assert_eq!(o.len(), 1, "one offer, not one per round: {o:?}");
    assert!(o[0]["what"].as_str().unwrap().contains(".env.local"));
    assert!(std::path::Path::new(&p.path).join(".env.local").exists(), "asked, not done");
    do_offer(&e, o[0]["id"].as_i64().unwrap()).unwrap();
    assert!(!std::path::Path::new(&p.path).join(".env.local").exists());
    assert!(offers(&e, Some(&p.id)).is_empty());
    assert!(m.launched.lock().unwrap().is_empty(), "moving env files needs no agent");
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn crashes_finished_branches_and_weekly_updates() {
    let (e, tmp, m) = engine("crash");
    set(&e, None, json!({"enabled": true, "on_new_project": "off", "on_crash": "agent", "dep_updates": "weekly"}));
    let p = add(&e, &tmp, "shop", None);
    tick(&e);
    let crash = |svc: &str| crate::health::HealthEvent { kind: "crashed", project: p.id.clone(), service: svc.into(), at: crate::store::now(), report: None, detail: "exit code 1".into() };
    on_health(&e, &crash("api"));
    on_health(&e, &crash("api"));
    on_health(&e, &crate::health::HealthEvent { kind: "healthy", ..crash("web") });
    let fixes: Vec<Value> = jobs::list(&e, Some(&p.id), None, 50).into_iter().filter(|j| j["kind"] == "crash_fix").collect();
    assert_eq!(fixes.len(), 1, "one agent per crash: {fixes:?}");
    assert!(fixes[0]["branch"].as_str().unwrap().starts_with("forge/crash-fix-"));
    assert!(m.launched.lock().unwrap()[0].brief.contains("Crash report"));

    // The agent finished on its branch: checks, marked ready, once.
    jobs::tick(&e);
    assert_eq!(jobs::get(&e, fixes[0]["id"].as_str().unwrap()).unwrap()["status"], "done");
    tick(&e);
    tick(&e);
    let l = lines(&e, &p);
    assert_eq!(l.iter().filter(|x| x.contains("ready for you to merge")).count(), 1, "{l:?}");

    // Weekly: the first round notes the time; a week later a dep_update job.
    assert!(!jobs::list(&e, Some(&p.id), None, 50).iter().any(|j| j["kind"] == "dep_update"));
    e.store.set_setting(&format!("automation.depUpdate.{}", p.id), &json!(crate::store::now() - WEEK_MS - 1)).unwrap();
    tick(&e);
    tick(&e);
    assert_eq!(jobs::list(&e, Some(&p.id), None, 50).iter().filter(|j| j["kind"] == "dep_update").count(), 1);
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}
