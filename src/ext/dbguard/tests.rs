use super::*;
use crate::containers::tests::Fake;
use decide::GB;

fn engine(tag: &str) -> (Engine, PathBuf) {
    let dir = std::env::temp_dir().join(format!("forge-dbguard-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    (Engine::open(dir.join("data")).unwrap(), dir)
}

fn hex(s: &str) -> String {
    s.bytes().map(|b| format!("{b:02x}")).collect()
}

fn oid_of(name: &str) -> u32 {
    16000 + name.bytes().map(u32::from).sum::<u32>()
}

/// A scripted docker with one running postgres holding these (name, bytes, read-only, closed) databases.
fn pgc(dbs: &[(&str, u64, bool, bool)], volume: &str) -> Fake {
    let f = Fake::default();
    f.answer("ps", Ok("forge-postgres|running|postgres\n"));
    let t = |b: bool| if b { "t" } else { "f" };
    let rows: String = dbs.iter().map(|(n, b, ro, cl)| format!("{}|{}|{b}|{}|f|{}\n", oid_of(n), hex(n), t(*ro), t(*cl))).collect();
    f.answer("stdin forge-postgres SELECT d.oid", Ok(&rows));
    f.answer("system df", Ok(&format!(r#"[{{"Name":"forge-postgres","Size":"{volume}"}}]"#)));
    f
}

/// [`pgc`] with every database open.
fn pg(dbs: &[(&str, u64, bool)], volume: &str) -> Fake {
    let v: Vec<(&str, u64, bool, bool)> = dbs.iter().map(|(n, b, ro)| (*n, *b, *ro, false)).collect();
    pgc(&v, volume)
}

fn count(e: &Engine, k: &str) -> i64 {
    e.store.with(|c| c.query_row("SELECT COUNT(*) FROM events WHERE kind = ?1", [k], |r| r.get::<_, i64>(0))).unwrap()
}

fn last_event(e: &Engine, k: &str) -> String {
    e.store.with(|c| c.query_row("SELECT summary FROM events WHERE kind = ?1 ORDER BY id DESC LIMIT 1", [k], |r| r.get::<_, String>(0))).unwrap_or_default()
}

fn free(g: u64) -> Option<Free> {
    Some(Free { label: "C: drive (Windows)".into(), bytes: g * GB })
}

fn fl(g: u64) -> FreeLook {
    FreeLook { free: free(g), wsl: false, windows_seen: false }
}

fn caps_called(f: &Fake) -> Vec<String> {
    f.calls().into_iter().filter(|c| c.contains("SET default_transaction_read_only = on")).collect()
}

fn closes_called(f: &Fake) -> usize {
    f.calls().iter().filter(|c| c.contains("ALLOW_CONNECTIONS false")).count()
}

fn stopped_pg(f: &Fake) -> bool {
    f.calls().iter().any(|c| c == "stop -t 10 forge-postgres")
}

fn active(e: &Engine) -> Vec<String> {
    lk(&guard(e).active).keys().cloned().collect()
}

fn disk_warns(e: &Engine) -> Vec<String> {
    lk(&guard(e).disk_warns).keys().cloned().collect()
}

#[test]
fn the_start_check_says_how_much_is_free_and_why_it_stopped() {
    let (e, dir) = engine("gate");
    assert!(start_check(&e.store, "postgres", None).is_ok());
    assert!(start_check(&e.store, "postgres", free(40)).is_ok());
    let err = start_check(&e.store, "postgres", free(4)).unwrap_err();
    assert!(err.starts_with("C: drive (Windows) has only 4.0 GB free (Forge keeps at least 10 GB)") && err.contains("Free up space"), "{err}");
    set_stopped(&e.store, "postgres", Some(json!({"id": "db:postgres/bench", "text": "Forge stopped PostgreSQL."})));
    let err = start_check(&e.store, "postgres", free(400)).unwrap_err();
    assert!(err.starts_with("Forge stopped PostgreSQL.") && err.contains("raise the limit"), "{err}");
    assert!(start_check(&e.store, "mysql", free(400)).is_ok(), "only that container");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn free_space_is_the_fullest_drive_that_matters() {
    let d = |l: &str, f: u64| os::Drive { id: l.into(), label: l.into(), total: 1000 * GB, free: f * GB };
    assert_eq!(tightest(vec![d("Linux disk (WSL)", 700), d("C: drive (Windows)", 20)]).unwrap().label, "C: drive (Windows)");
    assert_eq!(tightest(vec![]), None);
    let probe = |p: &Path| -> Option<os::Drive> {
        match p.to_str()? {
            "/var/lib/docker" => Some(d("Linux disk (WSL)", 700)),
            "/mnt/c" => Some(d("C: drive (Windows)", 25)),
            "/mnt/e" => Some(d("E: drive (Windows)", 12)),
            "/home/me" => Some(d("Main drive", 300)),
            _ => None,
        }
    };
    let hosts = [PathBuf::from("/mnt/c"), PathBuf::from("/mnt/e")];
    let home = Path::new("/home/me");
    // WSL with Docker Engine in the distro: the WSL disk, C: and Docker Desktop's E:, the fullest wins.
    let local = DockerData::Local("/var/lib/docker".into());
    assert_eq!(free_space_with(&local, true, &hosts, home, &probe).unwrap().label, "E: drive (Windows)");
    // WSL with Docker Desktop: its data isn't here; the Windows drives are what counts (not the WSL disk).
    let dd = DockerData::Elsewhere("Docker Desktop keeps its data in its own disk".into());
    assert_eq!(free_space_with(&dd, true, &hosts[..1], home, &probe).unwrap().bytes, 25 * GB);
    // macOS / Linux with Docker Desktop: the home drive.
    assert_eq!(free_space_with(&dd, false, &[], home, &probe).unwrap().label, "Main drive");
    assert_eq!(free_space_with(&local, false, &[], home, &probe).unwrap().label, "Linux disk (WSL)");
    // WSL where no Windows drive can be read (not mounted, or its probe hung): said so (item 6).
    let l = free_look_with(&local, true, &[PathBuf::from("/mnt/z")], home, &probe);
    assert_eq!((l.free.map(|f| f.label), l.wsl, l.windows_seen), (Some("Linux disk (WSL)".to_string()), true, false));
    assert!(free_look_with(&local, true, &hosts, home, &probe).windows_seen);
    // `docker info` told apart, including a path this distro doesn't have.
    let yes = |_: &Path| true;
    let no = |_: &Path| false;
    assert_eq!(parse_docker_info("/var/lib/docker|Ubuntu 20.04.6 LTS\n", &yes), local);
    assert!(matches!(parse_docker_info("/var/lib/docker|Docker Desktop", &yes), DockerData::Elsewhere(_)));
    assert!(matches!(parse_docker_info("/var/lib/docker|Ubuntu", &no), DockerData::Elsewhere(w) if w.contains("isn't on this computer")));
    assert_eq!(parse_docker_info("", &yes), DockerData::Unknown);
}

/// A probe that hangs (a stuck 9p mount) is abandoned at its deadline, and no second one piles up behind it.
#[test]
fn a_hung_probe_is_abandoned() {
    let t0 = Instant::now();
    assert_eq!(within("test-hang", Duration::from_millis(200), || std::thread::sleep(Duration::from_secs(2))), None);
    assert!(t0.elapsed() < Duration::from_secs(1));
    let t0 = Instant::now();
    assert_eq!(within("test-hang", Duration::from_secs(5), || 1), None, "the stuck one still runs: not started again");
    assert!(t0.elapsed() < Duration::from_millis(100));
    std::thread::sleep(Duration::from_millis(2200));
    assert_eq!(within("test-hang", Duration::from_secs(5), || 7), Some(7));
}

/// The incident, replayed with the new rules: a benchmark database growing, then a nearly full C: drive.
#[test]
fn caps_warns_stops_once_per_crossing() {
    let (e, dir) = engine("tick");
    // The engine's data folder sits inside this folder: only the person may add it.
    let shop = crate::authority::with_caller(crate::authority::Caller::Window, || e.add_project(&dir.to_string_lossy())).unwrap();
    let mine = format!("{}_dev", crate::containers::tenant(&shop.id));
    tick_with(&e, &pg(&[("bench", 15 * GB, false), (&mine, 6 * GB, false), ("postgres", 8_000_000, false)], "22GB"), free(100));
    let f = pg(&[("bench", 25 * GB, false), (&mine, 6 * GB, false), ("postgres", 8_000_000, false)], "33GB");
    let snap = tick_with(&e, &f, free(100));
    assert_eq!(caps_called(&f).len(), 1, "{:?}", f.calls());
    assert!(caps_called(&f)[0].contains(&format!("oid = {}", oid_of("bench"))));
    assert!(snap.dbs.iter().find(|d| d.name == "bench").unwrap().read_only);
    assert_eq!(capped_list(&e.store), vec!["postgres/bench".to_string()]);
    assert_eq!(cap_states(&e.store)["postgres/bench"], Capped { base: 25 * GB, stage: 0, pending: false, lifting: false });
    let v = view(&e, &snap);
    let pgv = &v["containers"][0];
    assert_eq!(pgv["volumeBytes"], 33_000_000_000u64);
    let m = pgv["databases"].as_array().unwrap().iter().find(|d| d["name"] == mine.as_str()).unwrap();
    assert_eq!((m["forge"].as_bool(), m["project"].as_str()), (Some(true), Some(shop.name.as_str())));
    let bench = pgv["databases"].as_array().unwrap().iter().find(|d| d["name"] == "bench").unwrap();
    assert_eq!((bench["forge"].as_bool(), bench["cappedByForge"].as_bool(), bench["stage"].as_u64()), (Some(false), Some(true), Some(0)));
    let f2 = pg(&[("bench", 25 * GB, true), (&mine, 6 * GB, false)], "33GB");
    tick_with(&e, &f2, free(100));
    assert!(caps_called(&f2).is_empty());
    assert_eq!((count(&e, "db.capped"), count(&e, "db.size-warning"), count(&e, "resources.warning")), (1, 3, 0));
    let r = call(&e, "database_sizes", &json!({})).unwrap().unwrap();
    assert!(r["warnings"].as_array().unwrap().iter().any(|w| w["text"].as_str().unwrap().contains("bench")), "{r}");
    // Disk nearly full: containers stopped, one event per crossing.
    tick_with(&e, &f2, free(5));
    tick_with(&e, &f2, free(5));
    assert_eq!(f2.calls().iter().filter(|c| c.starts_with("stop -t 10 forge-postgres")).count(), 2);
    assert_eq!(count(&e, "db.disk-critical"), 1);
    tick_with(&e, &f2, free(100));
    tick_with(&e, &f2, free(5));
    assert_eq!(count(&e, "db.disk-critical"), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A database already over its cap at its container's first measurement only gets a warning; one created later is
/// capped at once.
#[test]
fn grace_only_for_what_was_there_first() {
    let (e, dir) = engine("grace");
    let f = pg(&[("storefront_dedup_keys", 27 * GB, false)], "28GB");
    tick_with(&e, &f, free(300));
    assert!(caps_called(&f).is_empty(), "never on first sight");
    assert_eq!(baselines(&e.store).get("postgres/storefront_dedup_keys"), Some(&(27 * GB)));
    let w = lk(&guard(&e).active).get("db:postgres/storefront_dedup_keys").unwrap().text.clone();
    assert!(w.contains("is already 27 GB, over its 20 GB limit; it becomes read-only if it grows past 29.7 GB or when you choose"), "{w}");
    // A 21 GB database created by hand between two looks: no grace (the old one keeps its own).
    let f = pg(&[("storefront_dedup_keys", 28 * GB, false), ("late", 21 * GB, false)], "49GB");
    tick_with(&e, &f, free(300));
    let c = caps_called(&f);
    assert!(c.len() == 1 && c[0].contains(&format!("oid = {}", oid_of("late"))), "{c:?}");
    // A container first measured later still gets the grace for what it held then.
    let (e2, dir2) = engine("grace-late-container");
    tick_with(&e2, &Fake::default(), free(300));
    let f = pg(&[("old", 27 * GB, false)], "28GB");
    tick_with(&e2, &f, free(300));
    assert!(caps_called(&f).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// Grace is given once per database, ever: what Forge has seen is a setting, so an engine started again gives no
/// new first-sight grace to a database that appeared (or crossed its cap) meanwhile (item 15).
#[test]
fn what_was_seen_survives_a_restart() {
    let (e, dir) = engine("seen");
    tick_with(&e, &pg(&[("app_dev", GB, false)], "2GB"), free(300));
    let (c, d) = seen(&e.store);
    assert!(c.contains("postgres") && d["postgres/app_dev"].oid == Some(oid_of("app_dev")));
    drop(e);
    // A new engine on the same data folder, with nothing in memory but what the settings hold.
    let e = Engine::open(dir.join("data")).unwrap();
    *lk(&guard(&e).last) = Snapshot::default();
    let f = pg(&[("app_dev", GB, false), ("bench", 25 * GB, false)], "27GB");
    tick_with(&e, &f, free(300));
    assert_eq!(caps_called(&f).len(), 1, "no first-sight grace after a restart: {:?}", f.calls());
    let _ = std::fs::remove_dir_all(&dir);
}

/// cap -> grows -> sessions ended -> grows -> closed -> grows -> container stopped -> start refused -> limit raised
/// -> starts -> stays up (item 3, item 4).
#[test]
fn the_escalation_ladder_end_to_end() {
    let (e, dir) = engine("ladder");
    tick_with(&e, &pg(&[("bench", 10 * GB, false)], "11GB"), free(300));
    let f = pg(&[("bench", 21 * GB, false)], "22GB");
    tick_with(&e, &f, free(300));
    assert_eq!(caps_called(&f).len(), 1);
    // Read-only, yet it grew 2 GB (a session turned it off): its sessions are ended.
    let f = pg(&[("bench", 23 * GB, true)], "24GB");
    tick_with(&e, &f, free(300));
    assert!(f.calls().iter().any(|c| c.contains(&format!("pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datid = {}", oid_of("bench")))));
    assert_eq!(count(&e, "db.sessions-ended"), 1);
    assert_eq!(cap_states(&e.store)["postgres/bench"].stage, decide::ENDED);
    // Still growing: that one database is closed (no connections, a superuser's neither), the container keeps running.
    let f = pg(&[("bench", 24 * GB, true)], "25GB");
    tick_with(&e, &f, free(300));
    assert_eq!((closes_called(&f), stopped_pg(&f)), (1, false));
    assert!(f.calls().iter().any(|c| c.contains("WITH ALLOW_CONNECTIONS false', datname) FROM pg_database WHERE oid = ") && c.contains("pg_terminate_backend")));
    assert_eq!((count(&e, "db.closed"), closed_list(&e.store)), (1, vec!["postgres/bench".to_string()]));
    // Closed and it still grows: only now PostgreSQL stops (data kept), and won't start.
    let f = pgc(&[("bench", 25 * GB, true, true)], "26GB");
    let snap = tick_with(&e, &f, free(300));
    assert!(stopped_pg(&f));
    assert_eq!(count(&e, "db.stopped"), 1);
    assert_eq!(cap_states(&e.store)["postgres/bench"].stage, STOPPED);
    assert_eq!(view(&e, &snap)["containers"][0]["databases"][0]["closedByForge"], true);
    let refused = start_check(&e.store, "postgres", free(300)).unwrap_err();
    assert!(refused.contains("kept growing") && refused.contains("Your data is kept"), "{refused}");
    // Allowing writes on a stopped container says so plainly (409 with what to do), not a 500.
    let (code, why) = writable(&e, &Fake::default(), "postgres", "bench", &json!({"capGb": 40})).unwrap_err();
    assert!(code == 409 && why.contains("Start again"), "{code} {why}");
    // Not over MCP or keyless HTTP; the person raises the limit in the window: it may start.
    let q = BTreeMap::new();
    assert_eq!(route(&e, &Method::Put, &["api", "databases", "limits"], &q, &json!({"perDatabaseCapGb": 40})).unwrap().unwrap_err().0, 403);
    assert!(start_check(&e.store, "postgres", free(300)).is_err());
    crate::api::as_window(|| route(&e, &Method::Put, &["api", "databases", "limits"], &q, &json!({"perDatabaseCapGb": 40})).unwrap()).unwrap();
    assert!(start_check(&e.store, "postgres", free(300)).is_ok());
    assert_eq!(cap_states(&e.store)["postgres/bench"], Capped { base: 25 * GB, stage: 0, pending: false, lifting: false }, "the ladder starts again from its size now");
    // It runs again, a little bigger (WAL replay): it stays up, three looks in a row.
    for extra in [0, 100 << 20, 200 << 20] {
        let f = pgc(&[("bench", 25 * GB + extra, true, true)], "26GB");
        tick_with(&e, &f, free(300));
        assert!(!stopped_pg(&f) && closes_called(&f) == 0 && caps_called(&f).is_empty(), "{:?}", f.calls());
    }
    // "I made room" does the same for one container, after a stop for the total.
    set_stopped(&e.store, "postgres", Some(json!({"id": "total", "text": "x"})));
    set_total(&e.store, Some(&TotalState { base: 60 * GB, ..Default::default() }));
    assert_eq!(route(&e, &Method::Post, &["api", "databases", "postgres", "start-again"], &q, &json!({})).unwrap().unwrap_err().0, 403);
    crate::api::as_window(|| route(&e, &Method::Post, &["api", "databases", "postgres", "start-again"], &q, &json!({})).unwrap()).unwrap();
    assert!(start_check(&e.store, "postgres", free(300)).is_ok());
    assert_eq!(total_state(&e.store), None, "the total's base is taken again from the next look");
    // Open again from the window: connections allowed, still read-only, its ladder from its size now.
    let f = pgc(&[("bench", 26 * GB, true, true)], "27GB");
    tick_with(&e, &f, free(300));
    assert_eq!(route(&e, &Method::Post, &["api", "databases", "postgres", "bench", "open-again"], &q, &json!({})).unwrap().unwrap_err().0, 403);
    assert_eq!(open_again(&e, &f, "postgres", "bench"), Ok(json!({"ok": true, "readOnly": true})));
    assert!(f.calls().iter().any(|c| c.contains("WITH ALLOW_CONNECTIONS true")));
    assert!(closed_list(&e.store).is_empty());
    assert_eq!(cap_states(&e.store)["postgres/bench"].base, 26 * GB);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The database's owner resets read-only (`ALTER DATABASE … RESET`): not a release. It is capped again at the
/// next look, one stage up, and the event says to raise the limit in Forge (item 2a).
#[test]
fn a_cap_removed_outside_forge_is_applied_again() {
    let (e, dir) = engine("released");
    tick_with(&e, &pg(&[("bench", 10 * GB, false)], "11GB"), free(300));
    tick_with(&e, &pg(&[("bench", 21 * GB, false)], "22GB"), free(300));
    // RESET by the tenant: not read-only any more, same size.
    let f = pg(&[("bench", 21 * GB, false)], "22GB");
    tick_with(&e, &f, free(300));
    assert_eq!(caps_called(&f).len(), 1, "capped again");
    assert_eq!(capped_list(&e.store), vec!["postgres/bench".to_string()]);
    assert_eq!(cap_states(&e.store)["postgres/bench"].stage, decide::ENDED);
    assert_eq!(count(&e, "db.uncapped"), 0);
    assert!(last_event(&e, "db.capped").contains("the limit was removed outside Forge; raise it in Forge's Databases page"));
    assert!(baselines(&e.store).is_empty());
    // Again: capped and closed.
    let f = pg(&[("bench", 21 * GB, false)], "22GB");
    tick_with(&e, &f, free(300));
    assert_eq!((caps_called(&f).len(), closes_called(&f)), (1, 1));
    let _ = std::fs::remove_dir_all(&dir);
}

/// A cap that times out on the host side may still land: the intent is written first and read back (item 10).
#[test]
fn a_cap_that_timed_out_is_reconciled() {
    let (e, dir) = engine("intent");
    tick_with(&e, &pg(&[("bench", 10 * GB, false)], "11GB"), free(300));
    let f = pg(&[("bench", 21 * GB, false)], "22GB");
    f.answer("stdin forge-postgres SELECT format('ALTER DATABASE", Err("timed out after 15 s"));
    tick_with(&e, &f, free(300));
    assert_eq!(cap_states(&e.store)["postgres/bench"], Capped { base: 21 * GB, stage: 0, pending: true, lifting: false });
    assert_eq!(count(&e, "db.capped"), 0);
    // It did land: read-only now is Forge's cap, not the start of anything else.
    let f = pg(&[("bench", 21 * GB, true)], "22GB");
    tick_with(&e, &f, free(300));
    assert!(caps_called(&f).is_empty());
    assert!(!cap_states(&e.store)["postgres/bench"].pending);
    // Had it not landed: made again at the same stage, never read as "removed outside Forge".
    let (e2, dir2) = engine("intent2");
    tick_with(&e2, &pg(&[("bench", 10 * GB, false)], "11GB"), free(300));
    let f = pg(&[("bench", 21 * GB, false)], "22GB");
    f.answer("stdin forge-postgres SELECT format('ALTER DATABASE", Err("timed out after 15 s"));
    tick_with(&e2, &f, free(300));
    let f = pg(&[("bench", 21 * GB, false)], "22GB");
    tick_with(&e2, &f, free(300));
    assert_eq!(caps_called(&f).len(), 1);
    assert_eq!(cap_states(&e2.store)["postgres/bench"], Capped { base: 21 * GB, stage: 0, pending: false, lifting: false });
    assert!(!last_event(&e2, "db.capped").contains("outside Forge"));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// OpenSearch has no read-only switch: its own volume ladder stops it; PostgreSQL is never capped for it.
#[test]
fn other_volumes_have_their_own_ladder_and_never_cap_postgres() {
    let (e, dir) = engine("vols");
    let both = |os_gb: u64| {
        let f = Fake::default();
        f.answer("ps", Ok("forge-postgres|running|postgres\nforge-opensearch|running|opensearch\n"));
        f.answer("stdin forge-postgres SELECT d.oid", Ok(&format!("{}|{}|{}|f|f|f\n", oid_of("a"), hex("a"), 15 * GB)));
        f.answer("system df", Ok(&format!(r#"[{{"Name":"forge-postgres","Size":"16GB"}},{{"Name":"forge-opensearch","Size":"{os_gb}GB"}}]"#)));
        f
    };
    let f = both(90);
    tick_with(&e, &f, free(300));
    assert!(!f.calls().iter().any(|c| c.starts_with("stop")));
    assert!(vol_bases(&e.store).contains_key("forge-opensearch"));
    let f2 = both(97);
    let snap = tick_with(&e, &f2, free(300));
    assert!(caps_called(&f2).is_empty(), "{:?}", f2.calls());
    assert!(f2.calls().iter().any(|c| c == "stop -t 10 forge-opensearch") && !stopped_pg(&f2), "{:?}", f2.calls());
    assert!(stopped_map(&e.store).contains_key("opensearch"));
    assert!(snap.total() < 20 * GB, "OpenSearch's volume isn't in the databases' total");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Docker that never answers: every look ends within its deadlines, a failed `ps` is never "nothing runs", and
/// three looks in a row raise `db.guard-blind` (item 5).
#[test]
fn a_hung_docker_is_reported_not_swallowed() {
    let (e, dir) = engine("hang");
    tick_with(&e, &pg(&[("a", GB, false)], "1GB"), free(300));
    assert!(guard(&e).known_running.load(Ordering::Relaxed));
    let f = Fake::default();
    *f.hang.lock().unwrap() = true;
    let t0 = Instant::now();
    let snap = tick_with(&e, &f, free(300));
    assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
    assert!(!snap.ps_ok && snap.failed() && snap.errors[0].starts_with("Docker didn't list its containers"), "{:?}", snap.errors);
    assert!(guard(&e).known_running.load(Ordering::Relaxed), "a hung ps is not \"nothing runs\"");
    assert!(f.timeouts.lock().unwrap().iter().all(|t| *t <= Duration::from_secs(20)));
    assert_eq!(next_look(&snap, &snap), FAST, "looks every 30 s while it can't see");
    assert!(guard(&e).busy.try_lock().is_ok(), "the busy lock was given back");
    tick_with(&e, &f, free(300));
    assert_eq!(count(&e, "db.guard-blind"), 0);
    tick_with(&e, &f, free(300));
    assert_eq!(count(&e, "db.guard-blind"), 1);
    assert!(active(&e).contains(&"guard-blind".to_string()));
    tick_with(&e, &f, free(300));
    assert_eq!(count(&e, "db.guard-blind"), 1, "once per episode");
    // A database query that times out (ps answered) counts too.
    let q = pg(&[("a", GB, false)], "1GB");
    q.answer("stdin forge-postgres SELECT d.oid", Err("timed out after 15 s"));
    let s = tick_with(&e, &q, free(300));
    assert_eq!(s.unmeasured, vec!["postgres".to_string()]);
    // Docker answers again.
    tick_with(&e, &pg(&[("a", GB, false)], "1GB"), free(300));
    assert_eq!(count(&e, "db.guard-sees"), 1);
    assert!(!active(&e).contains(&"guard-blind".to_string()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_disk_check_stops_without_measuring() {
    let (e, dir) = engine("disk");
    tick_with(&e, &pg(&[("a", GB, false)], "1GB"), free(300));
    let f = Fake::default();
    assert!(!disk_check(&e, &f, &fl(299)));
    assert!(disk_check(&e, &f, &fl(290)), "moved by more than 2 GB: time for a look");
    assert!(f.calls().is_empty(), "no docker call while there is room");
    disk_check(&e, &f, &fl(8));
    assert_eq!(f.calls(), vec!["stop -t 10 forge-postgres".to_string()]);
    assert_eq!(count(&e, "db.disk-critical"), 1);
    // Already stopped: no more docker calls, no second event.
    disk_check(&e, &f, &fl(7));
    assert_eq!(f.calls().len(), 1);
    assert_eq!(count(&e, "db.disk-critical"), 1);
    // A stop that failed is not recorded as done: tried again at the next check (item 9).
    let (e2, dir2) = engine("disk-fail");
    tick_with(&e2, &pg(&[("a", GB, false)], "1GB"), free(300));
    let f = Fake::default();
    f.answer("stop", Err("Error response from daemon: cannot stop container"));
    disk_check(&e2, &f, &fl(8));
    disk_check(&e2, &f, &fl(8));
    assert_eq!(f.calls().iter().filter(|c| c.starts_with("stop")).count(), 2);
    assert!(lk(&guard(&e2).last).containers.iter().any(|c| c.0 == "postgres" && c.1), "still running");
    // Free space that can't be read, or no Windows drive seen in WSL: standing warnings, one event each.
    let unknown = FreeLook { free: None, wsl: true, windows_seen: false };
    assert!(!disk_check(&e2, &Fake::default(), &unknown));
    disk_check(&e2, &Fake::default(), &unknown);
    assert_eq!(disk_warns(&e2), vec!["disk-unknown".to_string(), "windows-unseen".to_string()]);
    assert_eq!(count(&e2, "db.disk-unknown"), 2);
    let r = call(&e2, "database_sizes", &json!({})).unwrap().unwrap();
    assert!(r["warnings"].as_array().unwrap().iter().any(|w| w["text"].as_str().unwrap().contains("Forge can't see the Windows drive's free space")), "{r}");
    disk_check(&e2, &Fake::default(), &FreeLook { free: free(300), wsl: true, windows_seen: true });
    assert!(disk_warns(&e2).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir2);
}

/// A stop the guard decided on that failed is reported and tried again at the next look (item 9).
#[test]
fn a_failed_stop_is_retried() {
    let (e, dir) = engine("stop-fail");
    let f = Fake::default();
    f.answer("ps", Ok("forge-mysql|running|mysql\n"));
    f.answer("system df", Ok(r#"[{"Name":"forge-mysql","Size":"40GB"}]"#));
    tick_with(&e, &f, free(300));
    let grow = |gbs: u64, ok: bool| {
        let f = Fake::default();
        f.answer("ps", Ok("forge-mysql|running|mysql\n"));
        f.answer("system df", Ok(&format!(r#"[{{"Name":"forge-mysql","Size":"{gbs}GB"}}]"#)));
        if !ok {
            f.answer("stop", Err("cannot stop container"));
        }
        f
    };
    let f = grow(45, false);
    tick_with(&e, &f, free(300));
    assert!(f.calls().iter().any(|c| c == "stop -t 10 forge-mysql"));
    assert!(stopped_map(&e.store).is_empty() && count(&e, "db.stopped") == 0, "not recorded as stopped");
    assert!(active(&e).contains(&"stop:mysql".to_string()));
    let f = grow(46, true);
    tick_with(&e, &f, free(300));
    assert!(f.calls().iter().any(|c| c == "stop -t 10 forge-mysql"));
    assert!(stopped_map(&e.store).contains_key("mysql") && count(&e, "db.stopped") == 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn looks_speed_up_while_things_move() {
    let s = |total: u64, free_gb: u64, measured: bool| Snapshot {
        dbs: vec![],
        volumes: vec![("forge-postgres".into(), total)],
        measured: if measured { vec!["postgres".into()] } else { vec![] },
        free: free(free_gb),
        ps_ok: true,
        ..Default::default()
    };
    assert_eq!(next_look(&s(10 * GB, 300, true), &s(10 * GB, 300, true)), SLOW);
    assert_eq!(next_look(&s(10 * GB, 300, true), &s(13 * GB, 300, true)), FAST);
    assert_eq!(next_look(&s(10 * GB, 300, true), &s(10 * GB, 297, true)), FAST);
    assert_eq!(next_look(&s(10 * GB, 300, false), &s(13 * GB, 290, false)), SLOW, "no database container runs");
    // Anything but the window: one fresh look per 20 s (item 11).
    let t0 = Instant::now();
    let mut lf = None;
    assert!(fresh_allowed(&mut lf, t0, false, true));
    assert!(!fresh_allowed(&mut lf, t0 + Duration::from_secs(5), false, true));
    assert!(fresh_allowed(&mut lf, t0 + Duration::from_secs(5), true, true), "the window always");
    assert!(fresh_allowed(&mut lf, t0 + Duration::from_secs(21), false, true));
    assert!(fresh_allowed(&mut None, t0, false, false), "nothing to give instead");
}

#[test]
fn read_only_now_is_careful() {
    let (e, dir) = engine("ronow");
    let f = Fake::default();
    f.answer("ps", Ok("forge-postgres|running|postgres\n"));
    f.answer("stdin forge-postgres SELECT d.oid", Ok(&format!("5|{}|{}|f|f\n{}|{}|{}|t|f\n{}|{}|{}|f|f\n", hex("postgres"), GB, oid_of("theirs"), hex("theirs"), GB, oid_of("big"), hex("big"), 25 * GB)));
    tick_with(&e, &f, free(300));
    assert_eq!(read_only_now(&e, &f, "postgres", "postgres").unwrap_err().0, 400, "never the maintenance database");
    assert_eq!(read_only_now(&e, &f, "postgres", "theirs").unwrap_err().0, 409, "a person's stays theirs");
    assert!(!capped_list(&e.store).contains(&"postgres/theirs".to_string()));
    assert_eq!(read_only_now(&e, &f, "postgres", "big"), Ok(json!({"ok": true})));
    assert_eq!(capped_list(&e.store), vec!["postgres/big".to_string()]);
    let q = BTreeMap::new();
    assert_eq!(route(&e, &Method::Post, &["api", "databases", "postgres", "big", "readonly"], &q, &json!({})).unwrap().unwrap_err().0, 403);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn writes_come_back_only_for_forges_databases_and_with_room() {
    let (e, dir) = engine("writable");
    // The engine's data folder sits inside this folder: only the person may add it.
    let shop = crate::authority::with_caller(crate::authority::Caller::Window, || e.add_project(&dir.to_string_lossy())).unwrap();
    let mine = format!("{}_dev", crate::containers::tenant(&shop.id));
    tick_with(&e, &pg(&[("bench", GB, false), ("theirs", GB, true), (&mine, GB, true)], "2GB"), None);
    let f = pg(&[("bench", 25 * GB, false), ("theirs", GB, true), (&mine, GB, true)], "26GB");
    tick_with(&e, &f, None);
    assert_eq!(writable(&e, &f, "postgres", "theirs", &json!({})).unwrap_err().0, 409);
    // Read-only by someone else, on a database Forge made for a project: the window may lift it (item 10).
    assert_eq!(writable(&e, &f, "postgres", &mine, &json!({})), Ok(json!({"ok": true})));
    let r = writable(&e, &f, "postgres", "bench", &json!({})).unwrap_err();
    assert!(r.1.contains("over its limit of 20 GB"), "{}", r.1);
    assert!(writable(&e, &f, "postgres", "bench", &json!({"capGb": 40})).is_ok());
    assert!(f.calls().iter().any(|c| c.contains("RESET default_transaction_read_only") && c.contains(&format!("oid = {}", oid_of("bench")))));
    assert!(capped_list(&e.store).is_empty() && cap_states(&e.store).is_empty());
    assert_eq!(limits(&e.store).cap_of("postgres/bench"), 40 * GB);
    assert!(!lk(&guard(&e).active).contains_key("db:postgres/bench"));
    assert_eq!(writable(&e, &f, "postgres", "nope", &json!({})).unwrap_err().0, 404);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn routes_and_tool() {
    let (e, dir) = engine("routes");
    let q = BTreeMap::new();
    let l = route(&e, &Method::Get, &["api", "databases", "limits"], &q, &json!({})).unwrap().unwrap();
    assert_eq!((l["perDatabaseCapGb"].as_f64(), l["perVolumeCapGb"].as_f64()), (Some(20.0), Some(30.0)));
    let put = |b: Value| route(&e, &Method::Put, &["api", "databases", "limits"], &q, &b).unwrap();
    assert_eq!(put(json!({"totalCapGb": 80})), Err((403, "Only the person can do this, from the Forge window.".to_string())));
    assert_eq!(limits(&e.store).total_cap, 50 * GB, "nothing saved");
    for act in ["writable", "readonly", "open-again"] {
        assert_eq!(route(&e, &Method::Post, &["api", "databases", "postgres", "x", act], &q, &json!({})).unwrap().unwrap_err().0, 403);
    }
    let l = crate::api::as_window(|| put(json!({"totalCapGb": 80, "tempFileGb": 30}))).unwrap();
    assert_eq!((l["totalCapGb"].as_f64(), l["tempFileGb"].as_u64()), (Some(80.0), Some(30)));
    assert!(crate::api::as_window(|| put(json!({"totalCapGb": 0}))).is_err());
    assert!(crate::api::as_window(|| put(json!({"tempFileGb": 4096}))).is_err());
    assert!(crate::api::as_window(|| put(json!({"tempFileGb": 0.5}))).unwrap_err().1.contains("from 1 to 2047"));
    assert!(route(&e, &Method::Get, &["api", "nope"], &q, &json!({})).is_none());
    assert_eq!(tools().len(), 1);
    assert_eq!(tools()[0]["name"], "database_sizes");
    let d = tools()[0]["description"].as_str().unwrap().to_string();
    assert!(d.contains("a session can turn that off for itself") && d.contains("raise its own temp_file_limit"));
    assert_eq!(seg_decode("postgres%4016"), "postgres@16");
    assert_eq!(key_of_volume("forge-postgres-16"), "postgres@16");
    assert_eq!(key_of_volume("forge-opensearch"), "opensearch");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Live, read-only (`cargo test live_free_space -- --ignored --nocapture`): what this computer reports.
#[test]
#[ignore]
fn live_free_space() {
    println!("wsl: {} host drives: {:?}", os::in_wsl(), os::wsl_host_drives());
    println!("free: {:?}", free_look());
    println!("volumes: {:?}", measure::volumes(&Real));
    assert!(free_space().is_some());
}

/// The incident again, on a clock: a benchmark writes 2 GB every 15 s (133 MB/s) into one database of the shared
/// PostgreSQL from 15 GB up, and keeps writing after the cap (its session turned read-only off) and even after it
/// was closed. The loop runs the background's schedule: the disk check every 15 s, a look when free space jumped by
/// 2 GB or a look is due (30 s while things move, else 5 min). Prints at what size each line of defence acted.
#[test]
fn incident_replay_on_a_clock() {
    let (e, dir) = engine("replay");
    let rate = 2 * GB; // per 15 s
    let mut size = 15 * GB;
    let free0 = 300 * GB;
    let (mut capped_at, mut ended_at, mut closed_at, mut stopped_at) = (None, None, None, None);
    let mut running = true;
    let mut last_look: Option<u64> = None;
    let mut every = SLOW.as_secs();
    let mut t = 0u64;
    while t <= 1800 && stopped_at.is_none() {
        let fr = fl(free0.saturating_sub(size - 15 * GB) / GB);
        let quiet = Fake::default();
        let jumped = disk_check(&e, &quiet, &fr);
        if jumped || last_look.is_none_or(|l| t - l >= every) {
            let f = pgc(&[("bench", size, capped_at.is_some(), closed_at.is_some())], &format!("{}GB", (size + GB) / 1_000_000_000));
            let before = lk(&guard(&e).last).clone();
            let after = tick_with(&e, &f, fr.free);
            every = next_look(&before, &after).as_secs();
            last_look = Some(t);
            if capped_at.is_none() && !caps_called(&f).is_empty() {
                capped_at = Some((t, size));
            }
            if ended_at.is_none() && f.calls().iter().any(|c| c.contains("pg_terminate_backend") && !c.contains("ALTER")) {
                ended_at = Some((t, size));
            }
            if closed_at.is_none() && closes_called(&f) > 0 {
                closed_at = Some((t, size));
            }
            if stopped_pg(&f) {
                stopped_at = Some((t, size));
                running = false;
            }
        }
        if running {
            size += rate;
        }
        t += 15;
    }
    let gbs = |x: Option<(u64, u64)>| x.map(|(t, b)| format!("t={t}s at {:.1} GB", b as f64 / GB as f64)).unwrap_or("never".into());
    println!("replay: read-only {}, sessions ended {}, closed {}, PostgreSQL stopped {}", gbs(capped_at), gbs(ended_at), gbs(closed_at), gbs(stopped_at));
    // Each line holds within one look of 30 s of the one before.
    assert!(capped_at.unwrap().1 <= 24 * GB);
    assert!(ended_at.unwrap().1 <= 28 * GB);
    assert!(closed_at.unwrap().1 <= 32 * GB);
    assert!(stopped_at.unwrap().1 <= 36 * GB);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Slow growth (item 1): the incident's 57 GB temp spill at a crawl, in PostgreSQL's own `postgres` database (which
/// can't be made read-only), 2 GB per look from the total cap. Each look sees only 2 GB more than the last, under
/// the 2.5 GB that counts as growth, yet the total is compared with its base when it crossed: it ends in a stop.
#[test]
fn slow_growth_replay_ends_in_a_stop() {
    let (e, dir) = engine("slow");
    let mut maint = 48 * GB;
    let mut stopped_at = None;
    for look in 0..10 {
        let f = pg(&[("postgres", maint, false), ("app_dev", 2 * GB, false)], "1GB");
        tick_with(&e, &f, free(300));
        assert!(caps_called(&f).is_empty(), "app_dev didn't grow: never capped for the total");
        if stopped_pg(&f) {
            stopped_at = Some((look, maint + 2 * GB));
            break;
        }
        maint += 2 * GB;
    }
    let (look, total) = stopped_at.expect("stopped");
    println!("slow growth: PostgreSQL stopped at look {look}, total {:.0} GB", total as f64 / GB as f64);
    assert!(total <= 56 * GB, "{total}");
    assert!(stopped_map(&e.store)["postgres"]["text"].as_str().unwrap().contains("kept growing over their limit of 50 GB"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_watch_only_guard_turns_every_step_into_its_warning() {
    let step = |a: Action| watch_only(vec![a]).pop().unwrap();
    let (k, n, t) = ("postgres".to_string(), "x_dev".to_string(), "x_dev is over its limit.".to_string());
    for a in [
        Action::Cap { kind: k.clone(), name: n.clone(), oid: 5, bytes: GB, stage: 0, text: t.clone() },
        Action::EndSessions { kind: k.clone(), name: n.clone(), oid: 5, bytes: GB, text: t.clone() },
        Action::Close { kind: k.clone(), name: n.clone(), oid: 5, bytes: GB, stage: 2, text: t.clone() },
        Action::StopContainer { kind: k.clone(), id: "total".into(), text: t.clone(), dbs: vec![] },
        Action::StopAll { text: t.clone() },
    ] {
        match step(a) {
            Action::Warn { text, .. } => assert!(text.starts_with(&t) && text.contains("Watch-only"), "{text}"),
            _ => panic!("a watch-only guard must not act"),
        }
    }
    // What changes nothing passes through.
    assert!(matches!(step(Action::Baseline { id: "postgres/x_dev".into(), bytes: GB }), Action::Baseline { .. }));
    assert!(matches!(step(Action::Warn { id: "w".into(), text: t }), Action::Warn { .. }));
}

/// Delete from the Databases page: the person's, in the window, with the name typed; never the server's own
/// database; one Forge didn't make is dropped on its own and forgotten.
#[test]
fn delete_a_database() {
    let (e, dir) = engine("delete");
    let f = pg(&[("scratch", GB, false)], "2GB");
    tick_with(&e, &f, free(300));
    let q = BTreeMap::new();
    let seg = ["api", "databases", "postgres", "scratch"];
    assert_eq!(route(&e, &Method::Delete, &seg, &q, &json!({"confirm": "scratch"})).unwrap().unwrap_err().0, 403);
    assert_eq!(delete_db(&e, &f, "postgres", "scratch", Some("scrach")).unwrap_err().0, 400);
    assert_eq!(delete_db(&e, &f, "postgres", "postgres", Some("postgres")).unwrap_err().0, 400);
    assert_eq!(delete_db(&e, &f, "postgres", "nope", Some("nope")).unwrap_err().0, 404);
    assert_eq!(delete_db(&e, &f, "postgres", "scratch", Some("scratch")).unwrap()["deleted"], "scratch");
    assert!(f.calls().iter().any(|c| c.contains("DROP DATABASE IF EXISTS \"scratch\" WITH (FORCE)")), "{:?}", f.calls());
    assert!(!lk(&guard(&e).last).dbs.iter().any(|d| d.name == "scratch"));
    assert_eq!(count(&e, "db.deleted"), 1);
    let _ = std::fs::remove_dir_all(&dir);
}
