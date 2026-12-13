use super::frontmatter::{self, Doc};
use super::*;
use crate::authority::{Caller, ToolGate, with_caller};
use serde_json::json;

fn engine(tag: &str) -> (Engine, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("forge-pkg-{tag}-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    (e, tmp)
}

fn done(e: Engine, tmp: PathBuf) {
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

fn route_of(e: &Engine, m: Method, path: &str, b: Value) -> Result<Value, (u16, String)> {
    let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    crate::api::route(e, &m, &seg, &BTreeMap::new(), &b)
}

// front matter ------------------------------------------------------------------------------------------------------

#[test]
fn front_matter_round_trips_and_keeps_the_body() {
    let text = "---\npackage: worktrees\nversion: 1\nstatus: ready            # not-set-up | setting-up | ready | needs-attention\nbase_branches: { dev: develop, staging: staging, prod: main }\nmax_worktrees: 20\nstale_after_days: 7\nsecrets: [GITHUB_TOKEN]  # names only\n---\n# Worktrees\n\n## Setup brief\nPick a base branch: ---\n\n## Log\n- 2026-12-13 T3 thread <link>: done.\n";
    let doc = frontmatter::parse_doc(text).unwrap();
    assert_eq!(doc.front["status"], "ready");
    assert_eq!(doc.front["base_branches"], json!({"dev": "develop", "staging": "staging", "prod": "main"}));
    assert_eq!(doc.front["secrets"], json!(["GITHUB_TOKEN"]));
    assert_eq!(doc.front["max_worktrees"], 20);
    assert!(doc.body.starts_with("# Worktrees\n") && doc.body.ends_with("done.\n"), "{:?}", doc.body);
    let order = ["base_branches", "max_worktrees", "stale_after_days", "secrets"];
    let out = frontmatter::write_doc(&doc, &order);
    assert!(out.starts_with("---\npackage: worktrees\nversion: 1\nstatus: ready\nbase_branches: "), "{out}");
    assert_eq!(frontmatter::parse_doc(&out).unwrap(), doc);
    // Written twice, the same bytes.
    assert_eq!(frontmatter::write_doc(&frontmatter::parse_doc(&out).unwrap(), &order), out);

    // Block style, quotes, nesting, odd strings: what is written reads back the same.
    let block = "a: 'it''s'\nb: \"x: y # not a comment\"\nlist:\n  - one\n  - 2\n  - true\nnested:\n  inner:\n    deep: [1, 2.5, null]\n  other: ~\nkeyless:\n- x\n- y\nempty:\nurl: https://app.example.com/x?y=1\n";
    let m = frontmatter::parse(block).unwrap();
    assert_eq!(m["a"], "it's");
    assert_eq!(m["b"], "x: y # not a comment");
    assert_eq!(m["list"], json!(["one", 2, true]));
    assert_eq!(m["nested"], json!({"inner": {"deep": [1, 2.5, null]}, "other": null}));
    assert_eq!(m["keyless"], json!(["x", "y"]));
    assert_eq!(m["empty"], Value::Null);
    assert_eq!(m["url"], "https://app.example.com/x?y=1");
    let mut odd = m.clone();
    for (k, v) in [("s1", "true"), ("s2", "42"), ("s3", ""), ("s4", " padded "), ("s5", "a, b"), ("s6", "line\nbreak"), ("s7", "- dash"), ("s8", "#hash"), ("s9", "ends:"), ("s10", "quote\"d"), ("s11", "08:00"), ("s12", "007"), ("s13", "{x}"), ("s14", "ünïcode")] {
        odd.insert(k.into(), json!(v));
    }
    odd.insert("deep".into(), json!({"k y": ["a, b", {"z": "true"}], "n": -3}));
    let w = frontmatter::write(&odd, &[]);
    assert_eq!(frontmatter::parse(&w).unwrap(), odd, "{w}");

    // No front matter: all body. Unclosed, tabs, anchors, block scalars: refused with a line.
    let plain = "# just text\n";
    assert_eq!(frontmatter::parse_doc(plain).unwrap(), Doc { front: Map::new(), body: plain.into() });
    assert!(frontmatter::parse_doc("---\na: 1\n").unwrap_err().contains("closing"));
    assert!(frontmatter::parse("a:\n\t- x\n").unwrap_err().contains("tabs"));
    assert!(frontmatter::parse("a: &x 1\n").unwrap_err().contains("anchors"));
    assert!(frontmatter::parse("a: |\n  text\n").unwrap_err().contains("multi-line"));
    assert!(frontmatter::parse("a: 1\na: 2\n").unwrap_err().contains("twice"));
    // CRLF files read too.
    assert_eq!(frontmatter::parse_doc("---\r\na: 1\r\n---\r\nbody\r\n").unwrap().front["a"], 1);
}

// validation --------------------------------------------------------------------------------------------------------

#[test]
fn validation_follows_the_schema_and_refuses_secret_values() {
    let p = get("worktrees").unwrap();
    let mut f = config::defaults(p, "ready");
    assert_eq!(config::validate(p, &f), Ok(()));
    assert_eq!(f["base_branches"]["prod"], "main");
    let bad = |f: &Map<String, Value>| config::validate(p, f).unwrap_err().join(" | ");

    let mut x = f.clone();
    x.insert("max_worktrees".into(), json!("many"));
    assert!(bad(&x).contains("`max_worktrees` must be a whole number"), "{}", bad(&x));
    let mut x = f.clone();
    x.insert("status".into(), json!("done"));
    assert!(bad(&x).contains("`status` must be one of"));
    let mut x = f.clone();
    x.insert("nope".into(), json!(1));
    assert!(bad(&x).contains("`nope` is not a setting of worktrees"));
    let mut x = f.clone();
    x.insert("package".into(), json!("git"));
    assert!(bad(&x).contains("`package` must be worktrees"));

    // `secrets` holds vault names only.
    f.insert("secrets".into(), json!(["GITHUB_TOKEN", "stripe_key"]));
    assert_eq!(config::validate(p, &f), Ok(()));
    let mut x = f.clone();
    x.insert("secrets".into(), json!(["ghp_abcdefghijklmnopqrstuvwxyz0123456789"]));
    let m = bad(&x);
    assert!(m.contains("vault names only") && !m.contains("abcdefghijklmnop"), "the value is never echoed: {m}");

    // A secret value anywhere is refused: token prefixes, credentials in a URL, private keys, random tokens.
    for v in [
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        "postgres://app:hunter2secret@db:5432/app",
        "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----",
        concat!("sk_", "live_FAKEQa2Lm9kPzR7tVb3Nc8Wd"),
        "Zq8vX2mN4pL7rT9wK3jH6fB1cD5gS0aY",
    ] {
        let mut x = f.clone();
        x.insert("base_branches".into(), json!({"dev": v}));
        assert!(bad(&x).contains("looks like a secret value"), "{v}: {:?}", config::validate(p, &x));
    }
    // ... and under a key whose name says secret, anything but a vault name.
    assert!(config::looks_secret("api_token", "hunter2"));
    assert!(!config::looks_secret("api_token", "MY_API_TOKEN"));
    // Ordinary values pass: branch names, paths, URLs without credentials, a commit sha, versions.
    for v in ["develop", "release/2026-12", "/home/me/projects/shop", "https://app.example.com", "4f2a9c1e0b7d3a5c6e8f9a0b1c2d3e4f5a6b7c8d", "v1.2.3-rc.1", "feature-branch-with-a-long-descriptive-name", "6c8f2e1a-93b4-4d0e-a1f7-2b5c9d3e8f40"] {
        assert!(!config::looks_secret("base", v), "{v}");
    }
}

#[test]
fn every_package_is_consistent() {
    let mut names = HashSet::new();
    let all_tools = crate::mcp::all_tool_names();
    for p in ALL {
        assert!(names.insert(p.name()), "{} twice", p.name());
        assert!(p.doc().starts_with("# "), "{} has no PACKAGE.md", p.name());
        for n in p.needs() {
            assert!(get(n).is_some(), "{} needs unknown {n}", p.name());
        }
        assert!(order_with_needs(*p).is_ok());
        // Its defaults are a valid config, and every schema default parses.
        assert_eq!(config::validate(*p, &config::defaults(*p, "ready")), Ok(()), "{}", p.name());
        for f in p.config() {
            assert!(f.default.is_empty() || frontmatter::parse_inline(f.default).is_ok(), "{}.{}", p.name(), f.key);
        }
        // Tools it owns exist and have a gate; tools it defines are owned.
        for t in p.tool_names() {
            assert!(all_tools.iter().any(|x| x == t), "{}: {t} is no tool", p.name());
            assert!(crate::authority::tool_rule(t).is_some(), "{t} has no gate");
        }
        for t in p.tools() {
            assert!(p.tool_names().contains(&t["name"].as_str().unwrap()), "{}: {} not in tool_names", p.name(), t["name"]);
        }
        if p.needs_setup() {
            assert!(!setup::checklist(p.setup_brief()).as_array().unwrap().is_empty(), "{} needs setup but has no checklist", p.name());
        }
    }
    assert_eq!(ALL.len(), 15);
    for t in CORE_TOOLS {
        assert!(crate::authority::tool_rule(t).is_some(), "{t} has no gate");
        assert!(all_tools.iter().any(|x| x == t));
    }
}

// install / uninstall gating ------------------------------------------------------------------------------------------

#[test]
fn a_fresh_install_has_no_packages_and_gates_their_tools_and_routes() {
    let (e, tmp) = engine("gate");
    assert!(installed_set(&e).is_empty(), "fresh installs start with none");
    let names = |e: &Engine| crate::mcp::listed(e).iter().filter_map(|t| t["name"].as_str().map(String::from)).collect::<Vec<_>>();
    let agent = |f: &dyn Fn() -> Result<Value, String>| with_caller(Caller::agent(), f);

    // Not installed: not listed, not in `more`, refused by name and through `more`, routes 404.
    assert!(!names(&e).iter().any(|n| n == "share" || n == "connect" || n == "close_share"), "{:?}", names(&e));
    let more = agent(&|| crate::mcp::call(&e, "more", &json!({}))).unwrap().to_string();
    assert!(!more.contains("\"share_targets\"") && !more.contains("\"deploy_status\"") && !more.contains("\"database_sizes\""), "{more}");
    assert!(more.contains("notInstalled") && more.contains("\"package_install\""), "{more}");
    for who in [Caller::agent(), Caller::Window] {
        let m = with_caller(who, || crate::mcp::call(&e, "share_targets", &json!({}))).unwrap_err();
        assert!(m.contains("Sharing is a Forge package that is not installed"), "{m}");
        let m = with_caller(Caller::agent(), || crate::mcp::call(&e, "more", &json!({"tool": "deploy_targets", "args": {}}))).unwrap_err();
        assert!(m.contains("Deploy is a Forge package"), "{m}");
    }
    assert!(agent(&|| crate::mcp::call(&e, "connect", &json!({"projectId": "x", "service": "y", "target": "shared:postgres"}))).unwrap_err().contains("Databases is a Forge package"));
    for path in ["/api/shares", "/api/deploy-targets", "/api/containers", "/api/git/profiles", "/api/databases/limits"] {
        let (code, m) = with_caller(Caller::Window, || route_of(&e, Method::Get, path, json!({}))).unwrap_err();
        assert_eq!(code, 404, "{path}");
        assert!(m.contains("not installed"), "{path}: {m}");
    }

    // Installed (the person, in the window): all of it is back.
    with_caller(Caller::Window, || install(&e, "share", None)).unwrap();
    with_caller(Caller::Window, || install(&e, "deploy", None)).unwrap();
    with_caller(Caller::Window, || install(&e, "git", None)).unwrap();
    with_caller(Caller::Window, || install(&e, "databases", None)).unwrap();
    assert!(names(&e).iter().any(|n| n == "share") && names(&e).iter().any(|n| n == "connect"), "{:?}", names(&e));
    let more = agent(&|| crate::mcp::call(&e, "more", &json!({}))).unwrap().to_string();
    assert!(more.contains("\"share_targets\"") && more.contains("\"deploy_status\""), "{more}");
    assert!(agent(&|| crate::mcp::call(&e, "deploy_targets", &json!({}))).is_ok());
    for path in ["/api/deploy-targets", "/api/git/profiles", "/api/databases/limits"] {
        assert!(with_caller(Caller::Window, || route_of(&e, Method::Get, path, json!({}))).is_ok(), "{path}");
    }
    let v = route_of(&e, Method::Get, "/api/packages", json!({})).unwrap();
    let share = v["packages"].as_array().unwrap().iter().find(|p| p["name"] == "share").unwrap().clone();
    assert_eq!((share["installed"].clone(), share["status"].clone()), (json!(true), json!("ready")), "{share}");
    assert_eq!(share["pages"][0]["id"], "sharing");

    // Uninstalled: gone again; its data and config stay.
    let file = config::global_path(&e, "deploy");
    assert!(file.exists());
    uninstall(&e, "deploy", false).unwrap();
    assert!(agent(&|| crate::mcp::call(&e, "deploy_targets", &json!({}))).is_err());
    assert_eq!(with_caller(Caller::Window, || route_of(&e, Method::Get, "/api/deploy-targets", json!({}))).unwrap_err().0, 404);
    assert!(file.exists());
    assert_eq!(config::read(&file).unwrap().unwrap().front["status"], "not-set-up");
    assert!(uninstall(&e, "deploy", false).unwrap_err().contains("not installed"));
    done(e, tmp);
}

/// The needs of PLAN-v5 §0.2: installing one of these brings what it needs, and what it needs can't go first.
#[test]
fn package_needs_follow_the_plan() {
    let want: &[(&str, &[&str])] = &[("git-insights", &["git"]), ("worktrees", &["git"]), ("team", &["git"]), ("automation", &["agents"]), ("pipelines", &["agents"])];
    for p in ALL {
        let need = want.iter().find(|w| w.0 == p.name()).map(|w| w.1).unwrap_or(&[]);
        assert_eq!(p.needs(), need, "{} needs", p.name());
    }
    let (e, tmp) = engine("needs");
    for (name, needs) in want {
        let r = install(&e, name, None).unwrap();
        for n in *needs {
            assert!(installed(&e, n), "{name} came without {n}: {r}");
            assert!(uninstall(&e, n, false).unwrap_err().contains("needed by"), "{n} went while {name} needs it");
        }
    }
    done(e, tmp);
}

#[test]
fn install_writes_config_and_a_setup_request_and_config_set_finishes_it() {
    let (e, tmp) = engine("setup");
    // worktrees needs git: both come in.
    let r = install(&e, "worktrees", None).unwrap();
    assert_eq!(r["installed"], json!(["git", "worktrees"]));
    assert!(installed(&e, "git") && installed(&e, "worktrees"));
    let path = config::global_path(&e, "worktrees");
    let doc = config::read(&path).unwrap().unwrap();
    assert_eq!(doc.front["status"], "setting-up");
    assert_eq!(doc.front["base_branches"]["dev"], "develop");
    assert!(doc.body.contains("## Setup brief") && doc.body.contains("- [ ] List the repo's long-lived branches") && doc.body.contains("## Log"), "{}", doc.body);
    // git needs no setup: ready, no request.
    assert_eq!(config::read(&config::global_path(&e, "git")).unwrap().unwrap().front["status"], "ready");
    assert!(setup::request(&e, "git").is_null());
    let req = setup::request(&e, "worktrees");
    assert!(req["brief"].as_str().unwrap().contains("package_config_set"), "{req}");
    assert!(req["checklist"].as_array().unwrap().len() >= 3, "{req}");
    assert!(e.store.events(None, 20).iter().any(|ev| ev.kind == "package.setup-requested"));
    // git can't go while worktrees needs it.
    assert!(uninstall(&e, "git", false).unwrap_err().contains("needed by worktrees"));

    // The agent saves what it found: validated (a secret is refused, the file unchanged), logged, then done.
    let p = get("worktrees").unwrap();
    let err = with_caller(Caller::agent(), || crate::mcp::call(&e, "package_config_set", &json!({"name": "worktrees", "values": {"secrets": ["ghp_abcdefghijklmnopqrstuvwxyz0123456789"]}}))).unwrap_err();
    assert!(err.contains("vault names only"), "{err}");
    assert!(config_set(&e, p, None, &json!({"status": "ready"}), None, false).unwrap_err().contains("Forge's"));
    assert_eq!(config::read(&path).unwrap().unwrap(), doc, "a refused change leaves the file alone");
    let v = with_caller(Caller::agent(), || {
        crate::mcp::call(&e, "package_config_set", &json!({"name": "worktrees", "values": {"base_branches": {"dev": "dev", "prod": "main"}, "secrets": ["GITHUB_TOKEN"]}, "log": "found dev and main", "done": true}))
    })
    .unwrap();
    assert_eq!(v["status"], "ready", "{v}");
    let after = config::read(&path).unwrap().unwrap();
    assert_eq!(after.front["base_branches"], json!({"dev": "dev", "prod": "main"}));
    assert!(after.body.contains("## Setup brief") && after.body.contains("found dev and main"), "the body is kept: {}", after.body);
    assert!(setup::request(&e, "worktrees").is_null(), "ready closes the setup request");
    // null resets a key to its default.
    config_set(&e, p, None, &json!({"max_worktrees": 3}), None, false).unwrap();
    config_set(&e, p, None, &json!({"max_worktrees": null}), None, false).unwrap();
    assert_eq!(config::read(&path).unwrap().unwrap().front["max_worktrees"], 20);
    let got = with_caller(Caller::agent(), || crate::mcp::call(&e, "package_config_get", &json!({"name": "worktrees"}))).unwrap();
    assert_eq!(got["front"]["status"], "ready");
    let doc_v = with_caller(Caller::agent(), || crate::mcp::call(&e, "package_doc", &json!({"name": "worktrees"}))).unwrap();
    assert!(doc_v["doc"].as_str().unwrap().starts_with("# Worktrees") && doc_v["schema"].as_array().unwrap().len() == crate::packages::worktrees::Worktrees.config().len());

    // A project's config lives in its repo.
    let repo = tmp.join("shop");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("package.json"), r#"{"scripts":{"dev":"node s.js"}}"#).unwrap();
    let pr = e.add_project(&repo.to_string_lossy()).unwrap();
    config_set(&e, p, Some(&pr), &json!({"max_worktrees": 5}), Some("per project"), false).unwrap();
    assert_eq!(config::read(&repo.join(".forge/worktrees.md")).unwrap().unwrap().front["max_worktrees"], 5);

    // Uninstall with delete: its file goes.
    uninstall(&e, "worktrees", true).unwrap();
    assert!(!path.exists());
    // Installed again: a fresh file and setup.
    install(&e, "worktrees", None).unwrap();
    assert_eq!(config::read(&path).unwrap().unwrap().front["status"], "setting-up");
    done(e, tmp);
}

#[test]
fn install_and_uninstall_ask_the_person() {
    let (e, tmp) = engine("ask");
    let gate = |name: &str, a: Value| with_caller(Caller::agent(), || crate::authority::tool_gate(&e, name, &a));
    match gate("package_install", json!({"name": "worktrees"})) {
        ToolGate::Ask(sp) => {
            assert_eq!(sp.kind, "package");
            assert_eq!(sp.title, "install the Worktrees package");
            assert!(sp.lines.iter().any(|l| l.contains("Also installs what it needs: Git")), "{:?}", sp.lines);
            assert!(sp.recheck.is_some());
        }
        _ => panic!("install must ask"),
    }
    assert!(matches!(gate("package_install", json!({"name": "nope"})), ToolGate::Refuse(_)));
    assert!(matches!(gate("package_uninstall", json!({"name": "git"})), ToolGate::Refuse(_)), "not installed");
    assert!(matches!(gate("packages", json!({})), ToolGate::Free));
    assert!(matches!(gate("package_config_set", json!({"name": "git"})), ToolGate::Free));
    install(&e, "git", None).unwrap();
    assert!(matches!(gate("package_uninstall", json!({"name": "git", "delete": true})), ToolGate::Ask(sp) if sp.title.contains("delete its data")));
    // An agent's call doesn't install anything by itself: it waits for the person (nobody at the window here).
    let r = with_caller(Caller::agent(), || crate::mcp::call(&e, "package_install", &json!({"name": "phone"}))).unwrap();
    assert_eq!(r["pending"], true, "{r}");
    assert!(!installed(&e, "phone"));
    // The person passes the gate.
    with_caller(Caller::Window, || crate::mcp::call(&e, "package_install", &json!({"name": "phone"}))).unwrap();
    assert!(installed(&e, "phone"));
    // Routes: reads for agents, changes for the person.
    let q = BTreeMap::new();
    assert_eq!(crate::authority::route_class(&Method::Get, &["api", "packages"], &q), crate::authority::RouteClass::Agent);
    assert!(crate::authority::person_only(&Method::Post, &["api", "packages", "git", "install"], &q));
    assert!(crate::authority::person_only(&Method::Put, &["api", "packages", "git", "config"], &q));
    done(e, tmp);
}

// migrations ------------------------------------------------------------------------------------------------------------

struct WithTables;
impl Package for WithTables {
    fn name(&self) -> &'static str {
        "test-tables"
    }
    fn title(&self) -> &'static str {
        "Test tables"
    }
    fn summary(&self) -> &'static str {
        "A package with its own tables."
    }
    fn doc(&self) -> &'static str {
        "# Test"
    }
    fn migrations(&self) -> &'static [Migration] {
        &[
            Migration { id: "1", sql: "CREATE TABLE IF NOT EXISTS test_pkg_items (id TEXT PRIMARY KEY, n INTEGER NOT NULL);" },
            Migration { id: "2-index", sql: "CREATE INDEX IF NOT EXISTS test_pkg_items_n ON test_pkg_items(n);" },
        ]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["test_pkg_items"]
    }
}

struct Broken;
impl Package for Broken {
    fn name(&self) -> &'static str {
        "test-broken"
    }
    fn title(&self) -> &'static str {
        "Broken"
    }
    fn summary(&self) -> &'static str {
        ""
    }
    fn doc(&self) -> &'static str {
        "# Broken"
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration { id: "1", sql: "CREATE TABLE test_broken (a INTEGER); THIS IS NOT SQL;" }]
    }
}

#[test]
fn package_migrations_run_once_and_never_touch_the_core_slots() {
    let (e, tmp) = engine("mig");
    let core_before: i64 = e.store.with(|c| c.query_row("SELECT count(*) FROM _migrations WHERE name NOT LIKE 'pkg:%'", [], |r| r.get(0))).unwrap();
    assert_eq!(migrate(&e, &WithTables).unwrap(), 2);
    e.store.with(|c| c.execute("INSERT INTO test_pkg_items(id, n) VALUES('a', 1)", [])).unwrap();
    // Again (install twice, every engine start): nothing runs, the data stays.
    assert_eq!(migrate(&e, &WithTables).unwrap(), 0);
    assert_eq!(migrate(&e, &WithTables).unwrap(), 0);
    let rows: i64 = e.store.with(|c| c.query_row("SELECT count(*) FROM test_pkg_items", [], |r| r.get(0))).unwrap();
    assert_eq!(rows, 1);
    let keys: Vec<String> = e.store.with(|c| c.prepare("SELECT name FROM _migrations WHERE name LIKE 'pkg:%' ORDER BY name")?.query_map([], |r| r.get(0))?.collect()).unwrap();
    assert_eq!(keys, vec!["pkg:test-tables:1", "pkg:test-tables:2-index"]);
    let core_after: i64 = e.store.with(|c| c.query_row("SELECT count(*) FROM _migrations WHERE name NOT LIKE 'pkg:%'", [], |r| r.get(0))).unwrap();
    assert_eq!(core_before, core_after);
    // A failing migration rolls back whole and is not recorded.
    assert!(migrate(&e, &Broken).unwrap_err().contains("pkg:test-broken:1"));
    let there: i64 = e.store.with(|c| c.query_row("SELECT count(*) FROM sqlite_master WHERE name='test_broken'", [], |r| r.get(0))).unwrap();
    assert_eq!(there, 0);
    // The core list is unchanged and still holds the packages table (append only: core slots after it are core's).
    let all = crate::store::migrations();
    assert!(all.iter().any(|m| m.0 == "core-packages"));
    assert_eq!(crate::ext::NAMES.len(), crate::ext::SCHEMAS.len());
    done(e, tmp);
}

// existing users -----------------------------------------------------------------------------------------------------

/// A database as Forge 3.13 left it: every migration before packages, by name, plus `extra` SQL.
fn old_database(dir: &std::path::Path, extra: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let c = rusqlite::Connection::open(dir.join("forge.db")).unwrap();
    c.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE _migrations (name TEXT PRIMARY KEY, at INTEGER NOT NULL);").unwrap();
    for (name, sql) in crate::store::migrations().into_iter().take_while(|(n, _)| n != "core-packages") {
        c.execute_batch(sql).unwrap();
        c.execute("INSERT INTO _migrations(name, at) VALUES(?, 0)", [&name]).unwrap();
    }
    c.execute_batch(extra).unwrap();
}

#[test]
fn an_existing_install_keeps_what_core_had() {
    // Before packages, without deploy data: databases, share and git stay; deploy (an extra that was off) doesn't.
    let tmp = std::env::temp_dir().join(format!("forge-pkg-old-{}", crate::vault::random_hex(4)));
    old_database(&tmp.join("a"), "");
    let e = Engine::open(tmp.join("a")).unwrap();
    let mut got: Vec<String> = installed_set(&e).into_iter().collect();
    got.sort();
    assert_eq!(got, vec!["databases", "git", "share"]);
    // Their config files were written, ready.
    for n in ["databases", "git", "share"] {
        assert_eq!(config::read(&config::global_path(&e, n)).unwrap().unwrap().front["status"], "ready", "{n}");
    }
    // Opening again changes nothing (the seed runs once, with the migration).
    uninstall(&e, "share", false).unwrap();
    e.shutdown();
    let e = Engine::open(tmp.join("a")).unwrap();
    assert!(!installed(&e, "share"), "an uninstall survives a restart");
    e.shutdown();

    // With a deploy target (the Deploy extra was on by default), deploy stays too.
    old_database(&tmp.join("b"), "INSERT INTO deploy_targets(id, name, kind, host, created_at) VALUES('t', 'box', 'kamal', '10.0.0.5', 0);");
    let e = Engine::open(tmp.join("b")).unwrap();
    assert!(installed(&e, "deploy") && installed(&e, "databases"));
    e.shutdown();
    // The person had switched Deploy on (no data): it stays; switched off with data: it goes.
    old_database(&tmp.join("c"), "INSERT INTO settings(key, value, updated_at) VALUES('extras', '{\"deploy\": true}', 0);");
    let e = Engine::open(tmp.join("c")).unwrap();
    assert!(installed(&e, "deploy"));
    e.shutdown();
    old_database(&tmp.join("d"), "INSERT INTO settings(key, value, updated_at) VALUES('extras', '{\"deploy\": false}', 0); INSERT INTO deploy_targets(id, name, kind, host, created_at) VALUES('t', 'box', 'kamal', '10.0.0.5', 0);");
    let e = Engine::open(tmp.join("d")).unwrap();
    assert!(!installed(&e, "deploy"));
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn check_again_that_passes_closes_the_setup_request_and_the_last_log_line_is_shown() {
    let (e, tmp) = engine("recheck");
    install(&e, "worktrees", None).unwrap();
    assert!(!setup::request(&e, "worktrees").is_null());
    let p = get("worktrees").unwrap();
    // An agent noted where it stopped but never said `done`.
    config_set(&e, p, None, &json!({}), Some("asked the person which branches; waiting on the answer"), false).unwrap();
    let v = view(&e, p);
    assert_eq!(v["lastLog"], "asked the person which branches; waiting on the answer", "{v}");
    // Its checks pass with what is there: "Check again" makes it ready and the setup card goes.
    let r = check(&e, p, None).unwrap();
    assert_eq!(r["status"], "ready", "{r}");
    assert!(setup::request(&e, "worktrees").is_null(), "a ready package has no open setup request");
    done(e, tmp);
}

#[test]
fn a_retired_or_unknown_package_left_in_the_database_does_not_stop_the_engine() {
    let (e, tmp) = engine("retired");
    let data = e.data.clone();
    install(&e, "git", None).unwrap();
    // What an older Forge with the infisical package left behind, and a name this build never knew.
    let cfg = config::global_path(&e, "infisical");
    std::fs::write(&cfg, "---\npackage: infisical\nversion: 1\nstatus: ready\nsite: https://app.example.com\n---\n# Infisical\n").unwrap();
    e.store.with(|c| c.execute_batch("INSERT INTO packages(name, version, installed_at) VALUES('infisical', 1, 0), ('no-such-package', 1, 0); INSERT INTO _migrations(name, at) VALUES('pkg:infisical:1', 0);")).unwrap();
    e.shutdown();
    let e = Engine::open(data).unwrap();
    let set = installed_set(&e);
    assert!(!set.contains("infisical") && set.contains("git"), "{set:?}");
    assert!(!cfg.exists(), "the retired package's config file is gone");
    assert_eq!(e.store.with(|c| c.query_row("SELECT count(*) FROM _migrations WHERE name LIKE 'pkg:infisical:%'", [], |r| r.get::<_, i64>(0))).unwrap(), 0);
    assert!(get("infisical").is_none());
    // The unknown name is skipped everywhere it is read.
    let names: Vec<String> = list(&e)["packages"].as_array().unwrap().iter().filter_map(|p| p["name"].as_str().map(String::from)).collect();
    assert!(!names.iter().any(|n| n == "infisical" || n == "no-such-package"), "{names:?}");
    assert!(route_of(&e, Method::Get, "/api/infisical", json!({})).is_err());
    assert!(route_of(&e, Method::Get, "/api/packages/infisical", json!({})).is_err());
    done(e, tmp);
}
