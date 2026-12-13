use super::connect::{self, ClaudeHome, Homes};
use super::launch::{self, LaunchReq, Launched, Launcher, RunState, Tool};
use super::*;
use crate::authority::{Caller, ToolGate, with_caller};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

fn engine(tag: &str) -> (Engine, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("forge-agents-{tag}-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    (e, tmp)
}

fn done(e: Engine, tmp: PathBuf) {
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

fn project(e: &Engine, tmp: &Path, name: &str) -> crate::store::Project {
    let repo = tmp.join(name);
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("package.json"), r#"{"scripts":{"dev":"node s.js"}}"#).unwrap();
    e.add_project(&repo.to_string_lossy()).unwrap()
}

/// Records what it was asked to start; every thread is in `state`.
#[derive(Default)]
struct Mock {
    launched: Mutex<Vec<LaunchReq>>,
    state: Mutex<Option<RunState>>,
    fail: bool,
    /// T3 Code can be reached (Claude Code never, here).
    t3_here: bool,
}

impl Launcher for Mock {
    fn available(&self, _e: &Engine, tool: Tool) -> Result<String, String> {
        match tool {
            Tool::T3 if self.t3_here => Ok("T3 Code at http://127.0.0.1:3773 through its own `t3` CLI".into()),
            _ => Err(format!("{} isn't on this computer.", tool.label())),
        }
    }
    fn launch(&self, _e: &Engine, r: &LaunchReq) -> Result<Launched, String> {
        if self.fail {
            return Err("boom".into());
        }
        let mut g = self.launched.lock().unwrap();
        g.push(r.clone());
        Ok(Launched { thread: format!("t-{}", g.len()), link: Some(format!("https://app.t3.codes/threads/x/t-{}", g.len())) })
    }
    fn status(&self, _e: &Engine, _tool: Tool, _thread: &str) -> Option<RunState> {
        *self.state.lock().unwrap()
    }
}

fn set_cfg(e: &Engine, values: Value) {
    let p = crate::packages::get("agents").unwrap();
    crate::packages::config_set(e, p, None, &values, None, false).unwrap();
}

// connect ------------------------------------------------------------------------------------------------------------------

#[test]
fn json_set_changes_only_the_member() {
    let text = "{\n  \"zeta\": 1,\n  \"mcpServers\": {\n    \"other\": {\"command\": \"x\"}\n  },\n  \"alpha\": [1, 2]\n}\n";
    let out = connect::json_set(text, &["mcpServers", "forge"], &json!({"command": "forge", "args": ["mcp"]})).unwrap();
    // Order and the other members stay as written.
    assert!(out.find("\"zeta\"").unwrap() < out.find("\"mcpServers\"").unwrap() && out.find("\"mcpServers\"").unwrap() < out.find("\"alpha\"").unwrap(), "{out}");
    assert!(out.contains("\"other\": {\"command\": \"x\"}"), "{out}");
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["mcpServers"]["forge"]["args"], json!(["mcp"]));
    // Replaced again in place: same result twice.
    let again = connect::json_set(&out, &["mcpServers", "forge"], &json!({"command": "forge2"})).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&again).unwrap()["mcpServers"]["forge"], json!({"command": "forge2"}));
    // A missing parent, an empty object, an empty file, strings with braces.
    let o = connect::json_set("{\"a\": \"}{\\\"\"}", &["mcpServers", "forge"], &json!(1)).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&o).unwrap(), json!({"a": "}{\"", "mcpServers": {"forge": 1}}));
    assert_eq!(serde_json::from_str::<Value>(&connect::json_set("{}", &["hooks"], &json!({"x": 1})).unwrap()).unwrap(), json!({"hooks": {"x": 1}}));
    assert_eq!(serde_json::from_str::<Value>(&connect::json_set("", &["a", "b"], &json!(true)).unwrap()).unwrap(), json!({"a": {"b": true}}));
    assert!(connect::json_set("not json", &["a"], &json!(1)).is_err());
    assert!(connect::json_set("[1]", &["a"], &json!(1)).is_err());
}

#[test]
fn claude_connect_previews_writes_backs_up_and_undoes() {
    let tmp = std::env::temp_dir().join(format!("forge-connect-{}", crate::vault::random_hex(4)));
    let home = tmp.join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    let before_json = "{\n  \"numStartups\": 3,\n  \"projects\": {}\n}\n";
    std::fs::write(home.join(".claude.json"), before_json).unwrap();
    let before_settings = r#"{"model": "opus", "hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": "mine"}]}]}}"#;
    std::fs::write(home.join(".claude/settings.json"), before_settings).unwrap();
    let homes = Homes::under(&home, None, None, None);

    let plan = connect::plan_claude(&homes, "/opt/forge");
    assert!(!plan.connected);
    assert_eq!(plan.changes.len(), 4, "{:?}", plan.changes.iter().map(|c| &c.what).collect::<Vec<_>>());
    let backups = tmp.join("backups");
    let r = connect::apply(&plan, &backups).unwrap();
    assert_eq!(r["written"].as_array().unwrap().len(), 4);
    assert!(home.join(".claude/skills/forge-agents/SKILL.md").is_file(), "the agents skill comes with it");
    let cj: Value = serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(cj["mcpServers"]["forge"], json!({"type": "stdio", "command": "/opt/forge", "args": ["mcp"]}));
    assert_eq!(cj["numStartups"], 3);
    let st: Value = serde_json::from_str(&std::fs::read_to_string(home.join(".claude/settings.json")).unwrap()).unwrap();
    assert_eq!(st["model"], "opus");
    let starts = st["hooks"]["SessionStart"].as_array().unwrap();
    assert!(starts.iter().any(|g| g["hooks"][0]["command"] == "mine"), "the person's hook stays");
    assert!(starts.iter().any(|g| g["hooks"][0]["args"] == json!(["hook", "prompt"])));
    assert_eq!(st["hooks"]["PreToolUse"][0]["hooks"][0]["args"], json!(["hook", "guard-env"]));
    assert!(home.join(".claude/skills/forge-share/SKILL.md").is_file());
    assert!(connect::claude_connected(&ClaudeHome::of(&home, None)));

    // Connected: nothing more to write.
    let again = connect::plan_claude(&homes, "/opt/forge");
    assert!(again.connected && again.changes.is_empty(), "{:?}", again.notes);
    // A new forge path: only the server and hooks change.
    assert_eq!(connect::plan_claude(&homes, "/usr/bin/forge").changes.len(), 2);

    // Undo puts every file back (and removes what it created).
    connect::undo(Path::new(r["backup"].as_str().unwrap())).unwrap();
    assert_eq!(std::fs::read_to_string(home.join(".claude.json")).unwrap(), before_json);
    assert_eq!(std::fs::read_to_string(home.join(".claude/settings.json")).unwrap(), before_settings);
    assert!(!home.join(".claude/skills/forge-share/SKILL.md").exists());

    // The forge plugin enabled: nothing to write. A settings file that isn't JSON: left alone with a note.
    std::fs::write(home.join(".claude/settings.json"), r#"{"enabledPlugins": {"forge@forge-local": true}}"#).unwrap();
    let p = connect::plan_claude(&homes, "/opt/forge");
    assert!(p.changes.is_empty() && p.notes[0].contains("plugin"), "{:?}", p.notes);
    std::fs::write(home.join(".claude/settings.json"), "{oops").unwrap();
    let p = connect::plan_claude(&homes, "/opt/forge");
    assert!(p.notes.iter().any(|n| n.contains("left it alone")) && p.changes.iter().all(|c| !c.path.ends_with("settings.json")));

    // $CLAUDE_CONFIG_DIR: everything inside that folder.
    let cfg = tmp.join("cfgdir");
    let p = connect::plan_claude(&Homes::under(&home, Some(cfg.clone()), None, None), "/opt/forge");
    assert!(p.changes.iter().all(|c| c.path.starts_with(&cfg)), "{:?}", p.changes.iter().map(|c| &c.path).collect::<Vec<_>>());
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn t3_connect_covers_its_provider_homes() {
    let tmp = std::env::temp_dir().join(format!("forge-t3c-{}", crate::vault::random_hex(4)));
    let home = tmp.join("home");
    let homes = Homes::under(&home, None, None, None);
    assert!(connect::plan_t3(&homes, "forge").unwrap_err().contains("isn't set up"));
    std::fs::create_dir_all(home.join(".t3/userdata")).unwrap();
    std::fs::write(
        home.join(".t3/userdata/settings.json"),
        r#"{"providerInstances": {"claudeAgent_2": {"driver": "claudeAgent", "displayName": "Personal", "config": {"homePath": "~/.claude_personal"}}, "codex": {"driver": "codex"}, "off": {"driver": "claudeAgent", "enabled": false, "config": {"homePath": "~/nope"}}}}"#,
    )
    .unwrap();
    let plan = connect::plan_t3(&homes, "forge").unwrap();
    let paths: Vec<&PathBuf> = plan.changes.iter().map(|c| &c.path).collect();
    assert!(paths.contains(&&home.join(".claude.json")), "the built-in instance's default home: {paths:?}");
    assert!(paths.contains(&&home.join(".claude_personal/.claude.json")), "{paths:?}");
    assert!(paths.contains(&&home.join(".codex/config.toml")), "{paths:?}");
    assert!(!paths.iter().any(|p| p.starts_with(home.join("nope"))), "a switched-off instance is left out");
    connect::apply(&plan, &tmp.join("b")).unwrap();
    let toml = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(toml.contains("[mcp_servers.forge]\ncommand = 'forge'\nargs = [\"mcp\"]"), "{toml}");
    assert!(connect::plan_t3(&homes, "forge").unwrap().connected);
    assert_eq!(connect::status(&homes)["t3"]["connected"], true);
    // An existing table is the person's.
    assert_eq!(connect::codex_with_forge("[mcp_servers.forge]\ncommand = \"x\"\n", "forge"), None);
    let _ = std::fs::remove_dir_all(tmp);
}

// launch ----------------------------------------------------------------------------------------------------------------------

#[test]
fn launch_arguments_and_answers() {
    let r = LaunchReq { job: "aj-1".into(), tool: Some(Tool::T3), dir: PathBuf::from("/p"), title: "Fix it".into(), brief: "b".into(), model: Some("claude-opus-5-5".into()), effort: Some("high".into()), provider: Some("claudeAgent".into()), worktree: Some("main".into()), branch: Some("forge/x".into()) };
    let a = launch::t3_args(&r);
    assert_eq!(&a[..5], ["thread", "start", "--json", "--title", "Fix it"]);
    for pair in [["--provider", "claudeAgent"], ["--model", "claude-opus-5-5"], ["--option", "effort=high"], ["--worktree", "main"], ["--branch", "forge/x"]] {
        assert!(a.windows(2).any(|w| w == pair), "{a:?}");
    }
    assert_eq!(a.last().unwrap(), "-");
    // A model without a provider is left out (T3 needs both).
    let a = launch::t3_args(&LaunchReq { provider: None, ..r.clone() });
    assert!(!a.contains(&"--model".to_string()));
    let c = launch::claude_args(&r, None);
    assert!(c.windows(2).any(|w| w == ["--effort", "high"]) && c.contains(&"-p".to_string()));
    assert!(c.windows(2).any(|w| w == ["--allowedTools", launch::CLAUDE_FORGE_TOOLS]), "Forge's tools answer without a prompt: {c:?}");
    assert!(!c.contains(&"--mcp-config".to_string()));
    let c = launch::claude_args(&r, Some(r#"{"mcpServers":{"forge":{}}}"#));
    assert!(c.windows(2).any(|w| w[0] == "--mcp-config" && w[1].contains("forge")), "{c:?}");
    // T3: a folder it doesn't know (its real words), the reach test, the reach words.
    assert!(launch::t3_needs_project("No T3 Code project matches '/home/me/shop'. Pass a project id or a path inside a project."));
    assert!(!launch::t3_needs_project("Error: DesktopAppUnreachable"));
    assert!(launch::t3_probe_answer(0, "[]").is_ok());
    assert!(launch::t3_probe_answer(1, "No T3 Code project matches '/x'.").is_ok(), "the server answered");
    assert!(launch::t3_probe_answer(1, "Error: DesktopAppUnreachable").unwrap_err().contains("isn't running"));
    let mut t3 = launch::T3::default();
    assert!(launch::t3_reach(&t3).unwrap_err().contains("isn't on this computer"));
    t3.cli = Some("/home/me/.t3/wsl-runtime/x/t3".into());
    assert!(launch::t3_reach(&t3).unwrap_err().contains("isn't running"));
    (t3.server_up, t3.server, t3.version, t3.cli_from) = (true, Some("http://127.0.0.1:3773".into()), Some("0.1.16".into()), Some("T3 runtime".into()));
    let how = launch::t3_reach(&t3).unwrap();
    assert!(how.contains("0.1.16") && how.contains("127.0.0.1:3773") && how.contains("`t3` CLI"), "{how}");

    assert_eq!(launch::t3_started(r#"{"threadId":"abc-123","link":"https://app.t3.codes/threads/e/abc-123"}"#).unwrap().thread, "abc-123");
    assert_eq!(launch::t3_started("starting...\nf3e5982a-1b00-469c\n").unwrap().thread, "f3e5982a-1b00-469c");
    assert_eq!(launch::t3_started("error"), None);
    assert_eq!(launch::t3_state(&json!({"status": "running"})), Some(RunState::Running));
    assert_eq!(launch::t3_state(&json!({"status": "running", "waitingForInput": true})), Some(RunState::Waiting));
    assert_eq!(launch::t3_state(&json!({"thread": {"status": "idle", "settled": true}})), Some(RunState::Done));
    assert_eq!(launch::t3_state(&json!({"status": "error"})), Some(RunState::Failed));
    assert_eq!(launch::claude_result(r#"{"type":"result","is_error":false,"session_id":"s1"}"#), Some((Some("s1".into()), false)));
    assert!(launch::t3_error("x\nError: DesktopAppUnreachable").contains("isn't running"));
    assert_eq!(launch::server_of(r#"{"port":3773,"origin":"http://evil.example"}"#), Some(("http://127.0.0.1:3773".into(), 3773)));
}

#[test]
fn claude_runs_with_the_persons_own_home_that_has_forge() {
    let tmp = std::env::temp_dir().join(format!("forge-crh-{}", crate::vault::random_hex(4)));
    let home = tmp.join("home");
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    std::fs::write(home.join(".claude.json"), "{}").unwrap();
    let personal = home.join(".claude_personal");
    std::fs::create_dir_all(&personal).unwrap();
    // Nothing has Forge: $CLAUDE_CONFIG_DIR first (it exists), Forge's server added for the run.
    let h = Homes::under(&home, Some(personal.clone()), None, None);
    let (c, cfg, on) = launch::claude_run_home(&h);
    assert_eq!((c.dir.clone(), cfg.clone(), on), (personal.clone(), Some(personal.clone()), false));
    // No $CLAUDE_CONFIG_DIR: the default home, run without the variable.
    let plain = Homes::under(&home, None, None, None);
    assert_eq!(launch::claude_run_home(&plain).1, None);
    // A T3 provider's home that has Forge wins over the default one without it.
    let t3cl = home.join(".claude-t3");
    std::fs::create_dir_all(&t3cl).unwrap();
    std::fs::write(t3cl.join(".claude.json"), r#"{"mcpServers": {"forge": {"command": "forge"}}}"#).unwrap();
    std::fs::create_dir_all(home.join(".t3/userdata")).unwrap();
    std::fs::write(home.join(".t3/userdata/settings.json"), r#"{"providerInstances": {"claudeAgent_2": {"driver": "claudeAgent", "config": {"homePath": "~/.claude-t3"}}}}"#).unwrap();
    let (c, cfg, on) = launch::claude_run_home(&plain);
    assert_eq!((c.dir, cfg, on), (t3cl.clone(), Some(t3cl), true));
    // The default home connected: that one, without CLAUDE_CONFIG_DIR.
    std::fs::write(home.join(".claude.json"), r#"{"mcpServers": {"forge": {"command": "forge"}}}"#).unwrap();
    let (c, cfg, on) = launch::claude_run_home(&plain);
    assert_eq!((c.json, cfg, on), (home.join(".claude.json"), None, true));
    let _ = std::fs::remove_dir_all(tmp);
}

// jobs ------------------------------------------------------------------------------------------------------------------------

#[test]
fn jobs_follow_the_workflow_settings_and_limits() {
    let (e, tmp) = engine("jobs");
    let p = project(&e, &tmp, "shop");
    let job = || AgentJob::new(JobKind::Qa, Some(&p.id), "Review the cart", "Look at the cart.");
    assert!(request_agent(&e, job()).unwrap_err().contains("not installed"));
    crate::packages::install(&e, "agents", None).unwrap();
    let mock = Arc::new(Mock::default());
    launch::set_launcher(&e, mock.clone());

    // No tool chosen: a manual job (the brief to copy), nothing started.
    let j = request_agent(&e, job()).unwrap();
    assert_eq!((j["status"].as_str(), j["tool"].as_str()), (Some("manual"), None));
    assert!(mock.launched.lock().unwrap().is_empty());

    set_cfg(&e, json!({"preferred": "t3", "agent_for": {"crash_fix": "claude-code"}, "model_for": {"qa": "claude-opus-5-5"}, "effort_for": {"qa": "high"}, "max_agents_per_project": 1, "t3_provider": "claudeAgent"}));
    let j = request_agent(&e, job()).unwrap();
    assert_eq!(j["status"], "running", "{j}");
    assert_eq!((j["tool"].as_str(), j["model"].as_str(), j["effort"].as_str()), (Some("t3"), Some("claude-opus-5-5"), Some("high")));
    assert!(j["link"].as_str().unwrap().starts_with("https://"));
    {
        let l = mock.launched.lock().unwrap();
        assert_eq!(l[0].provider.as_deref(), Some("claudeAgent"));
        assert!(l[0].brief.contains("Never merge into a base branch") && l[0].brief.contains("Never deploy to production"));
        assert!(l[0].worktree.is_none(), "QA works where the project is");
    }
    // The limit: the next one waits.
    let mut fix = AgentJob::new(JobKind::CrashFix, Some(&p.id), "Fix api", "The api crashed. Key: sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789");
    fix.worktree = Some("main".into());
    let q = request_agent(&e, fix).unwrap();
    assert_eq!((q["status"].as_str(), q["tool"].as_str()), (Some("queued"), Some("claude-code")));
    assert!(q["branch"].as_str().unwrap().starts_with("forge/crash-fix-fix-api-"));
    assert!(!q["brief"].as_str().unwrap().contains("abcdefghijklmnopqrstuvwxyz0123456789"), "secrets never reach a brief");

    // The first finishes: the queued one starts.
    *mock.state.lock().unwrap() = Some(RunState::Done);
    jobs::tick(&e);
    assert_eq!(jobs::get(&e, j["id"].as_str().unwrap()).unwrap()["status"], "done");
    let q2 = jobs::get(&e, q["id"].as_str().unwrap()).unwrap();
    assert_eq!(q2["status"], "running", "{q2}");
    assert_eq!(mock.launched.lock().unwrap()[1].worktree.as_deref(), Some("main"));
    let b = mock.launched.lock().unwrap()[1].brief.clone();
    assert!(b.contains("Forge couldn't make a worktree") && b.contains("git worktree add -b forge/crash-fix-"), "no worktrees package: the brief asks for one: {b}");

    // The timeline has it all, newest first.
    let tl = timeline::list(&e, Some(&p.id), 50);
    let lines: Vec<&str> = tl.iter().filter_map(|x| x["what"].as_str()).collect();
    assert!(lines.iter().any(|l| l.starts_with("Asked T3 Code to review (QA)")), "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("Queued for Claude Code")), "{lines:?}");
    assert!(lines.iter().any(|l| l.starts_with("Finished: Review the cart")), "{lines:?}");

    // Cancel; a failing launcher marks it failed and says why.
    jobs::cancel(&e, q["id"].as_str().unwrap()).unwrap();
    assert_eq!(jobs::get(&e, q["id"].as_str().unwrap()).unwrap()["status"], "cancelled");
    launch::set_launcher(&e, Arc::new(Mock { fail: true, ..Default::default() }));
    let f = request_agent(&e, job()).unwrap();
    assert_eq!((f["status"].as_str(), f["error"].as_str()), (Some("failed"), Some("boom")));
    done(e, tmp);
}

#[test]
fn package_setup_starts_an_agent_and_records_its_thread() {
    let (e, tmp) = engine("setup");
    crate::packages::install(&e, "agents", None).unwrap();
    let mock = Arc::new(Mock::default());
    launch::set_launcher(&e, mock.clone());
    // No agent for setups yet: only the checklist.
    crate::packages::install(&e, "worktrees", None).unwrap();
    assert!(mock.launched.lock().unwrap().is_empty());
    assert!(crate::packages::setup::request(&e, "worktrees")["thread"].is_null());
    crate::packages::uninstall(&e, "worktrees", true).unwrap();

    set_cfg(&e, json!({"preferred": "claude-code"}));
    crate::packages::install(&e, "worktrees", None).unwrap();
    let l = mock.launched.lock().unwrap().clone();
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].tool, Some(Tool::Claude));
    assert!(l[0].brief.contains("package_doc") && l[0].brief.contains("- [ ]"), "{}", l[0].brief);
    let req = crate::packages::setup::request(&e, "worktrees");
    assert_eq!(req["thread"], "https://app.t3.codes/threads/x/t-1");
    let j = &jobs::list(&e, None, None, 10)[0];
    assert_eq!((j["kind"].as_str(), j["package"].as_str()), (Some("setup"), Some("worktrees")));
    done(e, tmp);
}

#[test]
fn set_up_with_a_picked_agent_from_the_window() {
    let (e, tmp) = engine("pick");
    crate::packages::install(&e, "agents", None).unwrap();
    let mock = Arc::new(Mock { t3_here: true, ..Default::default() });
    launch::set_launcher(&e, mock.clone());
    let route = |m: tiny_http::Method, path: &str, b: Value| {
        let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        with_caller(Caller::Window, || crate::api::route(&e, &m, &seg, &BTreeMap::new(), &b))
    };
    // The window sees which tool it can start, and why not the other.
    let v = route(tiny_http::Method::Get, "/api/agents", json!({})).unwrap();
    assert_eq!((v["reach"]["t3"]["available"].as_bool(), v["reach"]["claude"]["available"].as_bool()), (Some(true), Some(false)));
    assert!(v["reach"]["claude"]["why"].as_str().unwrap().contains("isn't on this computer"));
    // Test: reaches it, starts nothing.
    let r = route(tiny_http::Method::Post, "/api/agents/test/t3", json!({})).unwrap();
    assert_eq!((r["ok"].as_bool(), mock.launched.lock().unwrap().len()), (Some(true), 0));
    assert_eq!(route(tiny_http::Method::Post, "/api/agents/test/claude-code", json!({})).unwrap()["ok"], false);
    let seg = ["api", "agents", "test", "t3"];
    assert_eq!(crate::api::route(&e, &tiny_http::Method::Post, &seg, &BTreeMap::new(), &json!({})).unwrap_err().0, 403, "the person's");

    // No tool for setups: the install leaves the setup open, nobody on it.
    crate::packages::install(&e, "worktrees", None).unwrap();
    let req = crate::packages::setup::request(&e, "worktrees");
    assert!(req["job"].is_null() && mock.launched.lock().unwrap().is_empty());
    // "Set up with T3 Code": a setup job with T3, its thread on the setup, its state live on the package.
    let seg = ["api", "packages", "worktrees", "setup", "agent"];
    assert!(crate::authority::person_only(&tiny_http::Method::Post, &seg, &BTreeMap::new()), "the person's");
    let j = route(tiny_http::Method::Post, "/api/packages/worktrees/setup/agent", json!({"tool": "t3"})).unwrap();
    assert_eq!((j["tool"].as_str(), j["status"].as_str(), j["kind"].as_str()), (Some("t3"), Some("running"), Some("setup")));
    let l = mock.launched.lock().unwrap().clone();
    assert_eq!((l.len(), l[0].tool), (1, Some(Tool::T3)));
    assert!(l[0].brief.contains("package_doc"), "{}", l[0].brief);
    let pk = route(tiny_http::Method::Get, "/api/packages/worktrees", json!({})).unwrap();
    assert_eq!((pk["status"].as_str(), pk["setup"]["job"]["status"].as_str(), pk["setup"]["job"]["tool"].as_str()), (Some("setting-up"), Some("running"), Some("t3")));
    assert_eq!(pk["setup"]["job"]["link"], "https://app.t3.codes/threads/x/t-1");
    // Asked again while it runs: the same job, nothing more started.
    let again = route(tiny_http::Method::Post, "/api/packages/worktrees/setup/agent", json!({"tool": "claude-code"})).unwrap();
    assert_eq!((again["id"].clone(), mock.launched.lock().unwrap().len()), (j["id"].clone(), 1));
    assert!(route(tiny_http::Method::Post, "/api/packages/worktrees/setup/agent", json!({"tool": "vim"})).is_err());

    // A manual job started with the tool the person picks; a model chosen for another tool is left out.
    set_cfg(&e, json!({"agent_for": {"qa": "t3"}, "model_for": {"qa": "gpt-9"}}));
    *mock.state.lock().unwrap() = None;
    let m = route(tiny_http::Method::Post, "/api/agents/jobs", json!({"kind": "qa", "title": "Look", "brief": "Look.", "tool": "claude-code"})).unwrap();
    assert_eq!((m["tool"].as_str(), m["model"].as_str()), (Some("claude-code"), None));
    set_cfg(&e, json!({"agent_for": {"qa": "none"}, "max_agents_per_project": 9}));
    let m = route(tiny_http::Method::Post, "/api/agents/jobs", json!({"kind": "qa", "title": "Look again", "brief": "Look."})).unwrap();
    assert_eq!(m["status"], "manual");
    let id = m["id"].as_str().unwrap();
    let s = route(tiny_http::Method::Post, &format!("/api/agents/jobs/{id}/start"), json!({"tool": "t3"})).unwrap();
    assert_eq!((s["tool"].as_str(), s["status"].as_str()), (Some("t3"), Some("running")));
    assert_eq!(route(tiny_http::Method::Get, &format!("/api/agents/jobs/{id}"), json!({})).unwrap()["thread"], s["thread"]);
    assert!(route(tiny_http::Method::Post, &format!("/api/agents/jobs/{id}/start"), json!({"tool": "emacs"})).is_err());
    done(e, tmp);
}

// MCP and routes ------------------------------------------------------------------------------------------------------------------

#[test]
fn tools_are_gated_grouped_and_asked() {
    let (e, tmp) = engine("mcp");
    let p = project(&e, &tmp, "shop");
    let names = |v: Vec<Value>| v.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect::<Vec<_>>();
    assert!(with_caller(Caller::agent(), || crate::mcp::call(&e, "agent_jobs", &json!({}))).unwrap_err().contains("not installed"));
    crate::packages::install(&e, "agents", None).unwrap();
    // Not in the small default list; behind `more`, under the package's title.
    let listed = names(crate::mcp::listed(&e));
    assert!(!listed.iter().any(|n| n == "agent_jobs" || n == "agent_job" || n == "activity"));
    let more = with_caller(Caller::agent(), || crate::mcp::call(&e, "more", &json!({}))).unwrap();
    let topic = more["topics"].as_array().unwrap().iter().find(|t| t["topic"] == "Agents").expect("an Agents topic");
    assert_eq!(names(topic["tools"].as_array().unwrap().clone()).len(), 3);
    // Reads are free, starting a job asks the person.
    let r = with_caller(Caller::agent(), || crate::mcp::call(&e, "agent_jobs", &json!({"projectId": p.id}))).unwrap();
    assert_eq!(r["jobs"], json!([]));
    let a = json!({"kind": "qa", "projectId": p.id, "title": "Review", "brief": "Look."});
    match with_caller(Caller::agent(), || crate::authority::tool_gate(&e, "agent_job", &a)) {
        ToolGate::Ask(sp) => assert!(sp.title.contains("review (QA)") && sp.title.contains("shop"), "{}", sp.title),
        _ => panic!("agent_job must ask"),
    }
    assert!(matches!(with_caller(Caller::agent(), || crate::authority::tool_gate(&e, "agent_job", &json!({"kind": "nope"}))), ToolGate::Refuse(_)));
    // The person's call runs it.
    let j = with_caller(Caller::Window, || crate::mcp::call(&e, "agent_job", &a)).unwrap();
    assert_eq!((j["status"].as_str(), j["source"].as_str()), (Some("manual"), Some("person")));
    let acts = with_caller(Caller::agent(), || crate::mcp::call(&e, "activity", &json!({"projectId": p.id}))).unwrap();
    assert_eq!(acts["activity"].as_array().unwrap().len(), 1);
    done(e, tmp);
}

#[test]
fn routes_connect_only_for_the_person_and_into_the_test_home() {
    let (e, tmp) = engine("routes");
    crate::packages::install(&e, "agents", None).unwrap();
    let route = |m: tiny_http::Method, path: &str, b: Value| {
        let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        crate::api::route(&e, &m, &seg, &BTreeMap::new(), &b)
    };
    let v = route(tiny_http::Method::Get, "/api/agents", json!({})).unwrap();
    assert_eq!(v["connect"]["claude"]["connected"], false);
    let plan = route(tiny_http::Method::Get, "/api/agents/connect/claude", json!({})).unwrap();
    assert_eq!(plan["changes"].as_array().unwrap().len(), 4);
    assert!(plan["changes"][0]["path"].as_str().unwrap().starts_with(e.data.to_str().unwrap()), "tests never touch the real home");
    assert_eq!(route(tiny_http::Method::Post, "/api/agents/connect/claude", json!({})).unwrap_err().0, 403);
    let r = with_caller(Caller::Window, || route(tiny_http::Method::Post, "/api/agents/connect/claude", json!({}))).unwrap();
    assert_eq!(r["written"].as_array().unwrap().len(), 4);
    assert_eq!(route(tiny_http::Method::Get, "/api/agents", json!({})).unwrap()["connect"]["claude"]["connected"], true);
    with_caller(Caller::Window, || route(tiny_http::Method::Post, "/api/agents/connect-undo", json!({}))).unwrap();
    assert_eq!(route(tiny_http::Method::Get, "/api/agents", json!({})).unwrap()["connect"]["claude"]["connected"], false);
    assert!(route(tiny_http::Method::Get, "/api/agents/connect/vim", json!({})).is_err());
    done(e, tmp);
}

#[test]
fn workflow_checks_refuse_unknown_kinds_and_values() {
    let (e, tmp) = engine("checks");
    crate::packages::install(&e, "agents", None).unwrap();
    let p = crate::packages::get("agents").unwrap();
    let r = crate::packages::config_set(&e, p, None, &json!({"agent_for": {"qa": "vim"}}), None, true).unwrap();
    assert_eq!(r["status"], "needs-attention");
    let r = crate::packages::config_set(&e, p, None, &json!({"agent_for": {"qa": "t3"}, "effort_for": {"setup": "max"}}), None, true).unwrap();
    assert_eq!(r["status"], "ready", "{r}");
    done(e, tmp);
}

// worktrees for agent jobs ------------------------------------------------------------------------------------------------

fn git(dir: &Path, args: &[&str]) {
    let o = std::process::Command::new("git").arg("-C").arg(dir).args(args).env("GIT_TERMINAL_PROMPT", "0").output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
}

/// A repo `shop` on `main` with one commit, registered (no services), fake instances.
fn git_project(tag: &str) -> (Engine, PathBuf, crate::store::Project) {
    let tmp = std::env::temp_dir().join(format!("forge-agents-{tag}-{}", crate::vault::random_hex(4)));
    let repo = tmp.join("shop");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    for (k, v) in [("user.name", "Test"), ("user.email", "t@example.com"), ("commit.gpgsign", "false")] {
        git(&repo, &["config", k, v]);
    }
    std::fs::write(repo.join("README"), "hi\n").unwrap();
    git(&repo, &["add", "README"]);
    git(&repo, &["commit", "-q", "--no-verify", "-m", "first"]);
    let mut e = Engine::open(tmp.join("d")).unwrap();
    crate::instances::fake::Fake::install(&mut e);
    let p = e.add_project_with(&repo.to_string_lossy(), crate::engine::AddOpts { group: None, index: false }).unwrap();
    for s in e.store.services(Some(&p.id)) {
        e.store.delete_service(&s.id).unwrap();
    }
    (e, tmp, p)
}

#[test]
fn a_claude_code_job_works_in_its_own_forge_worktree() {
    let (e, tmp, p) = git_project("cwt");
    crate::packages::install(&e, "agents", None).unwrap();
    crate::packages::install(&e, "worktrees", None).unwrap();
    let mock = Arc::new(Mock::default());
    launch::set_launcher(&e, mock.clone());
    set_cfg(&e, json!({"preferred": "claude-code", "max_agents_per_project": 5}));
    let j = request_agent(&e, AgentJob::new(JobKind::CrashFix, Some(&p.id), "Fix api", "The api crashed.")).unwrap();
    assert_eq!(j["status"], "running", "{j}");
    let l = mock.launched.lock().unwrap().clone();
    let items = crate::packages::worktrees::core::items(&e, Some(&p.id));
    let wt = items.iter().find(|w| w.branch.as_deref() == j["branch"].as_str()).expect("a Forge worktree on the job's branch");
    let owner = format!("claude:{}", j["id"].as_str().unwrap());
    assert_eq!((wt.owner.as_str(), wt.owner_kind.as_str(), wt.origin.as_str()), (owner.as_str(), "thread", "forge"));
    assert_eq!(wt.base.as_deref(), Some("main"), "from the branch the project is on, not the dev base");
    assert_eq!(crate::instances::norm(&l[0].dir), wt.path, "claude -p starts in the worktree");
    assert!(l[0].brief.starts_with("## Where you work (from Forge)") && l[0].brief.contains(&wt.path), "{}", l[0].brief);
    done(e, tmp);
}

/// T3 Code makes the worktree itself (as `t3 thread start --worktree B --branch X` does).
struct T3Mock {
    repo: PathBuf,
    at: PathBuf,
}

impl Launcher for T3Mock {
    fn launch(&self, _e: &Engine, r: &LaunchReq) -> Result<Launched, String> {
        git(&self.repo, &["worktree", "add", "-q", "-b", r.branch.as_deref().unwrap(), &self.at.to_string_lossy(), r.worktree.as_deref().unwrap()]);
        Ok(Launched { thread: "thread-t3-1".into(), link: None })
    }
    fn status(&self, _e: &Engine, _tool: Tool, _thread: &str) -> Option<RunState> {
        None
    }
}

#[test]
fn a_t3_jobs_worktree_shows_in_forge_with_its_thread() {
    let (e, tmp, p) = git_project("t3wt");
    crate::packages::install(&e, "agents", None).unwrap();
    crate::packages::install(&e, "worktrees", None).unwrap();
    let at = tmp.join(".t3/worktrees/shop/t3-0011aabb-1122334455667788");
    launch::set_launcher(&e, Arc::new(T3Mock { repo: PathBuf::from(&p.path), at: at.clone() }));
    set_cfg(&e, json!({"preferred": "t3", "max_agents_per_project": 5}));
    let j = request_agent(&e, AgentJob::new(JobKind::CrashFix, Some(&p.id), "Fix api", "The api crashed.")).unwrap();
    assert_eq!(j["thread"], "thread-t3-1", "{j}");
    let items = crate::packages::worktrees::core::items(&e, Some(&p.id));
    let wt = items.iter().find(|w| w.path == crate::instances::norm(&at)).expect("adopted at once");
    assert_eq!((wt.owner.as_str(), wt.owner_kind.as_str(), wt.source.as_str()), ("thread-t3-1", "thread", "t3"));
    done(e, tmp);
}

// auto_connect and WSL ------------------------------------------------------------------------------------------------------

#[test]
fn auto_connect_fills_missing_entries_and_leaves_the_persons_alone() {
    let (e, tmp) = engine("auto");
    crate::packages::install(&e, "agents", None).unwrap();
    assert_eq!(auto_connect(&e)["off"], true, "off by default");
    set_cfg(&e, json!({"auto_connect": true}));
    let home = e.data.join("home");
    let r = auto_connect(&e);
    assert!(!home.join(".claude.json").exists(), "no Claude Code here: nothing written: {r}");

    // A Claude home appears: connected, backed up first.
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    let r = auto_connect(&e);
    let cj = || -> Value { serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap() };
    assert_eq!(cj()["mcpServers"]["forge"]["command"], "forge", "{r}");
    assert!(home.join(".claude/skills/forge-agents/SKILL.md").is_file());
    assert!(connect::latest_backup(&e.data).is_some());
    assert!(timeline::list(&e, None, 20).iter().any(|x| x["what"].as_str().unwrap().starts_with("Connected Claude Code to Forge on its own")));
    let r = auto_connect(&e);
    assert!(r["tools"][0]["written"].as_array().unwrap().is_empty(), "nothing twice: {r}");

    // The person changed Forge's entry: left as they made it.
    let changed = connect::json_set(&std::fs::read_to_string(home.join(".claude.json")).unwrap(), &["mcpServers", "forge"], &json!({"command": "/my/forge", "args": ["mcp"]})).unwrap();
    std::fs::write(home.join(".claude.json"), &changed).unwrap();
    let r = auto_connect(&e);
    assert_eq!(cj()["mcpServers"]["forge"]["command"], "/my/forge", "{r}");
    assert!(r["tools"][0]["left"].as_array().unwrap().iter().any(|x| x.as_str().unwrap().contains("changed by you")), "{r}");
    // Taken out after Forge wrote it: not put back.
    std::fs::write(home.join(".claude.json"), connect::json_set(&changed, &["mcpServers"], &json!({})).unwrap()).unwrap();
    auto_connect(&e);
    assert!(cj()["mcpServers"].get("forge").is_none());
    done(e, tmp);
}

#[test]
fn connect_reaches_claude_code_across_wsl() {
    let tmp = std::env::temp_dir().join(format!("forge-wslc-{}", crate::vault::random_hex(4)));
    // The engine inside WSL, Claude Code on Windows (/mnt/c/Users/<u>): reached through wsl.exe.
    let users = tmp.join("Users");
    std::fs::create_dir_all(users.join("jo/.claude")).unwrap();
    std::fs::create_dir_all(users.join("Public")).unwrap();
    let forge = "/home/jo/.local/bin/forge";
    let b = connect::windows_bridges(&[users.join("jo"), users.join("Public")], "Ubuntu", forge);
    assert_eq!(b.len(), 1, "only users with a Claude home");
    assert_eq!(b[0].label, "Claude Code on Windows (jo)");
    let mut homes = Homes::under(&tmp.join("home"), None, None, None);
    homes.bridged = b;
    let plan = connect::plan_claude(&homes, forge);
    assert_eq!(plan.changes.iter().filter(|c| c.path.starts_with(users.join("jo"))).count(), 4, "{:?}", plan.changes.iter().map(|c| &c.path).collect::<Vec<_>>());
    connect::apply(&plan, &tmp.join("b")).unwrap();
    let read = |p: PathBuf| -> Value { serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap() };
    assert_eq!(read(users.join("jo/.claude.json"))["mcpServers"]["forge"], json!({"type": "stdio", "command": "wsl.exe", "args": ["-d", "Ubuntu", "--exec", forge, "mcp"]}));
    let st = read(users.join("jo/.claude/settings.json"));
    assert_eq!(st["hooks"]["SessionStart"][0]["hooks"][0]["args"], json!(["-d", "Ubuntu", "--exec", forge, "hook", "prompt"]));
    assert!(connect::plan_claude(&homes, forge).connected, "Forge's wsl.exe hooks are its own: nothing twice");

    // Forge on Windows, Claude Code inside WSL: forge.exe through interop, the home through \\wsl$.
    let w = crate::ext::setup::agent::WslClaude { distro: "Ubuntu".into(), path: "/home/me/.local/bin/claude".into(), home: "/home/me".into(), root: "/mnt/".into() };
    let b = connect::wsl_bridge(&w, Path::new(r"C:\Users\Jo\AppData\Local\Forge\forge.exe")).unwrap();
    assert_eq!(b.cmd, connect::Cmd::exe("/mnt/c/Users/Jo/AppData/Local/Forge/forge.exe"));
    assert_eq!(b.home.json, PathBuf::from(r"\\wsl$\Ubuntu\home\me").join(".claude.json"));
    let _ = std::fs::remove_dir_all(tmp);
}
