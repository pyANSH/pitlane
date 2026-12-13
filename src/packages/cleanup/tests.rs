use super::list::{Risk, docker_items, host_deps, pick, remove_deps_dir};
use super::*;
use crate::authority::{Caller, ToolGate, with_caller};
use crate::containers::tests::Fake;
use std::path::Path;
use std::sync::Arc;

const C_OLD: &str = "a1061b1ed7691d0b6dfd416724366fde34ca908ac0e9d36db4add59caa765847";
const C_DC: &str = "9b726774bb504706d97755218befd9b5499e35a53d27f2e45b7ac5390f986e9b";
const C_FORGE_DB: &str = "e83d6364ae1f1aa7fa58d0f34946bdfa1dba36b00add1dfc5eb10501c9f9a39b";
const C_RUNNING: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const I_DANGLING: &str = "sha256:e08bd8d5a6774025cff22e5db8361f6a5d023811e84d77d0033e47d44970cc94";
const I_DC_OLD: &str = "sha256:650ff8153447d257696648bc63a77522cf6e760145be45ce65a408a918229915";
const I_USED: &str = "sha256:366e1863bdeefd735562caf0ebb4c8b05b4cb37bd8eec60d516c9083209746a2";
const V_ANON: &str = "f862038d7c94d786714fd253fff3d6f862038d7c94d786714fd253fff3d6abcd";

/// `docker system df -v --format '{{json .}}'` in Docker 28's shapes.
fn df_json() -> String {
    let img = |id: &str, repo: &str, tag: &str, n: &str, unique: &str| json!({"Containers": n, "ID": id, "Repository": repo, "Tag": tag, "UniqueSize": unique, "CreatedSince": "2 days ago"});
    let ctr = |id: &str, name: &str, state: &str, labels: &str, size: &str| json!({"ID": id, "Names": name, "State": state, "Labels": labels, "Mounts": "", "Size": size, "Status": format!("{state} 2 days ago"), "Image": "x"});
    let vol = |name: &str, links: &str, size: &str, labels: &str| json!({"Name": name, "Links": links, "Size": size, "Labels": labels});
    json!({
        "Images": [img(I_DANGLING, "<none>", "<none>", "0", "41.41MB"), img(I_DC_OLD, "forge-dc-shop", "abc123", "0", "1.2GB"), img(I_USED, "forge-dc-shop", "def456", "1", "1.3GB")],
        "Containers": [
            ctr(C_OLD, "old-thing", "exited", "", "1MB"),
            ctr(C_DC, "forge-dc-shop-app-1", "exited", "com.docker.compose.project=forge-dc-shop", "20MB"),
            ctr(C_FORGE_DB, "forge-postgres", "exited", "forge.managed=1", "63B"),
            ctr(C_RUNNING, "forge-dc-shop", "running", "forge.project=shop", "5MB"),
        ],
        "Volumes": [
            vol(V_ANON, "0", "47.76MB", "com.docker.volume.anonymous="),
            vol("forge-dc-shop_node_modules", "0", "800MB", "com.docker.compose.project=forge-dc-shop"),
            vol("forge-dc-shop_pgdata", "0", "300MB", "com.docker.compose.project=forge-dc-shop"),
            vol("forge-dc-gone_node_modules", "0", "100MB", ""),
            vol("forge-postgres-16", "0", "2GB", ""),
            vol("storefront_cache", "0", "10MB", "com.docker.compose.project=storefront"),
            vol("forge-postgres", "1", "15GB", ""),
            vol("-f", "0", "1kB", ""),
        ],
        "BuildCache": [{"ID": "k1", "InUse": "false", "Shared": "false", "Size": "1.2GB"}, {"ID": "k2", "InUse": "true", "Size": "5MB"}],
    })
    .to_string()
}

fn known(root: &Path) -> Known {
    Known { projects: vec![("shop".into(), root.to_path_buf())], running: Default::default(), logs_dir: None }
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("forge-clean-{tag}-{}", crate::vault::random_hex(4)));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn docker_items_have_projects_sizes_and_risks() {
    let df = parse::df(&df_json()).unwrap();
    let items = docker_items(&df, &known(Path::new("/x/shop")));
    let get = |id: &str| items.iter().find(|i| i.id == id).unwrap_or_else(|| panic!("{id} missing: {items:?}"));
    assert_eq!(get(&format!("container:{C_OLD}")).risk, Risk::None);
    assert_eq!(get(&format!("container:{C_DC}")).project.as_deref(), Some("shop"));
    assert!(!items.iter().any(|i| i.id.contains(C_FORGE_DB) || i.id.contains(C_RUNNING)), "Forge's own database containers and running ones stay");
    assert_eq!(get(&format!("image:{I_DANGLING}")).risk, Risk::None);
    let old = get(&format!("image:{I_DC_OLD}"));
    assert_eq!((old.risk, old.project.as_deref(), old.bytes), (Risk::Rebuild, Some("shop"), Some(1_200_000_000)));
    assert!(!items.iter().any(|i| i.id.contains(I_USED)));
    assert_eq!(get("volume:forge-dc-shop_node_modules").risk, Risk::Rebuild);
    assert_eq!(get("volume:forge-dc-shop_pgdata").risk, Risk::Data);
    assert_eq!(get("volume:forge-dc-gone_node_modules").project, None);
    assert_eq!(get("volume:forge-postgres-16").risk, Risk::Data);
    assert_eq!(get("volume:storefront_cache").risk, Risk::Data, "someone else's named volume: may hold data");
    assert_eq!(get(&format!("volume:{V_ANON}")).risk, Risk::Rebuild);
    assert!(!items.iter().any(|i| i.id == "volume:forge-postgres" || i.id == "volume:-f"));
    assert_eq!(get("build-cache").bytes, Some(1_200_000_000));
    // Nothing named: everything but data.
    let p = pick(&items, None);
    assert!(p.iter().all(|i| i.risk != Risk::Data) && p.len() == items.iter().filter(|i| i.risk != Risk::Data).count());
    assert_eq!(pick(&items, Some(&["build-cache".to_string(), "nope".to_string()])).len(), 1);
}

fn fake_docker() -> Arc<Fake> {
    let f = Arc::new(Fake::default());
    f.answer("system df", Ok(&df_json()));
    f.answer("builder prune", Ok("Total reclaimed space: 1.2GB"));
    f
}

/// Every removal is one narrow command: no -f on rm / rmi / volume rm, never prune -a or system prune.
fn assert_narrow(f: &Fake) {
    for c in f.calls() {
        let bad = (c.starts_with("rm ") || c.starts_with("rmi ") || c.starts_with("volume rm")) && c.contains(" -f") || c.contains("system prune") || c.contains(" -a") && c.contains("prune");
        assert!(!bad, "{c}");
    }
}

#[test]
fn a_run_removes_what_was_picked_and_keeps_data_without_a_checkpoint() {
    let root = tmpdir("run");
    let f = fake_docker();
    let k = known(&root);
    let (items, errors) = list::list(&*f, &k, None);
    assert!(errors.is_empty(), "{errors:?}");
    let all: Vec<&Item> = items.iter().collect();
    let out = list::run(&*f, &k, &all, &|_, _| Err("no checkpoints".into()));
    assert!(out["skipped"].as_array().unwrap().iter().all(|s| s["why"] == "no checkpoints"));
    assert_eq!(out["skipped"].as_array().unwrap().len(), items.iter().filter(|i| i.risk == Risk::Data).count());
    let calls = f.calls();
    assert!(calls.contains(&format!("rm -- {C_OLD}")));
    assert!(calls.contains(&format!("rmi -- {I_DANGLING}")));
    assert!(calls.contains(&"volume rm -- forge-dc-shop_node_modules".to_string()));
    assert!(!calls.iter().any(|c| c.contains("pgdata") || c.contains("forge-postgres-16") || c.contains("storefront_cache")), "data volumes are never touched without a checkpoint");
    assert!(calls.contains(&"builder prune -f".to_string()));
    assert_narrow(&f);
    // With a checkpoint, a data volume goes, after one checkpoint per project.
    let n = std::sync::atomic::AtomicUsize::new(0);
    let data: Vec<&Item> = items.iter().filter(|i| i.id == "volume:forge-dc-shop_pgdata").collect();
    let out = list::run(&*f, &k, &data, &|p, _| {
        n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(format!("cp-{}", p.unwrap_or("")))
    });
    assert_eq!(out["removed"].as_array().unwrap().len(), 1);
    assert_eq!(out["checkpoints"]["shop"], "cp-shop");
    // Docker's "no such" is gone already, not a failure; a refusal is reported.
    let f2 = Fake::default();
    f2.answer("rm", Err("Error response from daemon: No such container: x"));
    f2.answer("rmi", Err("Error response from daemon: conflict: unable to delete (must be forced)"));
    let two: Vec<&Item> = items.iter().filter(|i| i.id == format!("container:{C_OLD}") || i.id == format!("image:{I_DANGLING}")).collect();
    let out = list::run(&f2, &k, &two, &|_, _| Err("x".into()));
    assert_eq!((out["removed"].as_array().unwrap().len(), out["failed"].as_array().unwrap().len()), (1, 1));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn host_dependency_folders_are_found_and_only_they_are_removed() {
    let root = tmpdir("host");
    std::fs::create_dir_all(root.join("node_modules/a")).unwrap();
    std::fs::write(root.join("node_modules/a/i.js"), "x".repeat(1000)).unwrap();
    std::fs::create_dir_all(root.join("api/.venv")).unwrap();
    std::fs::write(root.join("api/.venv/pyvenv.cfg"), "home = /usr\n").unwrap();
    std::fs::create_dir_all(root.join("venv")).unwrap(); // no pyvenv.cfg: not a virtualenv
    std::fs::create_dir_all(root.join("rs/target/debug")).unwrap();
    std::fs::write(root.join("rs/Cargo.toml"), "[package]\n").unwrap();
    std::fs::create_dir_all(root.join("docs/target")).unwrap(); // no Cargo.toml
    assert_eq!(host_deps(&root), ["api/.venv", "node_modules", "rs/target"]);
    let k = known(&root);
    let items = list::host_items(&k, Some("shop"));
    assert_eq!(items.iter().find(|i| i.name == "node_modules").unwrap().bytes, Some(1000));
    // A running project's folders are in use.
    let mut running = k.clone();
    running.running.insert("shop".into());
    assert!(list::host_items(&running, None).is_empty());
    assert!(remove_deps_dir(&root, "docs/target").is_err());
    assert!(remove_deps_dir(&root, "../x/node_modules").is_err());
    assert!(remove_deps_dir(&root, "src").is_err());
    #[cfg(unix)]
    {
        let outside = tmpdir("outside");
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("web/node_modules")).unwrap();
        assert!(remove_deps_dir(&root, "web/node_modules").is_err(), "a link is never followed");
        assert!(outside.exists());
        let _ = std::fs::remove_dir_all(outside);
    }
    remove_deps_dir(&root, "node_modules").unwrap();
    assert!(!root.join("node_modules").exists() && root.join("rs/Cargo.toml").exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn log_retention_keeps_today_and_drops_old_days_then_the_oldest_over_the_size() {
    let d = tmpdir("logs");
    let today = 20_000u64;
    for (day, kb) in [(today - 30, 10), (today - 3, 600), (today - 2, 600), (today - 1, 10), (today, 2000)] {
        std::fs::write(d.join(format!("web.{day}.log")), vec![b'x'; kb * 1024]).unwrap();
    }
    std::fs::write(d.join("notes.txt"), "keep").unwrap();
    // 14 days, 1 MB: the 30-day-old file goes, then the oldest until under 1 MB; today's stays whatever its size.
    let (n, freed) = disk::trim_logs(&d, 14, 1, today);
    let left: Vec<String> = {
        let mut v: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|f| f.file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    };
    assert_eq!(left, ["notes.txt".to_string(), format!("web.{today}.log")]);
    assert_eq!((n, freed), (4, (10 + 600 + 600 + 10) * 1024));
    let _ = std::fs::remove_dir_all(d);
}

fn engine_with(tag: &str, f: Arc<Fake>) -> (Engine, std::path::PathBuf) {
    let tmp = tmpdir(tag);
    let mut e = Engine::open(tmp.join("d")).unwrap();
    let sealer = crate::vault::Sealer::load(&tmp).unwrap();
    e.containers = crate::containers::Containers::with_cli(e.store.clone(), sealer, f);
    (e, tmp)
}

#[test]
fn agents_preview_freely_and_a_run_asks_the_person_with_sizes() {
    let f = fake_docker();
    let (e, tmp) = engine_with("mcp", f.clone());
    let call = |n: &str, a: Value| with_caller(Caller::agent(), || crate::mcp::call(&e, n, &a));
    assert!(call("cleanup_preview", json!({})).unwrap_err().contains("not installed"));
    crate::packages::install(&e, NAME, None).unwrap();
    let v = call("cleanup_preview", json!({})).unwrap();
    assert!(v["items"].as_array().unwrap().len() >= 8, "{v}");
    assert!(v["totals"]["bytes"].as_u64().unwrap() > 0);
    // The gate: a card naming items and sizes, never free.
    match with_caller(Caller::agent(), || crate::authority::tool_gate(&e, "cleanup_run", &json!({"items": ["build-cache"]}))) {
        ToolGate::Ask(sp) => {
            assert!(sp.title.contains("1 items") && sp.title.contains("GB"), "{}", sp.title);
            assert!(sp.lines.iter().any(|l| l.contains("Docker build cache")), "{:?}", sp.lines);
        }
        _ => panic!("cleanup_run must ask"),
    }
    // The person's own run (the window) goes straight through.
    let before = f.calls().len();
    let out = with_caller(Caller::Window, || run(&e, e.containers.cli(), None, Some(&["build-cache".to_string()])));
    assert_eq!(out["removed"].as_array().unwrap().len(), 1, "{out}");
    assert!(f.calls()[before..].iter().any(|c| c == "builder prune -f"));
    // HTTP: only the person.
    let seg = ["api", "cleanup", "run"];
    let r = with_caller(Caller::agent(), || route(&e, &Method::Post, &seg, &BTreeMap::new(), &json!({})).unwrap());
    assert_eq!(r.unwrap_err().0, 403);
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn archive_removes_the_projects_containers_and_deps_and_restore_brings_it_back() {
    let f = fake_docker();
    f.answer("ps -a", Ok(&format!("{C_DC}\tforge-dc-shop-app-1\tcom.docker.compose.project=forge-dc-shop\n{C_OLD}\told-thing\t\n")));
    let (e, tmp) = engine_with("archive", f.clone());
    crate::packages::install(&e, NAME, None).unwrap();
    let repo = tmp.join("shop");
    std::fs::create_dir_all(repo.join("node_modules/x")).unwrap();
    std::fs::write(repo.join("package.json"), r#"{"scripts":{"dev":"node s.js"}}"#).unwrap();
    let p = e.add_project(&repo.to_string_lossy()).unwrap();
    // The fake's report names the project `shop`; this project's id is its folder name.
    assert_eq!(p.id, "shop");
    let out = disk::archive(&e, e.containers.cli(), &p, &super::known(&e)).unwrap();
    let calls = f.calls();
    assert!(calls.contains(&format!("stop -- {C_DC}")) && calls.contains(&format!("rm -- {C_DC}")));
    assert!(!calls.contains(&format!("rm -- {C_OLD}")), "another project's container stays");
    assert!(calls.contains(&format!("rmi -- {I_DC_OLD}")));
    assert!(calls.contains(&"volume rm -- forge-dc-shop_node_modules".to_string()));
    assert!(!calls.iter().any(|c| c.contains("pgdata")), "kept without a checkpoint");
    assert!(out["failed"].as_array().unwrap().iter().any(|x| x["name"] == "forge-dc-shop_pgdata"));
    assert!(!repo.join("node_modules").exists() && repo.join("package.json").exists());
    assert_narrow(&f);
    assert!(!disk::archived(&e, &p.id).is_null());
    assert!(disk::archive(&e, e.containers.cli(), &p, &super::known(&e)).is_err(), "archived already");
    // The disk view says so.
    let v = disk::view(&e, e.containers.cli(), &p, &super::known(&e));
    assert!(v["archived"]["at"].is_i64(), "{v}");
    disk::restore(&e, &p, false).unwrap();
    assert!(disk::archived(&e, &p.id).is_null());
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}
