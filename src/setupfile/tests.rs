use super::*;
use crate::engine::AddOpts;

const FILE: &str = r#"name = "shop"

[app.web]
run = "python3 -m http.server $PORT"
port = 18101
open = true
needs = ["api"]
values = { GREETING = "hello" }

[app.api]
dir = "api"
run = "./serve.sh"
port = 18102

[job.seed]
run = "mkdir -p out && echo seeded > out/seed.txt"
values = { SEED_SIZE = "10" }

[env.local]
before = ["seed"]
values = { LOG_LEVEL = "debug" }

[env.test]
values = { LOG_LEVEL = "warn" }
app.web.port = 18201
app.web.run = "python3 -m http.server $PORT --bind 127.0.0.1"
app.web.values = { GREETING = "test" }

[env.sandbox]
safety = "shared"

[secret]
API_TOKEN = { apps = ["api"], required = true, note = "calls the shop API" }
"#;

fn tmp(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!("forge-setupfile-{tag}-{}", crate::vault::random_hex(4)))
}

/// An engine with one project `shop` holding `text` as its forge.toml.
fn engine_with(tag: &str, text: &str) -> (Engine, Project, PathBuf) {
    let t = tmp(tag);
    let dir = t.join("shop");
    std::fs::create_dir_all(dir.join("api")).unwrap();
    std::fs::write(dir.join(fm::FILE_NAME), text).unwrap();
    let e = Engine::open(t.join("d")).unwrap();
    let p = e.add_project_with(&dir.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
    (e, p, t)
}

fn rewrite(p: &Project, text: &str) {
    std::fs::write(file_of(p), text).unwrap();
}

#[test]
fn the_file_maps_to_services_environments_steps_and_overrides() {
    let m = fm::parse(FILE).unwrap();
    let w = want(&m);
    let names: Vec<(&str, &str)> = w.services.iter().map(|s| (s.name.as_str(), s.kind)).collect();
    assert_eq!(names, vec![("web", "app"), ("api", "app"), ("seed", JOB_KIND)]);
    assert_eq!(w.services[1].cwd, "api");
    assert_eq!(w.default_env, "local");
    let local = &w.envs[0];
    assert_eq!(local.slug, "local");
    assert_eq!(local.safety, profiles::Safety::Local);
    assert_eq!(local.hooks.len(), 1);
    assert_eq!((local.hooks[0].name.as_str(), local.hooks[0].service.as_str()), ("seed", "seed"));
    assert!(local.overrides.is_empty());
    let test = &w.envs[1];
    let web = test.overrides.get("web").unwrap();
    assert_eq!(web.port, Some(18201));
    assert!(web.command.as_deref().unwrap().contains("--bind"));
    let sandbox = &w.envs[2];
    assert_eq!(sandbox.safety, profiles::Safety::Shared);
    assert!(sandbox.hooks.is_empty(), "steps run only in local environments");
}

#[test]
fn an_app_outside_an_environment_is_off_there() {
    let text = FILE.replace("[app.api]\n", "[app.api]\nenvs = [\"local\"]\n").replace("needs = [\"api\"]\n", "");
    let w = want(&fm::parse(&text).unwrap());
    let test = w.envs.iter().find(|e| e.slug == "test").unwrap();
    assert!(!test.overrides.get("api").unwrap().enabled);
    assert!(!w.envs[0].overrides.contains_key("api"));
}

#[test]
fn sync_mirrors_the_file_and_removes_what_left_it() {
    let (e, p, t) = engine_with("sync", FILE);
    assert_eq!(sync(&e, &p), Ok(true));
    let svcs = e.store.services(Some(&p.id));
    let mut names: Vec<(String, String)> = svcs.iter().map(|s| (s.name.clone(), s.kind.clone())).collect();
    names.sort();
    assert_eq!(names, vec![("api".into(), "app".into()), ("seed".into(), JOB_KIND.into()), ("web".into(), "app".into())]);
    let web = svcs.iter().find(|s| s.name == "web").unwrap();
    assert_eq!(web.port, Some(18101));
    let slugs: Vec<String> = crate::ext::envplus::env_choices(&e, &p).into_iter().map(|c| c.slug).collect();
    for s in ["local", "test", "sandbox"] {
        assert!(slugs.contains(&s.to_string()), "{slugs:?}");
    }
    assert_eq!(profiles::safety(&e, &p.id, "sandbox"), profiles::Safety::Shared);
    assert_eq!(profiles::safety(&e, &p.id, "local"), profiles::Safety::Local);
    assert_eq!(profiles::profile(&e, &p.id, "local").hooks[0].name, "seed");
    let o = profiles::service_env(&e, &web.id, "test");
    assert_eq!(o.port, Some(18201));
    assert_eq!(e.store.project(&p.id).unwrap().run_env, "local");

    // Plain values: the environment's, the app's, the environment's change for it; jobs get theirs.
    let mut out = BTreeMap::new();
    extend_env(&e, &p, web, "test", &mut out);
    assert_eq!(out.get("GREETING").map(String::as_str), Some("test"));
    assert_eq!(out.get("LOG_LEVEL").map(String::as_str), Some("warn"));
    let seed = svcs.iter().find(|s| s.name == "seed").unwrap();
    let mut out = BTreeMap::new();
    extend_env(&e, &p, seed, "local", &mut out);
    assert_eq!(out.get("SEED_SIZE").map(String::as_str), Some("10"));
    // A vault value of the same name wins over the file's plain one.
    let mut out = BTreeMap::from([("GREETING".to_string(), "from-vault".to_string())]);
    extend_env(&e, &p, web, "local", &mut out);
    assert_eq!(out["GREETING"], "from-vault");

    // Removed from the file: the app, the environment and its override go.
    let smaller = FILE.replace("[env.test]\nvalues = { LOG_LEVEL = \"warn\" }\napp.web.port = 18201\napp.web.run = \"python3 -m http.server $PORT --bind 127.0.0.1\"\napp.web.values = { GREETING = \"test\" }\n", "")
        .replace("[app.api]\ndir = \"api\"\nrun = \"./serve.sh\"\nport = 18102\n", "")
        .replace("needs = [\"api\"]\n", "")
        .replace("apps = [\"api\"], ", "");
    rewrite(&p, &smaller);
    assert_eq!(sync(&e, &p), Ok(true));
    let names: Vec<String> = e.store.services(Some(&p.id)).into_iter().map(|s| s.name).collect();
    assert!(!names.contains(&"api".to_string()), "{names:?}");
    let slugs: Vec<String> = crate::ext::envplus::env_choices(&e, &p).into_iter().map(|c| c.slug).collect();
    assert!(!slugs.contains(&"test".to_string()), "{slugs:?}");
    assert_eq!(profiles::service_env(&e, &web.id, "test"), ServiceEnv::default());
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn a_pinned_safety_is_never_lowered_by_the_file() {
    let (e, p, t) = engine_with("safety", FILE);
    profiles::pin_safety(&e, &p.id, "sandbox", profiles::Safety::Production).unwrap();
    sync(&e, &p).unwrap();
    assert_eq!(profiles::safety(&e, &p.id, "sandbox"), profiles::Safety::Production);
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn problems_stop_a_start_with_line_numbers_and_change_nothing() {
    let (e, p, t) = engine_with("bad", FILE);
    sync(&e, &p).unwrap();
    let before = e.store.services(Some(&p.id));
    // Two apps on one port, and a step in a shared environment.
    let bad = FILE.replace("port = 18102", "port = 18101").replace("[env.sandbox]\nsafety = \"shared\"\n", "[env.sandbox]\nsafety = \"shared\"\nbefore = [\"seed\"]\n");
    rewrite(&p, &bad);
    let ps = sync(&e, &p).unwrap_err();
    assert!(ps.len() >= 2, "{ps:?}");
    assert!(ps.iter().all(|x| x.line > 0), "{ps:?}");
    assert_eq!(e.store.services(Some(&p.id)), before, "nothing changed");
    let err = check_start(&e, &p, "local", None).unwrap_err();
    assert!(err.message.contains("Line "), "{}", err.message);
    assert!(err.blockers.iter().all(|b| b.kind == "setup-file"));
    // Through the API (what the window shows).
    let v = view(&e, &p).unwrap();
    assert_eq!(v["ok"], false);
    assert!(v["problems"][0]["line"].as_u64().unwrap() > 0);
    // A file that doesn't parse names its line too.
    rewrite(&p, "name = \"shop\"\n[app.web]\nrun = \n");
    let ps = sync(&e, &p).unwrap_err();
    assert_eq!(ps[0].line, 3, "{ps:?}");
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn a_missing_required_key_blocks_the_start_and_is_asked_for() {
    let (e, p, t) = engine_with("secret", FILE);
    let err = check_start(&e, &p, "local", None).unwrap_err();
    assert!(err.message.contains("API_TOKEN"), "{}", err.message);
    assert_eq!(err.blockers[0].kind, "secret");
    assert!(e.pending_secrets().iter().any(|x| x["name"] == "API_TOKEN" && x["projectId"] == p.id));
    // Only the app that gets it is held back.
    assert!(check_start(&e, &p, "local", Some("web")).is_ok());
    e.vault.set(&format!("project:{}", p.id), "local", "API_TOKEN", "x1").unwrap();
    assert!(check_start(&e, &p, "local", None).is_ok());
    // An environment the file doesn't have.
    let err = check_start(&e, &p, "staging", None).unwrap_err();
    assert!(err.message.contains("no environment called staging"), "{}", err.message);
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn a_project_without_the_file_is_left_alone() {
    let t = tmp("none");
    let dir = t.join("plain");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("package.json"), r#"{"scripts":{"dev":"sleep 30"}}"#).unwrap();
    let e = Engine::open(t.join("d")).unwrap();
    let p = e.add_project_with(&dir.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
    let before = e.store.services(Some(&p.id));
    assert_eq!(sync(&e, &p), Ok(false));
    assert!(check_start(&e, &p, "dev", None).is_ok());
    assert_eq!(e.store.services(Some(&p.id)), before);
    assert!(view(&e, &p).is_none());
    assert!(launch(&p.id, "app", "sleep 30", Path::new(&p.path)).is_none());
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn built_in_lines_run_through_forge_and_scripts_through_bash() {
    let (e, p, t) = engine_with("launch", FILE);
    sync(&e, &p).unwrap();
    // (A test binary isn't forge: here the line keeps the old launch; the real binary's is `builtin_command`.)
    assert!(launch(&p.id, "seed", "mkdir -p out && echo seeded > out/seed.txt", Path::new(&p.path)).is_none());
    let c = builtin_command(Path::new("/x/forge"), "mkdir -p out && echo seeded > out/seed.txt");
    assert_eq!(c.get_program(), "/x/forge");
    let a: Vec<String> = c.get_args().map(|x| x.to_string_lossy().into_owned()).collect();
    assert_eq!(a, vec!["sh", "-c", "mkdir -p out && echo seeded > out/seed.txt"]);
    if cfg!(unix) {
        let c = launch(&p.id, "api", "./serve.sh --fast", Path::new(&p.path)).unwrap();
        assert!(c.get_program().to_string_lossy().ends_with("bash"), "{:?}", c.get_program());
        let a: Vec<String> = c.get_args().map(|x| x.to_string_lossy().into_owned()).collect();
        assert_eq!(a, vec!["./serve.sh", "--fast"]);
    }
    // Not one of the file's: as before.
    assert!(launch(&p.id, "other", "echo hi", Path::new(&p.path)).is_none());
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn a_start_runs_steps_and_apps_but_never_a_job_by_itself() {
    if !cfg!(unix) {
        return;
    }
    let text = r#"name = "shop"

[app.web]
run = "echo web-up $GREETING && sleep 20"
values = { GREETING = "hi" }

[job.seed]
run = "echo seeded > seed.txt"

[job.other]
run = "echo other > other.txt"

[env.local]
before = ["seed"]
"#;
    let (e, p, t) = engine_with("start", text);
    // The person's start: commands the person ran come approved.
    let rep = crate::authority::with_caller(crate::authority::Caller::Window, || {
        sync(&e, &p).unwrap();
        e.start_full(&p.id, None, Some("local"), crate::engine::StartOpts::default())
    })
    .unwrap();
    assert_eq!(rep.ran, vec!["seed"]);
    assert_eq!(rep.started, vec!["web"]);
    let dir = Path::new(&p.path);
    assert!(dir.join("seed.txt").is_file());
    assert!(!dir.join("other.txt").exists(), "a job never starts with the project");
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let lines: Vec<String> = e.logs.tail(&p.id, Some("web"), 50).into_iter().map(|l| l.text).collect();
    assert!(lines.iter().any(|l| l.contains("web-up hi")), "{lines:?}");
    // Run a job now.
    let v = crate::authority::with_caller(crate::authority::Caller::Window, || run_job(&e, &p.id, "other", None)).unwrap();
    assert_eq!(v["ok"], true, "{v}");
    assert!(dir.join("other.txt").is_file());
    e.stop(&p.id, None).unwrap();
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn init_writes_from_what_forge_knows_and_never_overwrites() {
    let (e, p, t) = engine_with("init", FILE);
    sync(&e, &p).unwrap();
    let m = manifest_from_engine(&e, &p);
    assert!(m.app.contains_key("web") && m.app.contains_key("api"));
    assert!(m.job.contains_key("seed"));
    assert_eq!(m.env.get("local").unwrap().before, vec!["seed"]);
    assert_eq!(m.env.get("test").unwrap().app.get("web").unwrap().port, Some(18201));
    let text = fm::to_toml(&m);
    assert!(fm::check(&text).is_empty(), "{:?}\n{text}", fm::check(&text));
    let err = init(&e, &p.path, false).unwrap_err();
    assert!(err.contains("there already"), "{err}");
    // A folder Forge doesn't know: the scout's answer.
    let other = t.join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("package.json"), r#"{"name":"o","scripts":{"dev":"vite --port 5173"}}"#).unwrap();
    let v = init(&e, &other.to_string_lossy(), false).unwrap();
    assert!(other.join("forge.toml").is_file());
    assert!(v["text"].as_str().unwrap().contains("[app."), "{v}");
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn add_appends_a_block_and_refuses_a_broken_result() {
    let base = "name = \"shop\"\n\n[app.web]\nrun = \"echo hi\"\n";
    let gives = forge_compose::default_gives("valkey");
    let out = cli::add_text(base, "valkey", "valkey", &gives).unwrap();
    assert!(out.starts_with(base.trim_end()));
    let m = fm::parse(&out).unwrap();
    assert_eq!(m.resource.get("valkey").unwrap().use_.as_deref(), Some("valkey"));
    assert!(cli::add_text(base, "x", "nosuch", &BTreeMap::new()).is_err());
}

#[test]
fn writes_are_private_first() {
    let t = tmp("private");
    std::fs::create_dir_all(&t).unwrap();
    let ok = std::process::Command::new("git").arg("init").arg("-q").arg(&t).status().is_ok_and(|s| s.success());
    if !ok {
        return;
    }
    write_private(&t, fm::FILE_NAME, "name = \"x\"\n").unwrap();
    assert!(fm::is_private(&t));
    let ex = std::fs::read_to_string(t.join(".git/info/exclude")).unwrap();
    assert!(ex.contains("/forge.toml") && ex.contains("/.forge/"), "{ex}");
    let _ = std::fs::remove_dir_all(t);
}

#[test]
fn a_project_script_is_found_from_an_app_with_its_own_folder() {
    let t = tmp("script");
    std::fs::create_dir_all(t.join(".forge/scripts")).unwrap();
    std::fs::create_dir_all(t.join("api")).unwrap();
    std::fs::write(t.join(".forge/scripts/api.sh"), "echo hi\n").unwrap();
    let got = script_path(&t, &t.join("api"), ".forge/scripts/api.sh");
    assert_eq!(Path::new(&got), t.join(".forge/scripts/api.sh"));
    // The app's own copy wins; a script nowhere stays as written (bash says it's missing).
    std::fs::create_dir_all(t.join("api/.forge/scripts")).unwrap();
    std::fs::write(t.join("api/.forge/scripts/api.sh"), "echo mine\n").unwrap();
    assert_eq!(script_path(&t, &t.join("api"), ".forge/scripts/api.sh"), ".forge/scripts/api.sh");
    assert_eq!(script_path(&t, &t.join("api"), "nope.sh"), "nope.sh");
    let _ = std::fs::remove_dir_all(t);
}
