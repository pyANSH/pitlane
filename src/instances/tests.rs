use super::fake::Fake;
use super::*;
use crate::engine::{AddOpts, ConnectOpts, StartOpts};
use std::sync::Arc;

#[test]
fn slot_choice_skips_collisions_and_reserved_ports() {
    let taken: BTreeSet<u16> = [3000, 8080, 3100].into();
    assert_eq!(choose_slot(&[3000, 8080], &taken, &[]), Some(2), "3100 is taken, so slot 1 can't be used");
    assert_eq!(choose_slot(&[3000, 8080], &BTreeSet::new(), &[1, 2]), Some(3));
    // 17950 + 100..600 lands in Forge's container ports.
    assert_eq!(choose_slot(&[17950], &BTreeSet::new(), &[]), Some(7));
    assert_eq!(choose_slot(&[7320], &BTreeSet::new(), &[]), Some(2), "7420 is Forge's");
    assert_eq!(choose_slot(&[3000], &BTreeSet::new(), &[1, 2, 3, 4, 5, 6, 7, 8, 9]), None);
    assert_eq!(choose_slot(&[65500], &BTreeSet::new(), &[]), None);
    assert_eq!(choose_slot(&[], &BTreeSet::new(), &[1]), Some(2));
}

#[test]
fn literal_ports_and_stale_names() {
    assert_eq!(literal_port("python3 -m http.server 8080"), Some(8080));
    assert_eq!(literal_port("next dev -p 3000"), Some(3000));
    assert_eq!(literal_port("PORT=4000 node server.js"), Some(4000));
    assert_eq!(literal_port("vite --port ${PORT:-5173}"), None, "it follows PORT");
    assert_eq!(literal_port("node server.js"), None);
    let vals: BTreeMap<String, String> = [
        ("VITE_API_URL", "http://localhost:4000/api?k=zzhiddenzz"),
        ("CORS_ORIGIN", "http://127.0.0.1:3000"),
        ("OTHER", "http://localhost:40001"),
        ("API_URL", "http://localhost:4000"),
        ("NEW", "http://localhost:4100"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let skip: BTreeSet<String> = ["API_URL".to_string()].into();
    let (names, ports) = stale(&vals, &[4000, 3000].into(), &skip);
    assert_eq!(names, ["CORS_ORIGIN", "VITE_API_URL"]);
    assert_eq!(ports, [3000, 4000]);
}

/// A block of ports of its own for each test (main's at +0..9, instances' at +100.., +200..): 700 apart, so one
/// test's moved ports never meet another's; in 30200-35999, between the remote tests' 21000-30100 and the t1a
/// tests' 36000-42000, and below the ephemeral range (a free ephemeral port can read as taken).
fn base() -> u16 {
    static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
    let _ = NEXT.compare_exchange(0, 30300 + (u16::from_le_bytes(crate::vault::random_bytes()) % 40) * 10, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst);
    NEXT.fetch_add(700, std::sync::atomic::Ordering::SeqCst)
}

struct T {
    e: Engine,
    f: Arc<Fake>,
    tmp: PathBuf,
    a: u16,
}

impl T {
    /// Project `shop` (services api :a and web :a+1, both `sleep 30`), environments local and sandbox.
    fn new(tag: &str) -> T {
        let tmp = std::env::temp_dir().join(format!("forge-inst-{tag}-{}", crate::vault::random_hex(4)));
        let dir = tmp.join("shop");
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = Engine::open(tmp.join("d")).unwrap();
        let f = Fake::install(&mut e);
        let p = e.add_project_with(&dir.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
        assert_eq!(p.id, "shop");
        for s in e.store.services(Some("shop")) {
            e.store.delete_service(&s.id).unwrap();
        }
        let a = base();
        // The person's own services (an agent's would wait for the person before they get values).
        crate::api::as_window(|| {
            e.add_service("shop", "api", "sleep 30", ".", Some(a)).unwrap();
            e.add_service("shop", "web", "sleep 30", ".", Some(a + 1)).unwrap();
        });
        for env in ["local", "sandbox"] {
            crate::ext::envplus::layers::add_environment(&e, &p, env, None, None, None).unwrap();
        }
        T { e, f, tmp, a }
    }
    fn instance(&self, branch: &str) -> (Project, Vec<String>) {
        let wt = self.tmp.join(format!("wt-{}", store::slug(branch)));
        std::fs::create_dir_all(&wt).unwrap();
        let p = self.e.project("shop").unwrap();
        create_at(&self.e, &p, &wt, Some(branch), "worktree").unwrap()
    }
    fn done(self) {
        self.e.shutdown();
        let _ = std::fs::remove_dir_all(self.tmp);
    }
}

fn svc(e: &Engine, p: &str, name: &str) -> Service {
    e.store.services(Some(p)).into_iter().find(|s| s.name == name).unwrap()
}

fn counts(e: &Engine, id: &str) -> (usize, usize, usize, i64, i64) {
    let mine: Vec<String> = e.store.services(Some(id)).into_iter().map(|s| s.id).collect();
    let se: i64 = e.store.with(|c| c.query_row("SELECT count(*) FROM service_env WHERE service_id IN (SELECT id FROM services WHERE project_id=?)", [id], |r| r.get(0))).unwrap();
    let pr: i64 = e.store.with(|c| c.query_row("SELECT count(*) FROM env_profiles WHERE project_id=?", [id], |r| r.get(0))).unwrap();
    (mine.len(), e.store.edges(Some(id)).len(), e.store.links().iter().filter(|l| mine.contains(&l.from_service_id)).count(), se, pr)
}

#[test]
fn an_instance_gets_moved_ports_its_own_database_and_reads_the_parents_values() {
    let t = T::new("copy");
    let (e, a) = (&t.e, t.a);
    // An override port in local, a link, a connection with derived names, a hook, values.
    e.store.with(|c| c.execute("INSERT INTO service_env(service_id, env, enabled, port) VALUES('shop:api', 'local', 1, ?)", [i64::from(a + 5)])).unwrap();
    e.link("shop", "web", "shop", "api", Some("API_URL"), "/v1").unwrap();
    let derive: BTreeMap<String, String> = [("DB_NAME".to_string(), "{database}".to_string())].into();
    e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts { envs: Some(vec!["dev".into(), "local".into()]), derive: Some(derive), ..Default::default() }).unwrap();
    let parent_url = e.vault.values("project:shop", "dev").unwrap()["DATABASE_URL"].clone();
    let shop = e.project("shop").unwrap();
    profiles::set(e, &shop, "dev", &json!({"hooks": [{"name": "migrate", "service": "api", "command": "true"}]}), true).unwrap();
    e.vault.set("project:shop", "dev", "API_TOKEN", "parent-token").unwrap();
    e.vault.set("project:shop", "dev", "VITE_API_URL", &format!("http://localhost:{a}/zzhiddenzz")).unwrap();

    let (ip, notes) = t.instance("feat/x");
    assert_eq!((ip.id.as_str(), ip.name.as_str()), ("shop-feat-x", "shop · feat/x"));
    assert!(notes.iter().any(|n| n.contains("has its own postgres database")), "{notes:?}");
    assert!(notes.iter().any(|n| n.contains("OpenSearch and S3")), "the v1 promise is said: {notes:?}");
    let i = get(e, &ip.id).unwrap();
    assert_eq!((i.slot, i.parent.as_str(), i.origin.as_str()), (1, "shop", "worktree"));
    assert_eq!(svc(e, &ip.id, "api").port, Some(a + 100));
    assert_eq!(svc(e, &ip.id, "web").port, Some(a + 101));
    assert_eq!(profiles::service_env(e, "shop-feat-x:api", "local").port, Some(a + 105), "overrides move too");
    assert_eq!(profiles::profile(e, &ip.id, "dev").hooks.len(), 1, "hooks are copied");

    // Values: the parent's are read, the instance's own layer wins, a parent change shows through.
    let vals = |svc_name: &str| crate::ext::envplus::layers::layered_values(e, &e.project(&ip.id).unwrap(), &format!("shop-feat-x:{svc_name}"), "dev").unwrap();
    assert_eq!(vals("api")["API_TOKEN"], "parent-token");
    e.vault.set("instance:shop-feat-x", "dev", "API_TOKEN", "mine").unwrap();
    e.vault.set("project:shop", "dev", "DEBUG", "1").unwrap();
    assert_eq!((vals("api")["API_TOKEN"].as_str(), vals("api")["DEBUG"].as_str()), ("mine", "1"));
    assert!(e.vault.values("project:shop-feat-x", "dev").unwrap().is_empty(), "nothing is copied into the instance's project layer");

    // What Forge builds follows the instance: its own database URL, names derived from it, links.
    let me = e.project(&ip.id).unwrap();
    let env = e.env_for(&me, &svc(e, &ip.id, "api"), "dev").unwrap();
    assert!(env["DATABASE_URL"].contains("shop_feat_x") && env["DATABASE_URL"] != parent_url, "its own tenant");
    assert_eq!(env["DB_NAME"], "shop_feat_x_dev");
    let web = e.env_for(&me, &svc(e, &ip.id, "web"), "dev").unwrap();
    assert_eq!(web["API_URL"], format!("http://localhost:{}/v1", a + 100));
    assert_eq!(e.env_for(&shop, &svc(e, "shop", "web"), "dev").unwrap()["API_URL"], format!("http://localhost:{a}/v1"), "main's own link is untouched");
    assert!(t.f.has("postgres", "shop-feat-x") && t.f.has("postgres", "shop"));
    assert_eq!(t.f.calls().iter().filter(|c| c.starts_with("provision")).count(), 2, "{:?}", t.f.calls());
    assert_eq!(e.store.edges(Some(&ip.id))[0].resource_id, "shop-feat-x:postgres");

    // Readiness: names only, never a value; Forge's own names are not listed. Which names: the window only.
    let (b, n) = e.readiness(&me, "dev");
    assert!(b.is_empty(), "{b:?}");
    assert!(n.contains(&"Some values still point at shop; open this branch in the Forge window to see which.".to_string()) && !n.iter().any(|x| x.contains("VITE_API_URL")), "{n:?}");
    let (b, n) = crate::api::as_window(|| e.readiness(&me, "dev"));
    assert!(b.is_empty(), "{b:?}");
    let note = n.iter().find(|x| x.contains("VITE_API_URL")).unwrap_or_else(|| panic!("{n:?}"));
    assert!(note.contains(&format!("shop's port {a}")) && !note.contains("DATABASE_URL") && !note.contains("API_URL,"), "{note}");
    let all = serde_json::to_string(&json!({"b": b, "n": n, "views": e.views().iter().map(|v| json!(v)).collect::<Vec<_>>(), "list": list(e, "shop").unwrap()})).unwrap();
    assert!(!all.contains("zzhiddenzz") && !all.contains("parent-token") && !all.contains("fakepw"), "no value anywhere");

    // Refresh: the same every time, and it picks up an edit on main.
    let before = counts(e, &ip.id);
    refresh(e, &ip.id, true).unwrap();
    refresh(e, &ip.id, true).unwrap();
    assert_eq!(counts(e, &ip.id), before);
    assert_eq!(t.f.calls().iter().filter(|c| c.starts_with("provision")).count(), 2, "no new tenant on refresh");
    e.add_service("shop", "worker", "sleep 30", ".", Some(a + 2)).unwrap();
    e.update_service("shop", "api", &json!({"command": "sleep 31"})).unwrap();
    refresh(e, &ip.id, false).unwrap();
    assert_eq!(svc(e, &ip.id, "worker").port, Some(a + 102));
    assert_eq!(svc(e, &ip.id, "api").command, "sleep 31");

    // The view says what it is.
    let v = e.views().into_iter().find(|v| v.project.id == ip.id).unwrap();
    assert_eq!(json!(v)["instance"], json!({"parent": "shop", "branch": "feat/x", "slot": 1, "origin": "worktree", "pinned": [], "shared": []}));
    assert!(e.views().into_iter().find(|v| v.project.id == "shop").unwrap().instance.is_none());

    // A second instance takes the next slot.
    let (ip2, _) = t.instance("feat/y");
    assert_eq!(get(e, &ip2.id).unwrap().slot, 2);
    assert_eq!(svc(e, &ip2.id, "api").port, Some(a + 200));
    t.done();
}

/// H2: an instance carries main's approval records. A command (or setup step) an agent set on main is unapproved
/// in the instance too, and a start of the instance with values asks; the person's approval in the instance holds.
#[test]
fn an_instance_carries_mains_command_approvals() {
    let t = T::new("cmdok");
    let e = &t.e;
    let shop = e.project("shop").unwrap();
    e.vault.set("project:shop", "local", "API_TOKEN", "InstCanary901").unwrap();
    // An agent changes main's command and adds a setup step, then makes a worktree instance.
    e.update_service("shop", "api", &json!({"command": "sleep 33"})).unwrap();
    profiles::set(e, &shop, "local", &json!({"hooks": [{"name": "migrate", "service": "api", "command": "true"}]}), false).unwrap();
    assert!(!crate::authority::command_ok(e, &svc(e, "shop", "api")));
    let (ip, _) = t.instance("feat/cmd");
    let mine = svc(e, &ip.id, "api");
    assert_eq!(mine.command, "sleep 33");
    assert!(!crate::authority::command_ok(e, &mine), "unapproved on main: unapproved in the instance");
    assert!(crate::authority::command_ok(e, &svc(e, &ip.id, "web")), "the person's own stays approved");
    assert!(!crate::authority::hook_ok(e, &ip.id, "local", &profiles::profile(e, &ip.id, "local").hooks[0]));
    let x = e.start_full(&ip.id, None, Some("local"), StartOpts::default()).unwrap_err();
    assert_eq!(x.blockers[0].kind, "approval", "{x:?}");
    assert!(e.sup.status(&ip.id, "api").is_none_or(|s| s.pid.is_none()), "nothing started");
    // The person approves the instance's command: it stays approved across the refresh every start does.
    let card = crate::approvals::list(e).as_array().unwrap().iter().find(|c| c["lines"].to_string().contains(&ip.name)).cloned().unwrap();
    crate::api::as_window(|| crate::approvals::answer(e, card["id"].as_str().unwrap(), true, card["digest"].as_str().unwrap())).unwrap();
    crate::approvals::wait(e, card["id"].as_str().unwrap(), std::time::Duration::from_secs(5));
    refresh(e, &ip.id, false).unwrap();
    assert!(crate::authority::command_ok(e, &svc(e, &ip.id, "api")));
    // Main's command changes again (an agent): the instance's copy is unapproved again after the refresh.
    e.update_service("shop", "api", &json!({"command": "sleep 34"})).unwrap();
    refresh(e, &ip.id, false).unwrap();
    assert!(!crate::authority::command_ok(e, &svc(e, &ip.id, "api")));
    t.done();
}

#[test]
fn an_instance_runs_only_in_local_environments() {
    let t = T::new("local");
    let (ip, _) = t.instance("feat/x");
    for force in [false, true] {
        let m = t.e.start_with(&ip.id, None, Some("sandbox"), StartOpts { force, ..Default::default() }).unwrap_err();
        assert!(m.contains("runs only in local environments") && (m.contains("sandbox is shared") || m.contains("sandbox is production")), "{m}");
    }
    let m = t.e.switch_env(&ip.id, "sandbox", StartOpts::default()).unwrap_err();
    assert!(m.contains("only in local"), "{m}");
    t.done();
}

#[cfg(unix)]
#[test]
fn pinned_ports_block_both_ways_and_a_literal_port_must_be_pinned() {
    let t = T::new("pin");
    let (e, a) = (&t.e, t.a);
    e.add_service("shop", "docs", &format!("python3 -m http.server {}", a + 3), ".", Some(a + 3)).unwrap();
    let (ip, notes) = t.instance("feat/x");
    assert_eq!(get(e, &ip.id).unwrap().pinned, ["docs"], "a literal port is pinned by default");
    assert!(notes.iter().any(|n| n.contains("docs keeps main's port")), "{notes:?}");
    assert_eq!(svc(e, &ip.id, "docs").port, Some(a + 3));
    let me = e.project(&ip.id).unwrap();
    assert!(e.readiness(&me, "dev").0.is_empty());

    // Unpinned with a port in its command: a blocker.
    set_pinned(e, &ip.id, &[]).unwrap();
    let b = e.readiness(&me, "dev").0;
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(b[0].kind, "instance-port-literal");
    assert!(b[0].message.contains(&format!("docs's command sets port {}", a + 3)), "{}", b[0].message);

    // api pinned and running in main: the instance can't start.
    set_pinned(e, &ip.id, &["api".into(), "docs".into()]).unwrap();
    up(e, "shop", Some("api"), &["api"]);
    let b = e.readiness(&me, "dev").0;
    assert_eq!(b.len(), 1, "{b:?}");
    let s = format!("{} {}", b[0].message, b[0].fix);
    assert_eq!(s, format!("api uses port {a} in both shop and shop · feat/x, so only one can run at a time: stop it in shop first, or give shop · feat/x's api its own port."));
    let m = e.start(&ip.id, None, None).unwrap_err();
    assert!(m.contains(&s), "{m}");
    // And the other way round.
    e.stop("shop", None).unwrap();
    up(e, &ip.id, Some("api"), &["api"]);
    assert!(e.sup.status(&ip.id, "api").is_some_and(|s| s.port == Some(a)), "pinned keeps main's port");
    let b = e.readiness(&shop(e), "dev").0;
    assert_eq!(b.len(), 1, "{b:?}");
    assert_eq!(format!("{} {}", b[0].message, b[0].fix), format!("api uses port {a} in both shop and shop · feat/x, so only one can run at a time: stop it in shop · feat/x first, or give shop · feat/x's api its own port."));
    e.stop(&ip.id, None).unwrap();
    assert!(e.readiness(&shop(e), "dev").0.is_empty());
    t.done();
}

fn shop(e: &Engine) -> Project {
    e.project("shop").unwrap()
}

/// Starts and waits until each of `svcs` runs on its saved port. Tried again (5 times at most) only when a port
/// read as taken (the service didn't start, or moved): the known `platform::port_free` flake under load (HANDOVER
/// "T1c"), not this code.
fn up(e: &Engine, id: &str, svc: Option<&str>, svcs: &[&str]) {
    for _ in 0..5 {
        let r = e.start(id, svc, None);
        let ok = |s: &&str| e.sup.status(id, s).is_some_and(|st| matches!(st.state, State::Running | State::Starting) && st.port == svc_port(e, id, s));
        if svcs.iter().all(ok) {
            return;
        }
        let logs: Vec<String> = e.logs.tail(id, None, 80).into_iter().map(|l| l.text).collect();
        assert!(logs.iter().any(|l| l.contains("already in use") || l.contains("was busy")), "{r:?} {logs:?}");
        for s in svcs.iter().filter(|s| !ok(s)) {
            let _ = e.stop(id, Some(s));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    panic!("{id} didn't start on its ports");
}

fn svc_port(e: &Engine, id: &str, name: &str) -> Option<u16> {
    e.store.services(Some(id)).into_iter().find(|s| s.name == name).and_then(|s| s.port)
}

#[cfg(unix)]
#[test]
fn an_unpinned_instance_runs_beside_main_without_saving_a_moved_port() {
    let t = T::new("beside");
    let (e, a) = (&t.e, t.a);
    let (ip, _) = t.instance("feat/x");
    up(e, "shop", None, &["api", "web"]);
    // Something else holds the instance's api port: it moves for this start only.
    let hold = std::net::TcpListener::bind(("127.0.0.1", a + 100)).unwrap();
    up(e, &ip.id, None, &["web"]);
    let st = e.sup.status(&ip.id, "api").unwrap_or_else(|| panic!("{:?}", e.logs.tail(&ip.id, None, 40).into_iter().map(|l| l.text).collect::<Vec<_>>()));
    assert_ne!(st.port, Some(a + 100));
    assert_eq!(svc(e, &ip.id, "api").port, Some(a + 100), "never saved");
    assert_eq!(e.sup.status(&ip.id, "web").unwrap().port, Some(a + 101));
    assert_eq!(e.sup.status("shop", "api").unwrap().port, Some(a));
    drop(hold);
    e.stop(&ip.id, None).unwrap();
    e.stop("shop", None).unwrap();
    t.done();
}

fn route(e: &Engine, m: Method, path: &str, b: Value) -> Result<Value, (u16, String)> {
    let seg: Vec<&str> = path.split('/').collect();
    crate::api::route(e, &m, &seg, &BTreeMap::new(), &b)
}

#[test]
fn removal_keeps_the_database_unless_its_name_is_typed_and_the_parent_waits_for_its_instances() {
    let t = T::new("rm");
    let e = &t.e;
    e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts::default()).unwrap();
    let (ip, _) = t.instance("feat/x");
    let (ip2, _) = t.instance("feat/y");
    assert!(t.f.has("postgres", &ip.id) && t.f.has("postgres", &ip2.id));

    let (code, m) = e.remove_project_with("shop", false, crate::engine::EnvFiles::Keep).unwrap_err();
    assert_eq!(code, 409);
    assert!(m.contains("still has worktree instances: shop · feat/x, shop · feat/y"), "{m}");
    assert!(e.remove_project_with(&ip.id, true, crate::engine::EnvFiles::Keep).unwrap_err().1.contains("Remove dialog"));

    // Agents can't drop; the window must type the name.
    assert_eq!(route(e, Method::Delete, &format!("api/instances/{}", ip.id), json!({"dropDatabase": true, "confirm": ip.name})).unwrap_err().0, 403);
    assert_eq!(crate::api::as_window(|| route(e, Method::Delete, &format!("api/instances/{}", ip.id), json!({"dropDatabase": true, "confirm": "shop"}))).unwrap_err().0, 400);
    let v = crate::api::as_window(|| route(e, Method::Delete, &format!("api/instances/{}", ip.id), json!({"dropDatabase": true, "confirm": ip.name}))).unwrap();
    assert_eq!(v["droppedDatabase"], true, "{v}");
    assert!(!t.f.has("postgres", &ip.id) && t.f.has("postgres", "shop") && t.f.has("postgres", &ip2.id), "only its own database went");

    // Without the typed name: kept and listed as left behind; its own values are forgotten. Removing is the window's,
    // by either route.
    e.vault.set(&format!("instance:{}", ip2.id), "dev", "MINE", "x").unwrap();
    assert_eq!(route(e, Method::Delete, &format!("api/instances/{}", ip2.id), json!({})).unwrap_err().0, 403);
    assert_eq!(route(e, Method::Delete, &format!("api/projects/{}", ip2.id), json!({})).unwrap_err().0, 403);
    assert!(e.store.project(&ip2.id).is_some());
    let v = crate::api::as_window(|| route(e, Method::Delete, &format!("api/instances/{}", ip2.id), json!({}))).unwrap();
    assert_eq!(v["keptDatabases"], json!(["postgres"]), "{v}");
    assert!(t.f.has("postgres", &ip2.id));
    assert!(e.store.vault_envs(&format!("instance:{}", ip2.id)).is_empty());
    let left = route(e, Method::Get, "api/instances/leftovers", json!({})).unwrap();
    assert_eq!(left[0]["id"], ip2.id);
    assert_eq!(left[0]["reason"], "left by removed instance shop · feat/y");
    assert_eq!(left[0]["tenant"], "shop_feat_y");
    let path = format!("api/instances/leftovers/{}", ip2.id);
    assert_eq!(route(e, Method::Delete, &path, json!({"confirm": ip2.name})).unwrap_err().0, 403);
    assert_eq!(crate::api::as_window(|| route(e, Method::Delete, &path, json!({"confirm": "nope"}))).unwrap_err().0, 400);
    crate::api::as_window(|| route(e, Method::Delete, &path, json!({"confirm": ip2.name}))).unwrap();
    assert!(!t.f.has("postgres", &ip2.id) && t.f.has("postgres", "shop"));
    assert_eq!(leftovers(e), json!([]));

    // No instances left: the parent can go.
    e.remove_project_with("shop", false, crate::engine::EnvFiles::Keep).unwrap();
    t.done();
}

fn sh(dir: &Path, args: &[&str]) {
    let (code, out) = git(dir, args);
    assert_eq!(code, 0, "git {args:?}: {out}");
}

#[test]
fn from_a_branch_or_a_worktree_and_an_unclean_folder_stays() {
    if platform::which("git").is_none() {
        return;
    }
    let tmp = std::env::temp_dir().join(format!("forge-inst-git-{}", crate::vault::random_hex(4)));
    let repo = tmp.join("repo");
    let proj = repo.join("apps").join("shop");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("package.json"), r#"{"scripts":{"dev":"node server.js"}}"#).unwrap();
    sh(&repo, &["init", "-q"]);
    sh(&repo, &["config", "user.email", "t@example.com"]);
    sh(&repo, &["config", "user.name", "T"]);
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    let mut e = Engine::open(tmp.join("d")).unwrap();
    Fake::install(&mut e);
    let p = e.add_project_with(&proj.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();

    let m = create(&e, &p.id, Source::Branch { branch: "feat/a".into(), new_branch: false }).unwrap_err();
    assert!(m.contains("no branch called feat/a") && m.contains("newBranch"), "{m}");
    assert!(create(&e, &p.id, Source::Branch { branch: "bad..name".into(), new_branch: true }).unwrap_err().contains("isn't a branch name"));
    let v = create(&e, &p.id, Source::Branch { branch: "feat/a".into(), new_branch: true }).unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    assert_eq!(id, "shop-feat-a");
    let wt = e.data.join("worktrees").join("shop").join("feat-a");
    assert_eq!(e.project(&id).unwrap().path, norm(&wt.join("apps/shop")), "the project's folder inside the worktree");
    assert_eq!(v["branch"], "feat/a");
    // The same worktree again (by its folder): the same instance.
    let again = create(&e, &p.id, Source::Path(wt.to_string_lossy().into())).unwrap();
    assert_eq!(again["id"], id.as_str());
    assert!(create(&e, &p.id, Source::Path(tmp.to_string_lossy().into())).unwrap_err().contains("isn't a worktree"));
    assert!(create(&e, &p.id, Source::Path(repo.to_string_lossy().into())).unwrap_err().contains("own checkout"));
    // A worktree the person made: by path.
    let mine = tmp.join("mine");
    sh(&repo, &["worktree", "add", "-q", "-b", "feat/b", &mine.to_string_lossy()]);
    let v = create(&e, &p.id, Source::Path(mine.join("apps/shop").to_string_lossy().into())).unwrap();
    assert_eq!((v["id"].as_str(), v["branch"].as_str(), v["slot"].as_u64()), (Some("shop-feat-b"), Some("feat/b"), Some(2)));

    // An unclean worktree is never removed; a clean one is, and the branch stays.
    std::fs::write(wt.join("note.txt"), "x").unwrap();
    let r = crate::api::as_window(|| route(&e, Method::Delete, &format!("api/instances/{id}"), json!({"removeWorktree": true})));
    assert_eq!(r.unwrap_err().0, 409);
    assert!(e.store.project(&id).is_some() && wt.exists(), "nothing changed");
    std::fs::remove_file(wt.join("note.txt")).unwrap();
    let r = crate::api::as_window(|| route(&e, Method::Delete, &format!("api/instances/{id}"), json!({"removeWorktree": true}))).unwrap();
    assert_eq!(r["worktreeRemoved"], true, "{r}");
    assert!(!wt.exists() && e.store.project(&id).is_none());
    sh(&repo, &["rev-parse", "--verify", "--quiet", "refs/heads/feat/a"]);
    // Keeping the folder: removed from Forge only.
    let r = crate::api::as_window(|| route(&e, Method::Delete, "api/instances/shop-feat-b", json!({}))).unwrap();
    assert_eq!(r["worktreeRemoved"], false);
    assert!(mine.exists());
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn tools_list_and_create() {
    let t = T::new("tools");
    let r = call(&t.e, "create_instance", &json!({"projectId": "shop"})).unwrap();
    assert!(r.unwrap_err().contains("path (an existing worktree) or branch"));
    let (ip, _) = t.instance("feat/x");
    let l = call(&t.e, "list_instances", &json!({"projectId": "shop"})).unwrap().unwrap();
    assert_eq!(l[0]["id"], ip.id.as_str());
    assert_eq!(l[0]["portOffset"], 100);
    assert!(tools().iter().any(|x| x["name"] == "create_instance" && x["description"].as_str().unwrap().contains("OpenSearch and S3")));
    t.done();
}

#[test]
fn a_forced_start_never_runs_an_instance_in_an_environment_main_made_shared() {
    let t = T::new("forced");
    let e = &t.e;
    let (ip, _) = t.instance("feat/x");
    let shop = shop(e);
    e.store.update_project_field(&ip.id, "run_env", Some("local")).unwrap();
    // The instance's copy says local is local; main then makes it shared (no refresh in between).
    profiles::pin_safety(e, "shop", "local", Safety::Shared).unwrap();
    for force in [false, true] {
        let m = e.start_with(&ip.id, None, Some("local"), StartOpts { force, ..Default::default() }).unwrap_err();
        assert!(m.contains("runs only in local environments") && m.contains("shared"), "{m}");
        let v = e.restart_full(&ip.id, None, StartOpts { force, ..Default::default() });
        assert!(v.is_err() || v.as_ref().unwrap()["error"].as_str().is_some_and(|m| m.contains("only in local")), "{v:?}");
        assert!(e.switch_env(&ip.id, "local", StartOpts { force, ..Default::default() }).unwrap_err().contains("only in local"));
        assert!(e.select_env(&ip.id, "local", StartOpts { force, ..Default::default() }).unwrap_err().contains("only in local"));
    }
    // Local again, then built on staging (shared): the same, whatever the flags.
    profiles::pin_safety(e, "shop", "local", Safety::Local).unwrap();
    crate::ext::envplus::layers::add_environment(e, &shop, "staging", None, None, None).unwrap();
    crate::ext::envplus::layers::set_base(e, &shop, "local", Some("staging")).unwrap();
    let m = e.start_with(&ip.id, None, Some("local"), StartOpts { force: true, checked: true, trusted: true, ..Default::default() }).unwrap_err();
    assert!(m.contains("runs only in local environments"), "{m}");
    assert!(e.sup.status(&ip.id, "api").is_none(), "nothing started");
    t.done();
}

#[test]
fn values_that_would_reach_mains_database_block_the_start_names_only_for_the_window() {
    let t = T::new("dbguard");
    let e = &t.e;
    e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts { envs: Some(vec!["dev".into(), "local".into()]), ..Default::default() }).unwrap();
    // Typed by the person on main: a shadow URL, a database name, a native Postgres, a plain value.
    e.vault.set("project:shop", "local", "SHADOW_DATABASE_URL", "postgres://u:zzsecretzz@db.example.com/x").unwrap();
    e.vault.set("project:shop", "local", "PGDATABASE", "shop_dev").unwrap();
    e.vault.set("project:shop", "local", "NATIVE_URL", "http://localhost:5432/zzsecretzz").unwrap();
    e.vault.set("project:shop", "local", "APP_NAME", "shop").unwrap();
    e.vault.set("project:shop", "local", "API_TOKEN", "zzsecretzz").unwrap();
    let (ip, _) = t.instance("feat/x");
    let me = e.project(&ip.id).unwrap();

    let (b, _) = crate::api::as_window(|| e.readiness(&me, "local"));
    let db: Vec<String> = b.iter().filter(|x| x.kind == "instance-database").map(|x| format!("{} {}", x.message, x.fix)).collect();
    assert_eq!(db.len(), 1, "{b:?}");
    let (list, rest) = db[0].split_once(" would make ").unwrap();
    let mut got: Vec<&str> = list.split(", ").collect();
    got.sort();
    assert_eq!(got, ["NATIVE_URL", "PGDATABASE", "SHADOW_DATABASE_URL"], "{db:?}");
    assert_eq!(rest, "shop · feat/x use shop's database: give this branch its own value, or mark it as shared with shop on purpose.");
    // An agent: blocked too, without the names; force doesn't get past it.
    for force in [false, true] {
        let m = e.start_with(&ip.id, None, Some("local"), StartOpts { force, ..Default::default() }).unwrap_err();
        assert!(m.contains("Some values still point at shop; open this branch in the Forge window to see which.") && !m.contains("PGDATABASE"), "{m}");
        assert!(!m.contains("zzsecretzz"));
    }
    assert!(!serde_json::to_string(&b).unwrap().contains("zzsecretzz"), "no value anywhere");
    // The live check over HTTP (what the window asks after an async switch): names for the window only.
    let seg: Vec<String> = format!("api/projects/{}/environments/local/profile", ip.id).split('/').map(String::from).collect();
    let seg: Vec<&str> = seg.iter().map(String::as_str).collect();
    let q: BTreeMap<String, String> = [("check".to_string(), "1".to_string())].into();
    let other = crate::api::route(e, &Method::Get, &seg, &q, &json!({})).unwrap();
    let s = other["blockers"].to_string();
    assert!(s.contains("open this branch in the Forge window") && !s.contains("PGDATABASE"), "{s}");
    let mine = crate::api::as_window(|| crate::api::route(e, &Method::Get, &seg, &q, &json!({}))).unwrap();
    assert!(mine["blockers"].to_string().contains("PGDATABASE"), "{mine}");
    assert!(!mine.to_string().contains("zzsecretzz") && !other.to_string().contains("zzsecretzz"));
    assert!(crate::api::route(e, &Method::Get, &seg, &BTreeMap::new(), &json!({})).unwrap().get("blockers").is_none(), "no check: the plain profile");

    // A dedicated (not Forge's shared) connection blocks too.
    e.store.insert_resource(&Resource { id: "shop:dedicated".into(), project_id: Some("shop".into()), kind: "postgres".into(), name: "own pg".into(), mode: "dedicated".into(), info: json!({}) }).unwrap();
    let x = Edge { id: "shop:web>REPORTS_DB".into(), service_id: "shop:web".into(), resource_id: "shop:dedicated".into(), env_name: "REPORTS_DB".into(), secret_path: String::new(), envs: vec![], derive: Default::default(), buckets: vec![] };
    e.store.insert_edge(&x).unwrap();
    refresh(e, &ip.id, false).unwrap();
    let names = || crate::api::as_window(|| db_blockers(e, &me, "local", true)).first().map(|x| x.message.clone()).unwrap_or_default();
    assert!(names().contains("REPORTS_DB"), "{}", names());

    // The escape hatch: the window marks names as shared (an agent can't); a branch value clears one too.
    let path = format!("api/instances/{}", ip.id);
    assert_eq!(route(e, Method::Patch, &path, json!({"shared": ["PGDATABASE"]})).unwrap_err().0, 403);
    let v = crate::api::as_window(|| route(e, Method::Patch, &path, json!({"shared": ["PGDATABASE", "REPORTS_DB", "NATIVE_URL"]}))).unwrap();
    assert_eq!(v["shared"], json!(["NATIVE_URL", "PGDATABASE", "REPORTS_DB"]));
    // A branch value that is still a database address of someone else's blocks; one of its own tenant clears it.
    let owner = format!("instance:{}", ip.id);
    e.vault.set(&owner, "local", "SHADOW_DATABASE_URL", "postgres://mine@127.0.0.1:18032/branch").unwrap();
    assert!(names().contains("SHADOW_DATABASE_URL"), "{}", names());
    e.vault.set(&owner, "local", "SHADOW_DATABASE_URL", "postgres://shop_feat_x:pw@127.0.0.1:18032/shop_feat_x_dev").unwrap();
    assert_eq!(names(), "");
    let (b, n) = e.readiness(&me, "local");
    assert!(!b.iter().any(|x| x.kind == "instance-database"), "{b:?}");
    assert!(n.contains(&"NATIVE_URL, PGDATABASE, REPORTS_DB are shared with shop on purpose.".to_string()), "{n:?}");
    t.done();
}

#[test]
fn looks_like_a_database() {
    let t = "shop";
    for (n, v) in [
        ("A", "postgresql://x@h/y"),
        ("A", "mongodb+srv://c.example.net"),
        ("A", "REDIS://x"),
        ("A", "http://127.0.0.1:18032"),
        ("A", "localhost:6379"),
        ("A", "jdbc:mysql://h/db"),
        ("A", "shop_dev"),
        ("A", "host=h dbname=shop user=x"),
        ("PGUSER", "shop"),
    ] {
        assert!(looks_like_db(n, v, t), "{n}={v}");
    }
    for (n, v) in [("APP_NAME", "shop"), ("A", "http://localhost:3000"), ("A", "shop_feat_x_dev"), ("A", "https://shop.example.com"), ("A", "")] {
        assert!(!looks_like_db(n, v, t), "{n}={v}");
    }
}

#[test]
fn an_instance_never_gets_its_parents_tenant_even_when_an_older_forge_never_recorded_it() {
    let tmp = std::env::temp_dir().join(format!("forge-inst-long-{}", crate::vault::random_hex(4)));
    let long = "a".repeat(50);
    let dir = tmp.join(&long);
    std::fs::create_dir_all(&dir).unwrap();
    let mut e = Engine::open(tmp.join("d")).unwrap();
    let f = Fake::install(&mut e);
    let p = e.add_project_with(&dir.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
    for s in e.store.services(Some(&p.id)) {
        e.store.delete_service(&s.id).unwrap();
    }
    e.add_service(&p.id, "api", "sleep 30", ".", Some(base())).unwrap();
    e.connect_with(&p.id, "api", "shared:postgres", None, &ConnectOpts::default()).unwrap();
    let theirs = f.tenant(&p.id);
    // An older Forge: nothing recorded in dbTenants.
    e.store.delete_setting(crate::containers::TENANTS).unwrap();
    let wt = tmp.join("wt");
    std::fs::create_dir_all(&wt).unwrap();
    let (ip, _) = create_at(&e, &p, &wt, Some("feat/x"), "worktree").unwrap();
    assert_eq!(crate::containers::tenant(&ip.id), crate::containers::tenant(&p.id), "the plain names collide (48 bytes)");
    assert_ne!(f.tenant(&ip.id), theirs, "the instance's own tenant");
    assert_eq!(f.tenant(&p.id), theirs, "main keeps its name");
    let url = e.vault.values(&format!("instance:{}", ip.id), "dev").unwrap()["DATABASE_URL"].clone();
    assert!(!url.contains(&format!("//{theirs}:")), "the instance's URL names its own role");
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn ids_with_a_leftover_database_are_skipped_and_leftovers_follow_drops_and_keeps() {
    let t = T::new("left");
    let e = &t.e;
    e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts::default()).unwrap();
    let (ip, _) = t.instance("feat/x");
    crate::api::as_window(|| route(e, Method::Delete, &format!("api/instances/{}", ip.id), json!({}))).unwrap();
    assert_eq!(leftovers(e)[0]["id"], "shop-feat-x");
    // The same branch again: a new id, so the old database (and its data) isn't picked up.
    let wt = t.tmp.join("wt-again");
    std::fs::create_dir_all(&wt).unwrap();
    let (ip2, _) = create_at(e, &shop(e), &wt, Some("feat/x"), "worktree").unwrap();
    assert_eq!(ip2.id, "shop-feat-x-2");
    // Kept twice: the reason is the latest.
    let p2 = e.project(&ip2.id).unwrap();
    let t2 = own_recorded(e, &ip2.id);
    assert_eq!(t2.as_deref(), Some("shop_feat_x_2"));
    record_leftover(e, &p2, &get(e, &ip2.id).unwrap(), &["postgres".into()], t2.as_deref(), "first");
    record_leftover(e, &p2, &get(e, &ip2.id).unwrap(), &["postgres".into()], None, "second");
    let l = leftovers(e);
    assert_eq!(l.as_array().unwrap().iter().find(|x| x["id"] == "shop-feat-x-2").unwrap()["reason"], "second");
    // A typed drop takes its leftover entry with it.
    crate::api::as_window(|| route(e, Method::Delete, &format!("api/instances/{}", ip2.id), json!({"dropDatabase": true, "confirm": p2.name}))).unwrap();
    assert!(!leftovers(e).as_array().unwrap().iter().any(|x| x["id"] == "shop-feat-x-2"), "{}", leftovers(e));
    assert!(leftovers(e).as_array().unwrap().iter().any(|x| x["id"] == "shop-feat-x"));
    t.done();
}

#[test]
fn removing_through_the_projects_route_keeps_the_database_and_instances_of_instances_are_refused() {
    let t = T::new("projroute");
    let e = &t.e;
    e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts::default()).unwrap();
    let (ip, _) = t.instance("feat/x");
    let wt = t.tmp.join("wt-sub");
    std::fs::create_dir_all(&wt).unwrap();
    let m = create_at(e, &ip, &wt, Some("sub"), "task").unwrap_err();
    assert!(m.contains("is an instance itself"), "{m}");
    let path = format!("api/projects/{}", ip.id);
    assert_eq!(route(e, Method::Delete, &path, json!({})).unwrap_err().0, 403);
    crate::api::as_window(|| route(e, Method::Delete, &path, json!({}))).unwrap();
    assert!(e.store.project(&ip.id).is_none() && t.f.has("postgres", &ip.id));
    assert_eq!(leftovers(e)[0]["id"], ip.id.as_str());
    t.done();
}

#[test]
fn a_task_never_takes_over_a_registered_folder() {
    let t = T::new("taskpath");
    let e = &t.e;
    let (ip, _) = t.instance("feat/x");
    let m = create_at(e, &shop(e), Path::new(&ip.path), Some("task/feat-x"), "task").unwrap_err();
    assert!(m.contains("already the Forge project"), "{m}");
    // A task's instance is never handed to the person as theirs.
    let wt = t.tmp.join("task-wt");
    std::fs::create_dir_all(&wt).unwrap();
    let (tp, _) = create_at(e, &shop(e), &wt, Some("task/a"), "task").unwrap();
    assert!(create_at(e, &shop(e), &wt, Some("task/a"), "worktree").unwrap_err().contains("a task's folder"));
    // A task id that is already a project: refused, not suffixed.
    let wt2 = t.tmp.join("task-wt2");
    std::fs::create_dir_all(&wt2).unwrap();
    assert!(create_at(e, &shop(e), &wt2, Some("task/a"), "task").unwrap_err().contains(&format!("{} is already a Forge project", tp.id)));
    t.done();
}

#[test]
fn ports_past_65535_block_and_creates_at_once_get_their_own_slots() {
    let t = T::new("ports");
    let e = &t.e;
    let (ip, _) = t.instance("feat/x");
    e.add_service("shop", "big", "sleep 30", ".", Some(65480)).unwrap();
    refresh(e, &ip.id, false).unwrap();
    assert_eq!(svc(e, &ip.id, "big").port, None);
    let b = e.readiness(&e.project(&ip.id).unwrap(), "dev").0;
    let x = b.iter().find(|x| x.kind == "instance-port-range").unwrap_or_else(|| panic!("{b:?}"));
    assert_eq!(
        format!("{} {}", x.message, x.fix),
        "big uses port 65480 in shop, and moved by 100 it would pass 65535, so shop · feat/x can't give it a port of its own: pin big in shop · feat/x (it keeps port 65480 and runs one at a time with shop), or give it a lower port in shop."
    );
    e.store.delete_service("shop:big").unwrap();
    // Three creates at once.
    let hs: Vec<_> = ["feat/a", "feat/b", "feat/c"]
        .into_iter()
        .map(|b| {
            let (e, tmp) = (e.clone(), t.tmp.clone());
            std::thread::spawn(move || {
                let wt = tmp.join(format!("wt-{}", store::slug(b)));
                std::fs::create_dir_all(&wt).unwrap();
                create_at(&e, &e.project("shop").unwrap(), &wt, Some(b), "worktree").map(|x| x.0.id)
            })
        })
        .collect();
    let ids: Vec<String> = hs.into_iter().map(|h| h.join().unwrap().unwrap()).collect();
    let mut slots: Vec<u16> = ids.iter().map(|id| get(e, id).unwrap().slot).collect();
    slots.sort();
    assert_eq!(slots, [2, 3, 4]);
    t.done();
}

#[test]
fn main_dropping_a_connection_takes_the_instances_url_but_not_the_branchs_own_values() {
    let t = T::new("dropconn");
    let e = &t.e;
    let x = e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts::default()).unwrap();
    let (ip, _) = t.instance("feat/x");
    let owner = format!("instance:{}", ip.id);
    e.vault.set(&owner, "dev", "MY_FLAG", "1").unwrap();
    assert!(e.vault.values(&owner, "dev").unwrap().contains_key("DATABASE_URL"));
    crate::api::as_window(|| e.disconnect(&x.id, false)).unwrap();
    refresh(e, &ip.id, false).unwrap();
    let vals = e.vault.values(&owner, "dev").unwrap();
    assert!(!vals.contains_key("DATABASE_URL") && vals.contains_key("MY_FLAG"), "{:?}", vals.keys().collect::<Vec<_>>());
    assert!(e.store.edges(Some(&ip.id)).is_empty());
    assert!(own_kinds(e, &ip.id).contains(&"postgres".to_string()), "the database stays known for removal");
    t.done();
}

#[test]
fn env_tools_on_an_instance_list_the_effective_names_and_write_to_the_branch() {
    let t = T::new("envtools");
    let e = &t.e;
    e.vault.set("project:shop", "dev", "API_TOKEN", "zzsecretzz").unwrap();
    let (ip, _) = t.instance("feat/x");
    e.vault.set(&format!("instance:{}", ip.id), "dev", "ONLY_HERE", "1").unwrap();
    let v = crate::mcp::call(e, "env_names", &json!({"projectId": ip.id})).unwrap();
    let names = v["names"].as_array().unwrap();
    assert!(names.contains(&json!({"name": "API_TOKEN", "from": "shop"})), "{v}");
    assert!(names.contains(&json!({"name": "ONLY_HERE", "from": "this branch"})), "{v}");
    assert!(!v.to_string().contains("zzsecretzz"));
    // The same over HTTP (the window's Keys page), by `environment` (slug or name); a plain project keeps its shape.
    let h = route(e, Method::Get, &format!("api/projects/{}/env/names", ip.id), json!({})).unwrap();
    assert_eq!(h, v, "the tool's answer");
    let seg: Vec<String> = format!("api/projects/{}/env/names", ip.id).split('/').map(String::from).collect();
    let seg: Vec<&str> = seg.iter().map(String::as_str).collect();
    let q: BTreeMap<String, String> = [("environment".to_string(), "local".to_string())].into();
    let local = crate::api::route(e, &Method::Get, &seg, &q, &json!({})).unwrap();
    assert_eq!(local["instance"]["parent"], "shop");
    assert!(local["names"].is_array(), "{local}");
    let plain = route(e, Method::Get, "api/projects/shop/env/names", json!({})).unwrap();
    assert_eq!(plain, crate::mcp::call(e, "env_names", &json!({"projectId": "shop"})).unwrap());
    assert!(plain.get("instance").is_none() && plain["names"].is_array() && !plain.to_string().contains("zzsecretzz"));
    assert!(route(e, Method::Get, "api/projects/nope/env/names", json!({})).is_err());
    // The window's answer to set_env_from_user, and an import: into instance:<id>, never project:<instance>.
    crate::mcp::call(e, "set_env_from_user", &json!({"projectId": ip.id, "name": "STRIPE_KEY"})).unwrap();
    crate::api::as_window(|| route(e, Method::Put, &format!("api/projects/{}/env/STRIPE_KEY", ip.id), json!({"value": "sk_test_x", "env": "dev"}))).unwrap();
    std::fs::write(Path::new(&ip.path).join([".", "env"].concat()), "FROM_FILE=1\n").unwrap();
    let r = crate::mcp::call(e, "import_env", &json!({"projectId": ip.id, "env": "dev"})).unwrap();
    assert_eq!(r["imported"], json!(["FROM_FILE"]), "{r}");
    let mine = e.vault.values(&format!("instance:{}", ip.id), "dev").unwrap();
    assert!(mine.contains_key("STRIPE_KEY") && mine.contains_key("FROM_FILE"));
    assert!(e.store.vault_envs(&format!("project:{}", ip.id)).is_empty(), "nothing under the instance's project owner");
    assert!(e.pending_secrets().iter().all(|x| x["name"] != "STRIPE_KEY"), "the ask is answered");
    t.done();
}

#[cfg(unix)]
#[test]
fn a_forced_main_start_beside_a_pinned_instance_never_saves_the_stepped_port() {
    let t = T::new("stepsave");
    let (e, a) = (&t.e, t.a);
    let (ip, _) = t.instance("feat/x");
    set_pinned(e, &ip.id, &["api".into()]).unwrap();
    up(e, &ip.id, Some("api"), &["api"]);
    let _ = e.start_with("shop", Some("api"), None, StartOpts { force: true, ..Default::default() });
    let st = e.sup.status("shop", "api").unwrap();
    assert_ne!(st.port, Some(a), "it stepped for this start");
    assert_eq!(svc(e, "shop", "api").port, Some(a), "main's saved port stays");
    assert_eq!(svc(e, &ip.id, "web").port, Some(a + 101), "the instance's ports don't move");
    e.stop("shop", None).unwrap();
    e.stop(&ip.id, None).unwrap();
    t.done();
}

/// A monorepo: two apps' instances of one branch share a worktree; ignored files outside build folders keep it.
#[test]
fn a_shared_worktree_or_ignored_files_keep_the_folder() {
    if platform::which("git").is_none() {
        return;
    }
    let tmp = std::env::temp_dir().join(format!("forge-inst-mono-{}", crate::vault::random_hex(4)));
    let repo = tmp.join("repo");
    for app in ["shop", "admin"] {
        let d = repo.join("apps").join(app);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("package.json"), r#"{"scripts":{"dev":"node server.js"}}"#).unwrap();
    }
    std::fs::write(repo.join(".gitignore"), "*.db\nnode_modules/\n").unwrap();
    sh(&repo, &["init", "-q"]);
    sh(&repo, &["config", "user.email", "t@example.com"]);
    sh(&repo, &["config", "user.name", "T"]);
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    let mut e = Engine::open(tmp.join("d")).unwrap();
    Fake::install(&mut e);
    let shop = e.add_project_with(&repo.join("apps/shop").to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
    let admin = e.add_project_with(&repo.join("apps/admin").to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
    for (p, port) in [(&shop, base()), (&admin, base())] {
        for s in e.store.services(Some(&p.id)) {
            e.store.delete_service(&s.id).unwrap();
        }
        e.add_service(&p.id, "app", "sleep 30", ".", Some(port)).unwrap();
    }
    let a = create(&e, &shop.id, Source::Branch { branch: "feat/m".into(), new_branch: true }).unwrap();
    let b = create(&e, &admin.id, Source::Branch { branch: "feat/m".into(), new_branch: false }).unwrap();
    let (aid, bid) = (a["id"].as_str().unwrap().to_string(), b["id"].as_str().unwrap().to_string());
    let wt = e.data.join("worktrees").join(&shop.id).join("feat-m");
    let rm = |id: &str| crate::api::as_window(|| route(&e, Method::Delete, &format!("api/instances/{id}"), json!({"removeWorktree": true})));
    let (code, m) = rm(&aid).unwrap_err();
    assert_eq!(code, 409);
    assert!(m.contains("also holds") && m.contains(&e.project(&bid).unwrap().name), "{m}");
    assert!(wt.join("apps/admin").is_dir() && e.store.project(&aid).is_some(), "nothing changed");
    // Ignored files: a dependency folder is fine, a local database file isn't (its path, never its contents).
    std::fs::create_dir_all(wt.join("apps/admin/node_modules/x")).unwrap();
    std::fs::write(wt.join("apps/admin/node_modules/x/i.js"), "x").unwrap();
    std::fs::write(wt.join("apps/admin/local.db"), "zzsecretzz").unwrap();
    let (code, m) = rm(&bid).unwrap_err();
    assert_eq!(code, 409);
    assert!(m.contains("apps/admin/local.db") && !m.contains("node_modules") && !m.contains("zzsecretzz"), "{m}");
    std::fs::remove_file(wt.join("apps/admin/local.db")).unwrap();
    // Without the folder: shop's instance goes; then admin's takes the folder with it.
    crate::api::as_window(|| route(&e, Method::Delete, &format!("api/instances/{aid}"), json!({})).unwrap());
    let r = rm(&bid).unwrap();
    assert_eq!(r["worktreeRemoved"], true, "{r}");
    assert!(!wt.exists());
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn ignored_files_outside_build_folders_keep_a_worktree() {
    let st = "!! node_modules/\n!! apps/web/.next/\n!! target/\n!! local.db\n!! apps/shop/uploads/\n?? x\n";
    assert_eq!(ignored_kept(st), ["local.db", "apps/shop/uploads/"]);
    assert!(ignored_kept("!! dist/\n!! __pycache__/\n").is_empty());
}

/// A project registered as `shop_feat` (an older Forge never recorded its tenant): its database is `shop_feat_dev`,
/// the plain name an instance `shop-feat` would get.
fn older_project(e: &Engine, tmp: &Path, id: &str) -> Project {
    let dir = tmp.join(id);
    std::fs::create_dir_all(&dir).unwrap();
    let p = Project {
        id: id.into(),
        name: id.into(),
        path: dir.to_string_lossy().replace('\\', "/"),
        stack: String::new(),
        stacks: vec![],
        kind: "app".into(),
        group_id: None,
        run_env: "dev".into(),
        folder: String::new(),
        created_at: store::now(),
    };
    e.store.insert_project(&p).unwrap();
    p
}

#[test]
fn a_typed_drop_never_reaches_another_projects_database() {
    let t = T::new("otherdb");
    let e = &t.e;
    e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts::default()).unwrap();
    let q = older_project(e, &t.tmp, "shop_feat");
    crate::engine::Tenants::provision_with(&*t.f, "postgres", &q.id, None).unwrap();
    e.store.delete_setting(crate::containers::TENANTS).unwrap();
    let (ip, notes) = t.instance("feat");
    assert_eq!(ip.id, "shop-feat");
    assert!(notes.iter().any(|n| n.contains("made on its first start") && n.contains("shop_feat")), "refused: {notes:?}");
    // Never made: no row of its own, so nothing to keep or drop.
    assert!(own_kinds(e, &ip.id).is_empty());
    assert!(e.store.resources(Some(&ip.id)).iter().all(|r| r.project_id.as_deref() != Some(ip.id.as_str())));
    let dropped = || t.f.calls().iter().filter(|c| c.starts_with("deprovision")).count();
    // A row an older build wrote before its refusal: a typed drop refuses and drops nothing.
    e.store.insert_resource(&Resource { id: format!("{}:postgres", ip.id), project_id: Some(ip.id.clone()), kind: "postgres".into(), name: "old".into(), mode: "shared".into(), info: json!({}) }).unwrap();
    let path = format!("api/instances/{}", ip.id);
    let (code, m) = crate::api::as_window(|| route(e, Method::Delete, &path, json!({"dropDatabase": true, "confirm": ip.name}))).unwrap_err();
    assert_eq!(code, 409, "{m}");
    assert!(m.contains("drops nothing"), "{m}");
    assert_eq!(dropped(), 0);
    assert!(e.store.project(&ip.id).is_some(), "nothing else happened either");
    // Kept: the leftover has no recorded name; dropping it (or one whose name an older build guessed) is refused.
    crate::api::as_window(|| route(e, Method::Delete, &path, json!({}))).unwrap();
    assert_eq!(leftovers(e)[0]["tenant"], Value::Null);
    let lpath = format!("api/instances/leftovers/{}", ip.id);
    assert_eq!(crate::api::as_window(|| route(e, Method::Delete, &lpath, json!({"confirm": ip.name}))).unwrap_err().0, 409);
    let mut m = e.store.setting(LEFTOVERS).unwrap();
    m[&ip.id]["tenant"] = json!("shop_feat");
    e.store.set_setting(LEFTOVERS, &m).unwrap();
    assert_eq!(crate::api::as_window(|| route(e, Method::Delete, &lpath, json!({"confirm": ip.name}))).unwrap_err().0, 409);
    assert_eq!(dropped(), 0);
    assert!(t.f.has("postgres", "shop_feat"), "the other project's database is there");
    t.done();
}

#[test]
fn a_leftover_whose_name_a_registered_project_now_has_stays() {
    let t = T::new("leftowner");
    let e = &t.e;
    e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts::default()).unwrap();
    let (ip, _) = t.instance("feat/x");
    let tn = own_recorded(e, &ip.id).unwrap();
    crate::api::as_window(|| route(e, Method::Delete, &format!("api/instances/{}", ip.id), json!({}))).unwrap();
    assert_eq!(leftovers(e)[0]["tenant"], tn.as_str());
    // The record now says another (registered) project owns that name.
    let q = older_project(e, &t.tmp, "other");
    let mut m = e.store.setting(crate::containers::TENANTS).unwrap();
    m[&tn] = json!(q.id);
    e.store.set_setting(crate::containers::TENANTS, &m).unwrap();
    let r = crate::api::as_window(|| route(e, Method::Delete, &format!("api/instances/leftovers/{}", ip.id), json!({"confirm": ip.name})));
    assert_eq!(r.unwrap_err().0, 409);
    assert!(t.f.has("postgres", &ip.id));
    t.done();
}

#[test]
fn an_agents_import_never_clears_the_database_blocker_and_the_first_start_still_provisions() {
    let t = T::new("agentimport");
    let e = &t.e;
    e.connect_with("shop", "api", "shared:postgres", None, &ConnectOpts { envs: Some(vec!["dev".into(), "local".into()]), ..Default::default() }).unwrap();
    let main_url = e.vault.values("project:shop", "local").unwrap()["DATABASE_URL"].clone();
    t.f.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let (ip, _) = t.instance("feat/x");
    let me = e.project(&ip.id).unwrap();
    assert!(own_recorded(e, &ip.id).is_none());
    // The person copied main's env file into the worktree; an agent imports it (no consent needed).
    std::fs::write(Path::new(&ip.path).join([".", "env"].concat()), format!("DATABASE_URL={main_url}\nPGDATABASE=shop_dev\nFLAG=1\n")).unwrap();
    let r = crate::mcp::call(e, "import_env", &json!({"projectId": ip.id, "env": "local"})).unwrap();
    assert!(r["imported"].as_array().unwrap().len() == 3, "{r}");
    let names = || crate::api::as_window(|| db_blockers(e, &me, "local", true)).into_iter().filter(|b| b.target.is_none()).map(|b| b.message).collect::<String>();
    assert!(names().contains("DATABASE_URL") && names().contains("PGDATABASE") && !names().contains("FLAG"), "{}", names());
    assert!(e.start_with(&ip.id, None, Some("local"), StartOpts { force: true, ..Default::default() }).is_err());
    assert!(e.sup.status(&ip.id, "api").is_none());
    // Docker answers again: the first start makes its own tenant, whatever the branch's values say.
    t.f.fail.store(false, std::sync::atomic::Ordering::SeqCst);
    prepare(e, &me).unwrap();
    assert!(t.f.has("postgres", &ip.id));
    let mine = e.vault.values(&format!("instance:{}", ip.id), "local").unwrap()["DATABASE_URL"].clone();
    assert!(mine != main_url && mine.contains("//shop_feat_x:"), "its own URL replaced the copy");
    assert!(!mine.contains(crate::containers::url_parts(&main_url).unwrap().password.as_str()), "never main's password");
    assert!(names().contains("PGDATABASE") && !names().contains("DATABASE_URL"), "{}", names());
    // Main's URL in the instance's own service or project layer blocks too.
    e.vault.set(&format!("service:{}:api", ip.id), "local", "DATABASE_URL", &main_url).unwrap();
    assert!(names().contains("DATABASE_URL"), "{}", names());
    e.vault.remove(&format!("service:{}:api", ip.id), "local", "DATABASE_URL").unwrap();
    e.vault.set(&format!("project:{}", ip.id), "local", "READ_URL", &main_url).unwrap();
    assert!(names().contains("READ_URL"), "{}", names());
    t.done();
}

#[test]
fn moved_env_files_of_an_instance_land_in_its_branch_layer() {
    let t = T::new("moveinst");
    let e = &t.e;
    let (ip, _) = t.instance("feat/x");
    std::fs::write(Path::new(&ip.path).join([".", "env"].concat()), "MOVED=1\n").unwrap();
    let file = [".", "env"].concat();
    let r = crate::mcp::call(e, "move_env_files", &json!({"projectId": ip.id, "files": [file]})).unwrap();
    assert!(r.to_string().contains("MOVED") || r["files"].as_array().is_some_and(|a| !a.is_empty()), "{r}");
    assert!(e.store.vault_envs(&format!("project:{}", ip.id)).is_empty(), "nothing under project:<instance>");
    let envs = e.store.vault_envs(&format!("instance:{}", ip.id));
    assert!(envs.iter().any(|v| e.vault.values(&format!("instance:{}", ip.id), v).unwrap().contains_key("MOVED")), "{envs:?}");
    // What an older build moved under project:<instance> is still read.
    e.vault.set(&format!("project:{}", ip.id), "dev", "OLD_MOVE", "1").unwrap();
    let vals = crate::ext::envplus::layers::layered_values(e, &e.project(&ip.id).unwrap(), &format!("{}:api", ip.id), "dev").unwrap();
    assert!(vals.contains_key("OLD_MOVE"));
    t.done();
}

#[cfg(unix)]
#[test]
fn window_only_names_are_never_stored_or_logged() {
    let t = T::new("stored");
    let (e, a) = (&t.e, t.a);
    e.vault.set("project:shop", "dev", "VITE_API_URL", &format!("http://localhost:{a}/x")).unwrap();
    let (ip, _) = t.instance("feat/x");
    e.store.update_project_field(&ip.id, "run_env", Some("dev")).unwrap();
    let rep = crate::api::as_window(|| e.start_full(&ip.id, None, Some("dev"), StartOpts::default())).unwrap();
    assert!(rep.notes.iter().any(|n| n.contains("VITE_API_URL")), "the live answer to the window names it: {:?}", rep.notes);
    let stored = e.progress(&ip.id).to_string();
    assert!(!stored.contains("VITE_API_URL") && stored.contains("Some values still point at shop"), "{stored}");
    let logs: Vec<String> = e.logs.tail(&ip.id, None, 200).into_iter().map(|l| l.text).collect();
    assert!(!logs.iter().any(|l| l.contains("VITE_API_URL")), "{logs:?}");
    e.stop(&ip.id, None).unwrap();
    // A switch told it is the window's (as a background switch is) answers with names; its record has none.
    e.vault.set("project:shop", "local", "PGDATABASE", "shop_dev").unwrap();
    let v = e.switch_env(&ip.id, "local", StartOpts { window: true, ..Default::default() }).unwrap();
    assert!(v["blockers"].to_string().contains("PGDATABASE"), "{v}");
    let stored = e.progress(&ip.id).to_string();
    assert!(!stored.contains("PGDATABASE") && stored.contains("Some values still point at shop"), "{stored}");
    let r = crate::ext::envplus::call(e, "environment_profile", &json!({"projectId": ip.id, "environment": "local", "check": true})).unwrap().unwrap();
    assert!(!r.to_string().contains("PGDATABASE"), "{r}");
    t.done();
}

#[test]
fn a_removed_projects_id_is_never_taken_by_an_instance() {
    let t = T::new("oldid");
    let e = &t.e;
    let old = older_project(e, &t.tmp, "shop-feat");
    e.vault.set("project:shop-feat", "dev", "SECRET", "x").unwrap();
    e.remove_project_with(&old.id, false, crate::engine::EnvFiles::Keep).unwrap();
    let (ip, _) = t.instance("feat");
    assert_eq!(ip.id, "shop-feat-2", "its values would be inherited");
    // A service value, or a tenant recorded for a project no longer here: the same.
    e.vault.set("service:shop-bar:api", "dev", "X", "1").unwrap();
    assert_eq!(t.instance("bar").0.id, "shop-bar-2");
    let mut m = e.store.setting(crate::containers::TENANTS).unwrap_or(json!({}));
    m["shop_baz"] = json!("shop-baz");
    e.store.set_setting(crate::containers::TENANTS, &m).unwrap();
    assert_eq!(t.instance("baz").0.id, "shop-baz-2");
    assert_eq!(t.instance("qux").0.id, "shop-qux");
    t.done();
}

#[test]
fn commands_and_steps_naming_mains_database_block() {
    let t = T::new("cmds");
    let e = &t.e;
    let (ip, _) = t.instance("feat/x");
    let me = e.project(&ip.id).unwrap();
    let shop = shop(e);
    profiles::set(e, &shop, "local", &json!({"hooks": [{"name": "migrate", "service": "api", "command": "psql -d shop_dev -f m.sql"}]}), true).unwrap();
    e.store.with(|c| c.execute("INSERT INTO service_env(service_id, env, enabled, command) VALUES('shop:web', 'local', 1, 'DATABASE_URL=postgres://u@127.0.0.1:18000/shop_dev node s.js')", [])).unwrap();
    refresh(e, &ip.id, false).unwrap();
    let b = e.readiness(&me, "local").0;
    let x = b.iter().find(|x| x.kind == "instance-database").unwrap_or_else(|| panic!("{b:?}"));
    assert_eq!(x.message, "web's command, the migrate step would make shop · feat/x use shop's database:");
    assert!(!format!("{b:?}").contains("psql"), "never the command's text");
    let m = e.start_with(&ip.id, None, Some("local"), StartOpts { force: true, ..Default::default() }).unwrap_err();
    assert!(m.contains("the migrate step"), "{m}");
    t.done();
}

#[test]
fn a_forced_start_never_runs_a_port_past_65535() {
    let t = T::new("forcedmore");
    let e = &t.e;
    let (ip, _) = t.instance("feat/x");
    e.add_service("shop", "big", "sleep 30", ".", Some(65480)).unwrap();
    let m = e.start_with(&ip.id, None, None, StartOpts { force: true, ..Default::default() }).unwrap_err();
    assert!(m.contains("would pass 65535"), "{m}");
    assert!(e.sup.status(&ip.id, "big").is_none());
    e.store.delete_service("shop:big").unwrap();
    t.done();
}

#[test]
fn the_folder_check_sees_files_whatever_the_git_config_says() {
    if platform::which("git").is_none() {
        return;
    }
    let tmp = std::env::temp_dir().join(format!("forge-inst-untracked-{}", crate::vault::random_hex(4)));
    let repo = tmp.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("package.json"), r#"{"scripts":{"dev":"node server.js"}}"#).unwrap();
    std::fs::write(repo.join(".gitignore"), "*.db\n").unwrap();
    sh(&repo, &["init", "-q"]);
    sh(&repo, &["config", "user.email", "t@example.com"]);
    sh(&repo, &["config", "user.name", "T"]);
    sh(&repo, &["config", "status.showUntrackedFiles", "no"]);
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    let mut e = Engine::open(tmp.join("d")).unwrap();
    Fake::install(&mut e);
    let p = e.add_project_with(&repo.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
    let v = create(&e, &p.id, Source::Branch { branch: "feat/u".into(), new_branch: true }).unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    let wt = PathBuf::from(e.project(&id).unwrap().path);
    let rm = || crate::api::as_window(|| route(&e, Method::Delete, &format!("api/instances/{id}"), json!({"removeWorktree": true})));
    std::fs::write(wt.join("notes.txt"), "x").unwrap();
    assert_eq!(rm().unwrap_err().0, 409, "an untracked file");
    std::fs::remove_file(wt.join("notes.txt")).unwrap();
    std::fs::write(wt.join("local.db"), "x").unwrap();
    let (code, m) = rm().unwrap_err();
    assert!(code == 409 && m.contains("local.db"), "{m}");
    std::fs::remove_file(wt.join("local.db")).unwrap();
    assert_eq!(rm().unwrap()["worktreeRemoved"], true);
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

/// A git repo with project `shop` in `apps/shop` (api on `a`, docs with a port in its command) and a Postgres
/// connection; the engine's tenants are the fake's.
fn git_shop(tag: &str) -> Option<(Engine, Arc<Fake>, PathBuf, PathBuf, Project, u16)> {
    platform::which("git")?;
    let tmp = std::env::temp_dir().join(format!("forge-inst-{tag}-{}", crate::vault::random_hex(4)));
    let repo = tmp.join("repo");
    let proj = repo.join("apps").join("shop");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("README.md"), "shop").unwrap();
    sh(&repo, &["init", "-q"]);
    sh(&repo, &["config", "user.email", "t@example.com"]);
    sh(&repo, &["config", "user.name", "T"]);
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "init"]);
    let mut e = Engine::open(tmp.join("d")).unwrap();
    let f = Fake::install(&mut e);
    let p = e.add_project_with(&proj.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
    for s in e.store.services(Some(&p.id)) {
        e.store.delete_service(&s.id).unwrap();
    }
    let a = base();
    e.add_service(&p.id, "api", "sleep 30", ".", Some(a)).unwrap();
    e.add_service(&p.id, "docs", &format!("python3 -m http.server {}", a + 50), ".", Some(a + 50)).unwrap();
    for env in ["local", "sandbox"] {
        crate::ext::envplus::layers::add_environment(&e, &p, env, None, None, None).unwrap();
    }
    e.connect_with(&p.id, "api", "shared:postgres", None, &ConnectOpts::default()).unwrap();
    Some((e, f, tmp, repo, p, a))
}

/// Row counts of every table a create writes, and the vault's.
fn footprint(e: &Engine) -> Vec<i64> {
    ["projects", "instances", "services", "service_env", "env_profiles", "env_environments", "resources", "edges", "links", "vault", "settings", "events"]
        .iter()
        .map(|t| e.store.with(|c| c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))).unwrap_or(-1))
        .collect()
}

#[test]
fn a_preview_says_what_create_would_give_and_changes_nothing() {
    let Some((e, f, tmp, repo, p, a)) = git_shop("preview") else { return };
    let before = (footprint(&e), git(&repo, &["worktree", "list", "--porcelain"]).1, git(&repo, &["branch", "--list"]).1, f.calls());
    let wt = e.data.join("worktrees").join("shop").join("feat-p");
    let v = crate::api::as_window(|| route(&e, Method::Post, "api/projects/shop/instances", json!({"branch": "feat/p", "newBranch": true, "preview": true}))).unwrap();
    assert_eq!(v["preview"], true);
    assert_eq!((v["id"].as_str(), v["name"].as_str(), v["slot"].as_u64(), v["portOffset"].as_u64()), (Some("shop-feat-p"), Some("shop · feat/p"), Some(1), Some(100)), "{v}");
    assert_eq!(v["makes"], json!({"worktree": true, "branch": true}));
    let api = v["services"].as_array().unwrap().iter().find(|s| s["name"] == "api").unwrap().clone();
    assert_eq!((api["mainPort"].as_u64(), api["port"].as_u64(), api["pinned"].as_bool()), (Some(u64::from(a)), Some(u64::from(a) + 100), Some(false)));
    let docs = v["services"].as_array().unwrap().iter().find(|s| s["name"] == "docs").unwrap().clone();
    assert_eq!((docs["port"].as_u64(), docs["pinned"].as_bool()), (Some(u64::from(a) + 50), Some(true)));
    assert!(docs["why"].as_str().unwrap().contains(&format!("port {}", a + 50)), "{docs}");
    assert_eq!(v["databases"], json!(["postgres"]));
    assert!(v["notes"].as_array().unwrap().iter().any(|n| n.as_str().unwrap().contains("has its own postgres database")));
    // Nothing written: no row, no folder, no branch, no worktree, no database.
    let after = (footprint(&e), git(&repo, &["worktree", "list", "--porcelain"]).1, git(&repo, &["branch", "--list"]).1, f.calls());
    assert_eq!(before, after);
    assert!(!wt.exists() && !e.data.join("worktrees").exists());
    // Where create refuses before writing, the preview says the same.
    let m = preview(&e, &p.id, &Source::Branch { branch: "feat/none".into(), new_branch: false }).unwrap_err();
    assert!(m.contains("no branch called feat/none"), "{m}");
    assert!(preview(&e, &p.id, &Source::Path(repo.to_string_lossy().into())).unwrap_err().contains("own checkout"));
    assert_eq!(footprint(&e), before.0);
    // Create gives what the preview said.
    let made = create(&e, &p.id, Source::Branch { branch: "feat/p".into(), new_branch: true }).unwrap();
    assert_eq!((made["id"].clone(), made["slot"].clone()), (v["id"].clone(), v["slot"].clone()));
    let ports = |x: &Value| x["services"].as_array().unwrap().iter().map(|s| (s["name"].as_str().unwrap().to_string(), s["port"].as_u64())).collect::<BTreeMap<_, _>>();
    assert_eq!(ports(&made), ports(&v));
    // Again for the same folder: the instance that is there.
    let again = preview(&e, &p.id, &Source::Path(wt.to_string_lossy().into())).unwrap();
    assert_eq!(again["existing"], "shop-feat-p");
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn worktrees_not_yet_in_forge_are_listed_and_the_main_checkout_is_marked() {
    let Some((e, f, tmp, repo, p, _)) = git_shop("wtlist") else { return };
    let before = (footprint(&e), f.calls());
    let mine = tmp.join("mine");
    sh(&repo, &["worktree", "add", "-q", "-b", "feat/b", &mine.to_string_lossy()]);
    let other = tmp.join("other");
    sh(&repo, &["worktree", "add", "-q", "--detach", &other.to_string_lossy()]);
    let v = route(&e, Method::Get, "api/projects/shop/worktrees", json!({})).unwrap();
    let rows = v.as_array().unwrap();
    assert_eq!(rows.len(), 3, "{v}");
    let main = rows.iter().find(|r| r["main"] == true).unwrap();
    assert_eq!(norm(Path::new(main["path"].as_str().unwrap())), norm(&repo));
    let b = rows.iter().find(|r| r["branch"] == "feat/b").unwrap();
    assert_eq!(norm(Path::new(b["folder"].as_str().unwrap())), norm(&mine.join("apps/shop")), "the project's folder inside it");
    assert_eq!((b["main"].as_bool(), b["exists"].as_bool()), (Some(false), Some(true)));
    assert!(rows.iter().any(|r| r["branch"].is_null() && r["main"] == false), "a detached one has no branch");
    assert_eq!((footprint(&e), f.calls()), before, "listing writes nothing");
    // Once it is an instance it is no longer offered.
    create(&e, &p.id, Source::Path(b["folder"].as_str().unwrap().into())).unwrap();
    let v = route(&e, Method::Get, "api/projects/shop/worktrees", json!({})).unwrap();
    assert!(!v.as_array().unwrap().iter().any(|r| r["branch"] == "feat/b"), "{v}");
    // Not for an instance, nor a folder outside git.
    assert!(worktrees(&e, "shop-feat-b").unwrap_err().contains("is an instance itself"));
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}
