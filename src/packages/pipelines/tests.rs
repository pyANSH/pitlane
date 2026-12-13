use super::file::{self, Pipeline, PipelineFile, Step};
use super::run::{self, Outcome, StepResult, StepRunner};
use super::triggers;
use crate::authority::ToolGate;
use crate::engine::Engine;
use crate::store::Project;
use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

fn engine(tag: &str) -> (Engine, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("forge-pipe-{tag}-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    (e, tmp)
}

fn project(e: &Engine, tmp: &std::path::Path) -> Project {
    let repo = tmp.join("shop");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("package.json"), r#"{"name":"shop","scripts":{"test":"node t.js","build":"vite build"}}"#).unwrap();
    e.add_project(repo.to_str().unwrap()).unwrap()
}

fn done(e: Engine, tmp: PathBuf) {
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

const EXAMPLE: &str = "version: 1
pipelines:
  - name: ci
    triggers: [push, manual]
    steps:
      - scan
      - install
      - test: { command: \"npm test -- --ci\", continue_on_error: true }
      - kind: deploy
        target: prod
        timeout: 600
  - name: nightly
    triggers: [schedule]
    schedule: \"02:00\"
    steps: [install, test, security]
";

#[test]
fn the_file_reads_writes_and_reads_back_the_same() {
    let f = file::parse(EXAMPLE).unwrap();
    assert_eq!(f.names(), ["ci", "nightly"]);
    let ci = f.get("ci").unwrap();
    assert_eq!(ci.triggers, ["push", "manual"]);
    assert_eq!(ci.steps[0], Step::new("scan"));
    assert_eq!(ci.steps[2], Step { kind: "test".into(), command: Some("npm test -- --ci".into()), continue_on_error: true, ..Default::default() });
    assert_eq!(ci.steps[3], Step { kind: "deploy".into(), target: Some("prod".into()), timeout: Some(600), ..Default::default() });
    assert_eq!(f.get("nightly").unwrap().schedule.as_deref(), Some("02:00"));
    let text = file::write(&f);
    assert_eq!(file::parse(&text).unwrap(), f, "{text}");
    assert_eq!(file::write(&file::parse(&text).unwrap()), text, "written twice, the same bytes");
    // The starter and an empty file round-trip too.
    assert_eq!(file::parse(&file::write(&file::starter())).unwrap(), file::starter());
    assert_eq!(file::parse(&file::write(&PipelineFile::default())).unwrap(), PipelineFile::default());
    // Picking: by name, else the first manual one.
    assert_eq!(f.pick(None).unwrap().name, "ci");
    assert!(f.pick(Some("nope")).unwrap_err().contains("ci, nightly"));
    // JSON (the window's editor) is checked like the text.
    assert_eq!(file::from_json(&serde_json::to_value(&f).unwrap()).unwrap(), f);
}

#[test]
fn problems_name_the_pipeline_and_step() {
    let errs = |t: &str| file::parse(t).unwrap_err().join(" | ");
    assert!(errs("pipelines:\n  - name: ci\n    steps: [lint]\n").contains("pipeline `ci`, step 1 (lint): unknown kind"));
    assert!(errs("pipelines:\n  - name: ci\n    triggers: [cron]\n    steps: [test]\n").contains("unknown trigger `cron`"));
    assert!(errs("pipelines:\n  - name: ci\n    triggers: [schedule]\n    steps: [test]\n").contains("needs `schedule"));
    assert!(errs("pipelines:\n  - name: ci\n    triggers: [schedule]\n    schedule: \"25:00\"\n    steps: [test]\n").contains("not a time"));
    assert!(errs("pipelines:\n  - name: ci\n    steps: []\n").contains("has no steps"));
    assert!(errs("pipelines:\n  - name: ci\n    steps: [test]\n  - name: ci\n    steps: [test]\n").contains("appears twice"));
    assert!(errs("pipelines:\n  - steps: [test]\n").contains("pipeline 1: needs a `name`"));
    assert!(errs("pipelines:\n  - name: ci\n    steps:\n      - test: { cmd: x }\n").contains("unknown option `cmd`"));
    assert!(errs("pipelines:\n  - name: ci\n    steps:\n      - kind: merge\n        command: git merge\n").contains("only applies"));
    assert!(errs("pipelines:\n  - name: ci\n    steps:\n      - kind: test\n        timeout: 99999\n").contains("timeout"));
    assert!(errs("version: 2\n").contains("version 1"));
    assert!(errs("jobs: []\n").contains("unknown key `jobs`"));
    assert!(errs("pipelines:\n\t- x\n").contains("tabs"));
    // A secret value in a command is refused (keep it in the vault).
    let leak = "pipelines:\n  - name: ci\n    steps:\n      - test: { command: \"curl -H 'Authorization: Bearer ghp_FAKEFAKEFAKE9mN1pQ3sT5vW7yZ9bC1dE3fG5' x\" }\n";
    assert!(errs(leak).contains("secret"), "{}", errs(leak));
}

#[test]
fn default_commands_follow_the_project_files() {
    let d = std::env::temp_dir().join(format!("forge-pipe-cmd-{}", crate::vault::random_hex(4)));
    std::fs::create_dir_all(&d).unwrap();
    assert_eq!(file::default_command(&d, "test"), None);
    std::fs::write(d.join("package.json"), r#"{"scripts":{"test":"x"}}"#).unwrap();
    assert_eq!(file::default_command(&d, "install").as_deref(), Some("npm install"));
    assert_eq!(file::default_command(&d, "test").as_deref(), Some("npm test"));
    assert_eq!(file::default_command(&d, "build"), None, "no build script");
    std::fs::write(d.join("pnpm-lock.yaml"), "").unwrap();
    assert_eq!(file::default_command(&d, "install").as_deref(), Some("pnpm install --frozen-lockfile"));
    std::fs::remove_file(d.join("package.json")).unwrap();
    std::fs::write(d.join("Cargo.toml"), "").unwrap();
    assert_eq!(file::default_command(&d, "test").as_deref(), Some("cargo test"));
    let own = Step { kind: "test".into(), command: Some("make check".into()), ..Default::default() };
    assert_eq!(file::command_for(&d, &own).as_deref(), Some("make check"));
    let _ = std::fs::remove_dir_all(d);
}

/// Steps succeed unless named in `fail`; remembers the order it ran them in.
struct Fake {
    fail: Vec<&'static str>,
    ran: Mutex<Vec<String>>,
}

impl StepRunner for Fake {
    fn run(&self, _e: &Engine, _p: &Project, step: &Step, log: &mut dyn Write) -> StepResult {
        self.ran.lock().unwrap().push(step.kind.clone());
        let _ = writeln!(log, "output of {}", step.kind);
        if self.fail.contains(&step.kind.as_str()) { StepResult::failed(format!("{} broke", step.kind)) } else { StepResult::ok("fine") }
    }
}

fn pipeline(steps: &[Step]) -> Pipeline {
    Pipeline { name: "ci".into(), triggers: vec!["manual".into()], schedule: None, steps: steps.to_vec() }
}

#[test]
fn steps_run_in_order_and_stop_at_the_first_failure() {
    let (e, tmp) = engine("run");
    crate::packages::install(&e, "pipelines", None).unwrap();
    let p = project(&e, &tmp);
    // A failure stops the run: later steps are not run.
    let pl = pipeline(&[Step::new("install"), Step::new("test"), Step::new("build")]);
    let fake = Fake { fail: vec!["test"], ran: Mutex::new(vec![]) };
    let id = run::create(&e, &p, &pl, "manual").unwrap();
    assert_eq!(run::busy(&e, &p.id).as_deref(), Some(id.as_str()));
    assert_eq!(run::execute(&e, &p, &pl, &id, &fake), "failed");
    assert_eq!(*fake.ran.lock().unwrap(), ["install", "test"]);
    let h = run::history(&e, &p.id, 10);
    assert_eq!(h[0]["status"], "failed");
    assert!(h[0]["error"].as_str().unwrap().contains("step 2 (test) failed"));
    let st: Vec<&str> = h[0]["steps"].as_array().unwrap().iter().map(|s| s["status"].as_str().unwrap()).collect();
    assert_eq!(st, ["ok", "failed", "cancelled"]);
    assert!(run::busy(&e, &p.id).is_none());
    let one = run::one(&e, &p.id, &id, 50).unwrap();
    assert!(one["log"].as_array().unwrap().iter().any(|l| l == "output of install"), "{one}");

    // continue_on_error: it goes on, and the run passes.
    let mut t = Step::new("test");
    t.continue_on_error = true;
    let pl = pipeline(&[Step::new("install"), t, Step::new("build")]);
    let fake = Fake { fail: vec!["test"], ran: Mutex::new(vec![]) };
    let id2 = run::create(&e, &p, &pl, "push").unwrap();
    assert_eq!(run::execute(&e, &p, &pl, &id2, &fake), "ok");
    assert_eq!(*fake.ran.lock().unwrap(), ["install", "test", "build"]);
    let h = run::history(&e, &p.id, 10);
    assert_eq!(h.len(), 2);
    assert_eq!(h[0]["id"], id2.as_str());
    assert_eq!(h[0]["trigger"], "push");
    assert_eq!(super::recent_runs(&e, 0).len(), 2);
    assert_eq!(super::recent_runs(&e, 0)[0]["projectName"], "shop");

    // A run left running by a stopped engine is cancelled at the next start.
    let id3 = run::create(&e, &p, &pl, "manual").unwrap();
    run::recover(&e);
    assert_eq!(run::history(&e, &p.id, 10).iter().find(|r| r["id"] == id3.as_str()).unwrap()["status"], "cancelled");
    done(e, tmp);
}

#[test]
fn other_packages_steps_are_skipped_while_not_installed_and_deploy_fails() {
    let (e, tmp) = engine("prov");
    crate::packages::install(&e, "pipelines", None).unwrap();
    let p = project(&e, &tmp);
    let mut sink = std::io::sink();
    for k in ["scan", "security", "checkpoint", "merge"] {
        let r = run::ProjectRunner.run(&e, &p, &Step::new(k), &mut sink);
        assert_eq!(r.outcome, Outcome::Skipped, "{k}: {}", r.summary);
        assert!(r.summary.contains("not installed"), "{}", r.summary);
    }
    // agents comes with pipelines (it needs it): the QA review is an agent job (a brief, with no agent tool chosen).
    let qa = run::ProjectRunner.run(&e, &p, &Step::new("qa-agent"), &mut sink);
    assert_eq!(qa.outcome, Outcome::Ok, "{}", qa.summary);
    assert_eq!(crate::packages::agents::jobs::list(&e, Some(&p.id), None, 10)[0]["kind"], "qa");
    let d = run::ProjectRunner.run(&e, &p, &Step::new("deploy"), &mut sink);
    assert_eq!(d.outcome, Outcome::Failed);
    assert!(d.summary.contains("deploy package is not installed"));
    done(e, tmp);
}

#[cfg(unix)]
#[test]
fn command_steps_run_in_the_project_folder_and_log_their_output() {
    let (e, tmp) = engine("cmd");
    crate::packages::install(&e, "pipelines", None).unwrap();
    crate::packages::config_set(&e, crate::packages::get("pipelines").unwrap(), None, &json!({"runner": "local"}), None, false).unwrap();
    let p = project(&e, &tmp);
    let mut log: Vec<u8> = vec![];
    let ok = Step { kind: "test".into(), command: Some("echo hello from $(basename $(pwd))".into()), ..Default::default() };
    let r = run::ProjectRunner.run(&e, &p, &ok, &mut log);
    assert_eq!(r.outcome, Outcome::Ok, "{}", r.summary);
    assert!(String::from_utf8_lossy(&log).contains("hello from shop"), "{}", String::from_utf8_lossy(&log));
    let bad = Step { kind: "build".into(), command: Some("exit 3".into()), ..Default::default() };
    let r = run::ProjectRunner.run(&e, &p, &bad, &mut log);
    assert!(r.outcome == Outcome::Failed && r.summary.contains("exited with 3"), "{}", r.summary);
    let slow = Step { kind: "build".into(), command: Some("sleep 5".into()), timeout: Some(1), ..Default::default() };
    let r = run::ProjectRunner.run(&e, &p, &slow, &mut log);
    assert!(r.summary.contains("timeout"), "{}", r.summary);
    done(e, tmp);
}

fn call(e: &Engine, name: &str, a: Value) -> Result<Value, String> {
    crate::packages::call(e, name, &a).unwrap()
}

#[test]
fn a_proposal_is_written_only_when_the_person_accepts_it() {
    let (e, tmp) = engine("prop");
    let p = project(&e, &tmp);
    // Not installed: the tools refuse with the sentence.
    assert!(call(&e, "pipeline_get", json!({"projectId": p.id})).unwrap_err().contains("not installed"));
    crate::packages::install(&e, "pipelines", None).unwrap();
    let v = call(&e, "pipeline_get", json!({"projectId": p.id})).unwrap();
    assert_eq!(v["exists"], false);
    assert_eq!(v["defaults"]["test"], "npm test");
    assert!(call(&e, "pipeline_propose", json!({"projectId": p.id, "yaml": "pipelines:\n  - name: ci\n    steps: [lint]\n"})).unwrap_err().contains("unknown kind"));
    let v = call(&e, "pipeline_propose", json!({"projectId": p.id, "yaml": EXAMPLE, "why": "CI like the GitHub workflow"})).unwrap();
    let pid = v["proposal"].as_str().unwrap().to_string();
    let path = std::path::Path::new(&p.path).join(file::PATH);
    assert!(!path.exists(), "nothing written before the person accepts");
    let v = call(&e, "pipeline_get", json!({"projectId": p.id})).unwrap();
    assert_eq!(v["proposals"][0]["id"], pid.as_str());
    // A newer proposal replaces the open one; rejecting it leaves no file.
    let v2 = call(&e, "pipeline_propose", json!({"projectId": p.id, "yaml": EXAMPLE})).unwrap();
    let pid2 = v2["proposal"].as_str().unwrap().to_string();
    assert!(super::accept(&e, &p, &pid).unwrap_err().contains("no open proposal"));
    super::accept(&e, &p, &pid2).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), EXAMPLE);
    assert!(super::reject(&e, &p, &pid2).is_err(), "already accepted");
    let v = call(&e, "pipeline_get", json!({"projectId": p.id})).unwrap();
    assert_eq!(v["file"]["pipelines"][1]["name"], "nightly");
    assert!(v["proposals"].as_array().unwrap().is_empty());

    // The window's routes: save from the editor (checked), refused when it does not read.
    let seg = |s: &str| s.trim_start_matches('/').split('/').map(String::from).collect::<Vec<_>>();
    let route = |m: tiny_http::Method, path: &str, b: Value| {
        let s = seg(path);
        let s: Vec<&str> = s.iter().map(|x| x.as_str()).collect();
        crate::api::route(&e, &m, &s, &Default::default(), &b)
    };
    let mut f = file::starter();
    f.pipelines[0].steps.push(Step::new("build"));
    route(tiny_http::Method::Put, &format!("/api/projects/{}/pipeline", p.id), json!({"file": f})).unwrap();
    assert_eq!(file::read(std::path::Path::new(&p.path)).unwrap().unwrap().1, f);
    f.pipelines[0].steps.clear();
    assert_eq!(route(tiny_http::Method::Put, &format!("/api/projects/{}/pipeline", p.id), json!({"file": f})).unwrap_err().0, 400);
    assert!(route(tiny_http::Method::Get, &format!("/api/projects/{}/pipeline/runs", p.id), json!({})).unwrap()["runs"].is_array());
    done(e, tmp);
}

#[test]
fn running_asks_the_person_with_the_steps() {
    let (e, tmp) = engine("gate");
    crate::packages::install(&e, "pipelines", None).unwrap();
    let p = project(&e, &tmp);
    assert!(matches!(super::gate(&e, &json!({"projectId": "nope"})), ToolGate::Refuse(m) if m.contains("no project")));
    assert!(matches!(super::gate(&e, &json!({"projectId": p.id})), ToolGate::Refuse(m) if m.contains("pipeline_propose")));
    file::save_text(std::path::Path::new(&p.path), EXAMPLE).unwrap();
    let ToolGate::Ask(sp) = super::gate(&e, &json!({"projectId": p.id})) else { panic!("asks") };
    assert_eq!(sp.project.as_deref(), Some(p.id.as_str()));
    assert!(sp.title.contains("ci pipeline of shop"), "{}", sp.title);
    assert!(sp.lines.iter().any(|l| l.starts_with("3. test: npm test")), "{:?}", sp.lines);
    assert!(sp.lines.iter().any(|l| l == "It deploys."));
    assert!(matches!(super::gate(&e, &json!({"projectId": p.id, "pipeline": "x"})), ToolGate::Refuse(_)));
    // Through the authority: an agent's call asks.
    let g = crate::authority::with_caller(crate::authority::Caller::agent(), || crate::authority::tool_gate(&e, "pipeline_run", &json!({"projectId": p.id, "pipeline": "nightly"})));
    assert!(matches!(g, ToolGate::Ask(_)));
    done(e, tmp);
}

#[test]
fn triggers_fire_on_change_and_once_a_day() {
    assert!(!triggers::head_moved(None, "abc"), "the first look only remembers");
    assert!(!triggers::head_moved(Some("abc"), "abc"));
    assert!(triggers::head_moved(Some("abc"), "def"));
    assert!(!triggers::worktrees_grew(None, 3));
    assert!(triggers::worktrees_grew(Some(1), 2));
    assert!(!triggers::worktrees_grew(Some(2), 1), "removing one is no trigger");
    assert_eq!(triggers::worktree_count("worktree /a\nHEAD x\nbranch y\n\nworktree /b\nHEAD z\n"), 2);
    let at = file::parse_hhmm("02:00").unwrap();
    assert!(!triggers::schedule_due(at, 119, 10, None), "before its time");
    assert!(triggers::schedule_due(at, 120, 10, None));
    assert!(triggers::schedule_due(at, 150, 10, Some(9)));
    assert!(!triggers::schedule_due(at, 150, 10, Some(10)), "once a day");
    assert!(!triggers::schedule_due(at, 200, 10, None), "an hour late is skipped");
    assert_eq!(file::parse_hhmm("23:59"), Some(23 * 60 + 59));
    assert_eq!(file::parse_hhmm("24:00"), None);
    let (day, min) = triggers::local_now();
    assert!(day > 19_000 && min < 1440);
}

#[test]
fn uninstall_with_delete_empties_its_tables() {
    let (e, tmp) = engine("tables");
    crate::packages::install(&e, "pipelines", None).unwrap();
    let p = project(&e, &tmp);
    run::create(&e, &p, &pipeline(&[Step::new("test")]), "manual").unwrap();
    crate::packages::uninstall(&e, "pipelines", true).unwrap();
    let n: i64 = e.store.with(|c| c.query_row("SELECT count(*) FROM pipeline_runs", [], |r| r.get(0))).unwrap();
    assert_eq!(n, 0);
    done(e, tmp);
}

#[cfg(unix)]
#[test]
fn command_steps_get_vault_values_that_never_reach_the_stored_log() {
    let (e, tmp) = engine("vault");
    crate::packages::install(&e, "pipelines", None).unwrap();
    crate::packages::config_set(&e, crate::packages::get("pipelines").unwrap(), None, &json!({"runner": "local"}), None, false).unwrap();
    let p = project(&e, &tmp);
    let value = "pl-Secret-9f8e7d6c5b4a3";
    e.vault.set(&format!("project:{}", p.id), &p.run_env, "API_SECRET", value).unwrap();
    // The command gets the value in its environment (never in its command line), prints it whole, at the end of a
    // line without a newline, and the step's environment name.
    let cmd = "printf %s \"$API_SECRET\" > got.txt; echo \"got=$API_SECRET env=$FORGE_ENV\"; printf 'tail %s' \"$API_SECRET\"";
    let pl = pipeline(&[Step { kind: "test".into(), command: Some(cmd.into()), ..Default::default() }]);
    let id = run::create(&e, &p, &pl, "manual").unwrap();
    assert_eq!(run::execute(&e, &p, &pl, &id, &run::ProjectRunner), "ok");
    assert_eq!(std::fs::read_to_string(std::path::Path::new(&p.path).join("got.txt")).unwrap(), value, "the value is in the process environment");
    let stored = std::fs::read_to_string(run::log_path(&e, &p.id, &id)).unwrap();
    assert!(!stored.contains(value) && !stored.contains("pl-Secret"), "{stored}");
    assert!(stored.contains("got=[API_SECRET]") && stored.contains("tail [API_SECRET]"), "{stored}");
    assert!(stored.contains(&format!("env={}", p.run_env)), "{stored}");
    // A value cut between two writes is still hidden: only whole lines are stored.
    let mut buf: Vec<u8> = vec![];
    {
        let mut w = run::Redacting::new(&mut buf, vec![("API_SECRET".into(), value.into())]);
        w.write_all(b"one pl-Secret-9f8e").unwrap();
        w.flush().unwrap();
        w.write_all(b"7d6c5b4a3 two\nlast pl-Secret-9f8e7d6c5b4a3").unwrap();
    }
    assert_eq!(String::from_utf8(buf).unwrap(), "one [API_SECRET] two\nlast [API_SECRET]");
    done(e, tmp);
}
