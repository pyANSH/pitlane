//! Against the real Docker on this computer. Off unless `FORGE_DOCKER_TESTS=1`. Compose projects are named
//! `forgetest-compose-…` and wiped at the end, even when an assertion fails (a guard wipes on drop).

use forge_compose::{Compose, ComposeFile, Keep, ResourceSpec, Target, generate_password, var_name};
use std::collections::BTreeMap;
use std::net::TcpStream;
use std::path::PathBuf;
use std::time::Duration;

fn enabled() -> bool {
    std::env::var("FORGE_DOCKER_TESTS").is_ok_and(|v| v == "1")
}

/// Wipes the target when dropped (also on panic), then removes the folder.
struct Cleanup {
    compose: Compose,
    target: Target,
    resources: Vec<ResourceSpec>,
    dir: PathBuf,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Err(e) = self.compose.wipe(&self.target, &self.resources) {
            eprintln!("cleanup failed: {e}");
        }
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("forgetest-compose-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn docker(args: &[&str]) -> String {
    let o = std::process::Command::new("docker").args(args).output().unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn valkey_and_postgres_up_stop_down_wipe() {
    if !enabled() {
        eprintln!("skipped: set FORGE_DOCKER_TESTS=1");
        return;
    }
    let dir = scratch("main");
    let file = ComposeFile::new(&dir, "shop");
    file.ensure().unwrap();
    let mut db = ResourceSpec::recipe("db", "postgres", None);
    db.image = Some("postgres:17.11-alpine".into());
    db.gives = [("DATABASE_URL".to_string(), "{url}".to_string())].into();
    let mut cache = ResourceSpec::recipe("cache", "valkey", None);
    cache.gives = [("REDIS_URL".to_string(), "{url}".to_string()), ("REDIS_PORT".into(), "{port}".into())].into();
    cache.keep = Keep::Session;
    let mut local = ResourceSpec::recipe("local", "sqlite", None);
    local.gives = [("SQLITE_URL".to_string(), "{url}".to_string())].into();
    file.add(&db).unwrap();
    file.add(&cache).unwrap();
    let resources = vec![db.clone(), cache.clone(), local.clone()];
    let compose = Compose::new("forgetest-compose", &dir, vec![file.path.clone()]).unwrap();
    let target = Target::new("shop", "local", None);
    let guard = Cleanup { compose: compose.clone(), target: target.clone(), resources: resources.clone(), dir: dir.clone() };
    assert_eq!(compose.name(&target).unwrap(), "forgetest-compose-shop-local");

    // Missing password: refused before Docker is touched.
    let e = compose.up(&target, &resources, &BTreeMap::new()).unwrap_err();
    assert!(e.message.contains("FORGE_DB_PASSWORD"), "{e}");

    let values: BTreeMap<String, String> = [(var_name("db", "PASSWORD"), generate_password(24)), (var_name("cache", "PASSWORD"), generate_password(24))].into();
    let report = compose.up(&target, &resources, &values).unwrap();
    let url = &report.values["db"]["DATABASE_URL"];
    assert!(url.starts_with("postgres://forge:") && url.ends_with("/shop"), "{url}");
    let port: u16 = report.values["cache"]["REDIS_PORT"].parse().unwrap();
    assert!(TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(3)).is_ok());
    assert!(report.values["local"]["SQLITE_URL"].ends_with("/.forge/data/local/local.sqlite"));
    for s in &report.status.services {
        assert!(s.ready(), "{s:?}");
        assert!(s.ports.iter().all(|p| p.host_ip == "127.0.0.1"), "{s:?}");
    }
    assert_eq!(report.status.volumes.len(), 2, "{:?}", report.status.volumes);

    // The password works and the database exists.
    let pg = report.status.services.iter().find(|s| s.service == "db").unwrap();
    let out = std::process::Command::new("docker")
        .args(["exec", "-e", "PGPASSWORD", &pg.container, "psql", "-h", "127.0.0.1", "-U", "forge", "-d", "shop", "-tAc", "select 41+1"])
        .env("PGPASSWORD", &values["FORGE_DB_PASSWORD"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42", "{}", String::from_utf8_lossy(&out.stderr));
    // Write a row so we can see data survive `stop`.
    let ok = std::process::Command::new("docker")
        .args(["exec", &pg.container, "psql", "-U", "forge", "-d", "shop", "-c", "create table keep_me(x int); insert into keep_me values (7);"])
        .status()
        .unwrap();
    assert!(ok.success());

    // Logs come back with values hidden.
    let logs = compose.logs(&target, "db", 50, &values).unwrap();
    assert!(!logs.contains(&values["FORGE_DB_PASSWORD"]));
    assert!(logs.contains("database system is ready"), "{logs}");

    // Stop: persistent data kept, the session resource's volume removed.
    compose.stop(&target, &resources).unwrap();
    let st = compose.ps(&target).unwrap();
    assert!(st.services.iter().all(|s| s.state != "running"), "{:?}", st.services);
    let vols: Vec<&str> = st.volumes.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(vols, vec!["forgetest-compose-shop-local_db-data"]);

    // Up again: the row is still there.
    let report = compose.up(&target, &resources, &values).unwrap();
    let pg = report.status.services.iter().find(|s| s.service == "db").unwrap();
    let out = docker(&["exec", &pg.container, "psql", "-U", "forge", "-d", "shop", "-tAc", "select x from keep_me"]);
    assert_eq!(out.trim(), "7");
    assert!(report.status.volumes.iter().any(|v| v.bytes.is_some_and(|b| b > 1_000_000)), "{:?}", report.status.volumes);

    // A second environment is separate: its own name, network and volumes.
    let other = Target::new("shop", "test", None);
    let r2 = compose.up(&other, &resources[1..2], &values).unwrap();
    assert_eq!(r2.status.project, "forgetest-compose-shop-test");
    compose.wipe(&other, &resources).unwrap();
    assert!(docker(&["ps", "-a", "-q", "--filter", "label=com.docker.compose.project=forgetest-compose-shop-test"]).trim().is_empty());

    // Down keeps the persistent volume; wipe removes everything.
    compose.down(&target, &resources).unwrap();
    assert!(docker(&["ps", "-a", "-q", "--filter", "label=com.docker.compose.project=forgetest-compose-shop-local"]).trim().is_empty());
    assert!(docker(&["volume", "ls", "-q"]).lines().any(|v| v == "forgetest-compose-shop-local_db-data"));
    compose.wipe(&target, &resources).unwrap();
    assert!(!docker(&["volume", "ls", "-q"]).lines().any(|v| v.starts_with("forgetest-compose-shop-local")));
    assert!(!docker(&["network", "ls", "--format", "{{.Name}}"]).lines().any(|v| v.starts_with("forgetest-compose-shop")));
    drop(guard);
}

#[test]
fn a_secret_in_the_file_is_refused_and_a_crash_is_reported() {
    if !enabled() {
        eprintln!("skipped: set FORGE_DOCKER_TESTS=1");
        return;
    }
    let dir = scratch("lint");
    let path = dir.join("compose.yaml");
    std::fs::write(&path, "services:\n  bad:\n    image: valkey/valkey:8.1-alpine\n    environment:\n      API_TOKEN: abc123\n").unwrap();
    let compose = Compose::new("forgetest-compose", &dir, vec![path.clone()]).unwrap();
    let target = Target::new("lint", "local", None);
    let _guard = Cleanup { compose: compose.clone(), target: target.clone(), resources: vec![], dir: dir.clone() };
    let e = compose.up(&target, &[], &BTreeMap::new()).unwrap_err();
    assert!(e.message.contains("line 5") && e.message.contains("API_TOKEN"), "{e}");

    // A container that exits at once: up says so, with its log.
    std::fs::write(&path, "services:\n  dies:\n    image: valkey/valkey:8.1-alpine\n    command: [\"sh\", \"-c\", \"echo going-away; exit 3\"]\n").unwrap();
    let mut c = compose.clone();
    c.timeouts.ready = Duration::from_secs(30);
    let e = c.up(&target, &[ResourceSpec::service("dies", "dies")], &BTreeMap::new()).unwrap_err();
    assert!(e.message.contains("dies stopped while starting") && e.message.contains("going-away"), "{e}");
}

#[test]
fn s3_buckets_are_made_at_start() {
    if !enabled() || std::env::var("FORGE_DOCKER_TESTS_S3").is_err() {
        eprintln!("skipped: set FORGE_DOCKER_TESTS=1 FORGE_DOCKER_TESTS_S3=1 (LocalStack is 1 GB)");
        return;
    }
    let dir = scratch("s3");
    let file = ComposeFile::new(&dir, "shop");
    let mut files = ResourceSpec::recipe("files", "s3", None);
    files.buckets = vec!["uploads".into(), "$EXPORT_BUCKET".into()];
    files.gives = forge_compose::default_gives("s3");
    file.add(&files).unwrap();
    let compose = Compose::new("forgetest-compose", &dir, vec![file.path.clone()]).unwrap();
    let target = Target::new("s3", "local", None);
    let _guard = Cleanup { compose: compose.clone(), target: target.clone(), resources: vec![files.clone()], dir: dir.clone() };
    let values: BTreeMap<String, String> = [("EXPORT_BUCKET".to_string(), "exports-dev".to_string())].into();
    let r = compose.up(&target, std::slice::from_ref(&files), &values).unwrap();
    assert_eq!(r.values["files"]["AWS_ACCESS_KEY_ID"], "test");
    let st = r.status.services.iter().find(|s| s.service == "files").unwrap();
    let ls = docker(&["exec", &st.container, "awslocal", "s3", "ls"]);
    assert!(ls.contains("uploads") && ls.contains("exports-dev"), "{ls}");
}
