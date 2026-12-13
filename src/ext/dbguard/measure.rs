//! Asking the containers how big things are. Every query goes through `containers::Cli` (scripted in tests) with
//! its own short deadline and output limit, so a stuck Docker can never hold the guard. The parsers are plain
//! functions. Sizes only: never a row's contents.
//!
//! Database names come back hex-encoded with their oid (PostgreSQL allows `|`, newlines, spaces, `:`, `$` and any
//! Unicode in a name), and PostgreSQL databases are acted on by oid, never by a name pasted into SQL.

use super::decide::Db;
use crate::containers::{Cli, MONGO_ROOT, MYSQL_ROOT, mongo_root_js, name_of, split_kind, tenant, tenant_owner};
use serde_json::{Value, json};
use std::time::Duration;

/// Deadline of one size query, and of one change (cap, lift, ending sessions).
pub const QUERY: Duration = Duration::from_secs(15);
/// `docker ps` and the like.
pub const QUICK: Duration = Duration::from_secs(10);
/// `docker system df -v` (slow on big volumes; runs beside the database queries).
pub const VOLUMES: Duration = Duration::from_secs(20);
/// Output kept from one query.
const MAX_OUT: usize = 1 << 20;

pub fn unhex(h: &str) -> Option<String> {
    let h = h.trim();
    if !h.len().is_multiple_of(2) {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..h.len()).step_by(2).map(|i| u8::from_str_radix(h.get(i..i + 2)?, 16).ok()).collect();
    Some(String::from_utf8_lossy(&bytes?).into_owned())
}

/// What a `default_transaction_read_only` setting turns on (PostgreSQL takes on/true/yes/1 and their prefixes).
const RO_ON: &str = "('default_transaction_read_only=on', 'default_transaction_read_only=true', 'default_transaction_read_only=yes', 'default_transaction_read_only=1', 'default_transaction_read_only=t', 'default_transaction_read_only=y')";

/// oid | name in hex | bytes | read-only set on the database | a role-level setting turns it off for some role |
/// closed (no connections allowed). Every database but `template0` (`postgres` and `template1` grow too).
fn pg_sizes() -> String {
    format!(
        "SELECT d.oid, encode(convert_to(d.datname, 'UTF8'), 'hex'), pg_database_size(d.oid), \
         EXISTS (SELECT 1 FROM pg_db_role_setting s, unnest(s.setconfig) c WHERE s.setdatabase = d.oid AND s.setrole = 0 AND lower(replace(c, ' ', '')) IN {RO_ON}), \
         EXISTS (SELECT 1 FROM pg_db_role_setting s, unnest(s.setconfig) c WHERE s.setrole <> 0 AND s.setdatabase IN (0, d.oid) AND lower(c) LIKE 'default_transaction_read_only=%' AND lower(replace(c, ' ', '')) NOT IN {RO_ON}), \
         NOT d.datallowconn \
         FROM pg_database d WHERE d.datname <> 'template0' ORDER BY 3 DESC"
    )
}

/// One PostgreSQL row: (oid, name, bytes, read-only on the database, a role overrides it, closed).
pub type PgRow = (u32, String, u64, bool, bool, bool);

/// `psql -tA` rows `oid|hex|bytes|t|f|f` (a row without the last field: open).
pub fn parse_pg_sizes(out: &str) -> Vec<PgRow> {
    out.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.trim().split('|').collect();
            if f.len() != 5 && f.len() != 6 {
                return None;
            }
            Some((f[0].parse().ok()?, unhex(f[1])?, f[2].parse().ok()?, f[3] == "t", f[4] == "t", f.get(5) == Some(&"t")))
        })
        .collect()
}

/// A client run inside the container that the container itself ends at the deadline (when the image has `timeout`):
/// a host-side deadline only ends the docker CLI, and the statement would go on. Always `timeout --foreground` (as
/// the database browser's `guarded`): plain `timeout` signals its own process group and leaves the client to be
/// reaped by the image's PID 1, which in the postgres image is the postmaster, and it crash-restarts the whole shared
/// server on an unknown child. `env` are leading `NAME=value ` words (ending in a space), `prog` the program and
/// its arguments.
pub fn bounded(env: &str, prog: &str, d: Duration) -> String {
    let n = d.as_secs().saturating_sub(1).max(1);
    format!("if command -v timeout >/dev/null 2>&1; then {env}timeout --foreground -s KILL {n} {prog}; else {env}{prog}; fi")
}

/// `psql <args>` as [`bounded`], with a statement timeout a second under the kill.
pub fn psql(args: &str, d: Duration) -> String {
    let ms = d.as_secs().saturating_sub(2).max(1) * 1000;
    bounded(&format!("PGOPTIONS='-c statement_timeout={ms}' "), &format!("psql {args}"), d)
}

const MYSQL_SIZES: &str = "SELECT HEX(s.schema_name), COALESCE(SUM(t.data_length + t.index_length), 0) FROM information_schema.schemata s LEFT JOIN information_schema.tables t ON t.table_schema = s.schema_name WHERE s.schema_name NOT IN ('mysql', 'information_schema', 'performance_schema', 'sys') GROUP BY s.schema_name;\n";

/// Rows `hexname<TAB or |>bytes` (warnings around them are skipped).
pub fn parse_hex_sizes(out: &str) -> Vec<(String, u64)> {
    out.lines()
        .filter_map(|l| {
            let (n, b) = l.split_once('\t').or_else(|| l.split_once('|'))?;
            Some((unhex(n)?, b.trim().parse::<f64>().ok()? as u64))
        })
        .collect()
}

const MONGO_SIZES: &str = "db.adminCommand({listDatabases: 1}).databases.forEach(d => print(Buffer.from(d.name, 'utf8').toString('hex') + '|' + d.sizeOnDisk));\n";

/// Docker's human sizes (`2.991MB`, `0B`, `1.2GB`, `N/A`): decimal units, as `docker system df` prints them.
pub fn parse_docker_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let i = s.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let n: f64 = s[..i].parse().ok()?;
    let m: f64 = match s[i..].trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "pb" => 1e15,
        _ => return None,
    };
    Some((n * m) as u64)
}

/// `docker system df -v --format '{{json .Volumes}}'`: the `forge-*` volumes and their sizes.
pub fn parse_volumes(out: &str) -> Vec<(String, u64)> {
    let v: Value = serde_json::from_str(out.trim()).unwrap_or(Value::Null);
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    let n = x["Name"].as_str()?;
                    n.starts_with("forge-").then(|| (n.to_string(), x["Size"].as_str().and_then(parse_docker_size).unwrap_or(0)))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The `forge-*` volumes (its own deadline: never holds up the database queries or the free-space check).
pub fn volumes(cli: &dyn Cli) -> Result<Vec<(String, u64)>, String> {
    cli.docker(&["system", "df", "-v", "--format", "{{json .Volumes}}"], VOLUMES).map(|o| parse_volumes(&o))
}

/// The Forge project a database belongs to (tenant naming), as (id, name). A tenant name Forge recorded for a
/// project (`dbTenants`, see `Containers::tenant_name`) belongs to that project only.
pub fn owner(kind: &str, db: &str, projects: &[(String, String)]) -> Option<(String, String)> {
    let t = match split_kind(kind).0 {
        "postgres" => db.strip_suffix("_dev")?,
        _ => db,
    };
    if let Some(pid) = tenant_owner(t) {
        return projects.iter().find(|(id, _)| *id == pid).cloned();
    }
    projects.iter().find(|(id, _)| tenant(id) == t).cloned()
}

/// The databases in one running container (`kind` is its key). `projects`: (id, name) of every Forge project.
pub fn databases(cli: &dyn Cli, kind: &str, projects: &[(String, String)]) -> Result<Vec<Db>, String> {
    let name = name_of(kind);
    let base = split_kind(kind).0;
    let mk = |n: String, bytes: u64, oid: Option<u32>, read_only: bool, overridden: bool, closed: bool| Db { project: owner(kind, &n, projects).map(|p| p.1), kind: kind.to_string(), name: n, bytes, read_only, overridden, oid, closed };
    Ok(match base {
        "postgres" => {
            let out = cli.exec_stdin_with(&name, &psql("-tA -U postgres", QUERY), &format!("{};\n", pg_sizes()), QUERY, MAX_OUT)?;
            parse_pg_sizes(&out).into_iter().map(|(oid, n, b, ro, ov, cl)| mk(n, b, Some(oid), ro, ov, cl)).collect()
        }
        "mysql" => {
            let (env, prog) = MYSQL_ROOT.split_once(" mysql").map(|(a, b)| (format!("{a} "), format!("mysql{b} -N"))).unwrap_or_default();
            parse_hex_sizes(&cli.exec_stdin_with(&name, &bounded(&env, &prog, QUERY), MYSQL_SIZES, QUERY, MAX_OUT)?).into_iter().map(|(n, b)| mk(n, b, None, false, false, false)).collect()
        }
        "mongo" => parse_hex_sizes(&cli.exec_stdin_with(&name, &bounded("", MONGO_ROOT, QUERY), &mongo_root_js(MONGO_SIZES), QUERY, MAX_OUT)?)
            .into_iter()
            .filter(|(n, _)| !matches!(n.as_str(), "admin" | "config" | "local"))
            .map(|(n, b)| mk(n, b, None, false, false, false))
            .collect(),
        _ => vec![],
    })
}

/// Kinds whose databases are measured.
pub fn measured(kind: &str) -> bool {
    matches!(split_kind(kind).0, "postgres" | "mysql" | "mongo")
}

const PG_TABLES: &str = "SELECT encode(convert_to(n.nspname || '.' || c.relname, 'UTF8'), 'hex'), pg_total_relation_size(c.oid), greatest(c.reltuples, 0)::bigint FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'm', 'p') AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%' ORDER BY 2 DESC LIMIT 15";

/// `psql -tA` rows `hex(schema.table)|bytes|row estimate`.
pub fn parse_tables(out: &str) -> Vec<Value> {
    out.lines()
        .filter_map(|l| {
            let mut it = l.split('|');
            let name = unhex(it.next()?)?;
            let bytes: u64 = it.next()?.trim().parse().ok()?;
            let rows: i64 = it.next()?.trim().parse().ok()?;
            Some(json!({"table": name, "bytes": bytes, "rowsEstimate": rows.max(0)}))
        })
        .collect()
}

/// libpq connection string for a database name, whatever it holds (a bare `-d name` with `=` in it would be read
/// as a connection string).
pub fn conninfo(db: &str) -> String {
    format!("dbname='{}'", db.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// The 15 biggest tables of one PostgreSQL database (with their indexes and TOAST), with row estimates.
pub fn top_tables(cli: &dyn Cli, kind: &str, db: &str) -> Result<Vec<Value>, String> {
    if split_kind(kind).0 != "postgres" {
        return Err("Biggest tables are shown for PostgreSQL databases".into());
    }
    if db.is_empty() || db.contains('\0') {
        return Err("no such database".into());
    }
    let out = cli.docker(&["exec", &name_of(kind), "psql", "-tA", "-U", "postgres", "-d", &conninfo(db), "-c", PG_TABLES], QUERY)?;
    Ok(parse_tables(&out))
}

/// Ends the database's sessions (but this one's).
fn end_sessions_sql(oid: u32) -> String {
    format!("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE datid = {oid} AND pid <> pg_backend_pid();\n")
}

/// Read-only on (new sessions get it) or reset, by oid; its sessions are ended so that applies now.
pub fn read_only_sql(oid: u32, on: bool) -> String {
    let set = if on { "SET default_transaction_read_only = on" } else { "RESET default_transaction_read_only" };
    format!("SELECT format('ALTER DATABASE %I {set}', datname) FROM pg_database WHERE oid = {oid}\\gexec\n{}", end_sessions_sql(oid))
}

/// Closed (no new connection, not even a superuser's; its sessions are ended) or open again, by oid.
pub fn connections_sql(oid: u32, allow: bool) -> String {
    let (to, end) = if allow { ("true", String::new()) } else { ("false", end_sessions_sql(oid)) };
    format!("SELECT format('ALTER DATABASE %I WITH ALLOW_CONNECTIONS {to}', datname) FROM pg_database WHERE oid = {oid}\\gexec\n{end}")
}

fn pg_change(cli: &dyn Cli, kind: &str, sql: &str) -> Result<(), String> {
    if split_kind(kind).0 != "postgres" {
        return Err("only PostgreSQL databases can be made read-only or closed".into());
    }
    cli.exec_stdin_with(&name_of(kind), &psql("-q -U postgres -v ON_ERROR_STOP=1", QUERY), sql, QUERY, 64 << 10).map(|_| ())
}

pub fn set_read_only(cli: &dyn Cli, kind: &str, oid: u32, on: bool) -> Result<(), String> {
    pg_change(cli, kind, &read_only_sql(oid, on))
}

/// Ends every session of a database (a session that turned read-only off for itself loses that).
pub fn end_sessions(cli: &dyn Cli, kind: &str, oid: u32) -> Result<(), String> {
    pg_change(cli, kind, &end_sessions_sql(oid))
}

/// Closes a database (`allow` false) or opens it again. Measuring goes on from the `postgres` database.
pub fn set_connections(cli: &dyn Cli, kind: &str, oid: u32, allow: bool) -> Result<(), String> {
    pg_change(cli, kind, &connections_sql(oid, allow))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::containers::tests::Fake;

    fn hex(s: &str) -> String {
        s.bytes().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn parsers() {
        let pg = parse_pg_sizes(&format!("16384|{}|7878323|f|f\n5|{}|7657139|f|f\n16400|{}|206000000000|t|t\nbad line\n", hex("storefront_dev"), hex("postgres"), hex("big")));
        assert_eq!(pg, vec![(16384, "storefront_dev".into(), 7878323, false, false, false), (5, "postgres".into(), 7657139, false, false, false), (16400, "big".into(), 206000000000, true, true, false)]);
        assert_eq!(parse_pg_sizes(&format!("7|{}|9|t|f|t\n", hex("shut"))), vec![(7, "shut".into(), 9, true, false, true)]);
        // Clients inside the container end themselves at the deadline (a host-side timeout only ends docker).
        let sh = psql("-tA -U postgres", QUERY);
        assert!(sh.contains("timeout --foreground -s KILL 14 psql -tA -U postgres") && !sh.contains("then PGOPTIONS='-c statement_timeout=13000' timeout -s") && sh.contains("statement_timeout=13000") && sh.contains("else PGOPTIONS"), "{sh}");
        assert!(connections_sql(9, false).contains("ALLOW_CONNECTIONS false', datname) FROM pg_database WHERE oid = 9") && connections_sql(9, false).contains("datid = 9"));
        assert!(!connections_sql(9, true).contains("pg_terminate_backend"));
        assert_eq!(parse_hex_sizes(&format!("mysql: [Warning] something\n{}\t16384\n{}\t0\n", hex("shop"), hex("empty"))), vec![("shop".into(), 16384), ("empty".into(), 0)]);
        assert_eq!(parse_hex_sizes(&format!("{}|40960\n{}|1.5e6\n", hex("admin"), hex("shop"))), vec![("admin".into(), 40960), ("shop".into(), 1_500_000)]);
        assert_eq!(parse_docker_size("2.991MB"), Some(2_991_000));
        assert_eq!(parse_docker_size("0B"), Some(0));
        assert_eq!(parse_docker_size("206.5GB"), Some(206_500_000_000));
        assert_eq!(parse_docker_size("12kB"), Some(12_000));
        assert_eq!(parse_docker_size("N/A"), None);
        let v = parse_volumes(r#"[{"Name":"forge-postgres","Size":"1.5GB"},{"Name":"other","Size":"9GB"},{"Name":"forge-postgres-16","Size":"N/A"}]"#);
        assert_eq!(v, vec![("forge-postgres".into(), 1_500_000_000), ("forge-postgres-16".into(), 0)]);
        assert!(parse_volumes("not json").is_empty());
        let t = parse_tables(&format!("{}|5368709120|5000000\n{}|8192|-1\n", hex("public.contacts"), hex("public.empty")));
        assert_eq!(t[0]["table"], "public.contacts");
        assert_eq!(t[1]["rowsEstimate"], 0);
    }

    /// Names PostgreSQL allows that broke the old `name|bytes` rows: a pipe, a newline, spaces, `:`/`$`, Unicode.
    #[test]
    fn odd_names_are_measured_and_capped_by_oid() {
        let names = ["a|b", "two\nlines", "with space", "c:$x", "données ü 数据", "q'uote\"d"];
        let rows: String = names.iter().enumerate().map(|(i, n)| format!("{}|{}|{}|f|f\n", 20000 + i, hex(n), (i as u64 + 1) << 30)).collect();
        let parsed = parse_pg_sizes(&rows);
        assert_eq!(parsed.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), names.to_vec());
        let f = Fake::default();
        f.answer("stdin forge-postgres SELECT d.oid", Ok(&rows));
        let d = databases(&f, "postgres", &[]).unwrap();
        assert_eq!(d.len(), names.len());
        assert!(d.iter().all(|x| x.cappable()), "every one can be made read-only");
        set_read_only(&f, "postgres", d[1].oid.unwrap(), true).unwrap();
        let call = f.calls().into_iter().find(|c| c.contains("ALTER DATABASE")).unwrap();
        // By oid, through format('%I'): the name itself never enters the SQL Forge writes.
        assert!(call.contains("FROM pg_database WHERE oid = 20001\\gexec") && call.contains("datid = 20001") && !call.contains("two"), "{call}");
        assert_eq!(conninfo("q'uote\\d"), "dbname='q\\'uote\\\\d'");
        assert_eq!(unhex("e695b0"), Some("数".into()));
        assert_eq!(unhex("abc"), None);
    }

    #[test]
    fn names_and_owners() {
        let ps = vec![("storefront".to_string(), "Storefront".to_string()), ("9lives".to_string(), "Nine".to_string())];
        assert_eq!(owner("postgres", "storefront_dev", &ps).map(|x| x.1), Some("Storefront".into()));
        assert_eq!(owner("postgres@16", "p9lives_dev", &ps).map(|x| x.1), Some("Nine".into()));
        assert_eq!(owner("postgres", "storefront", &ps), None);
        assert_eq!(owner("mysql", "storefront", &ps).map(|x| x.0), Some("storefront".into()));
        assert_eq!(owner("postgres", "storefront_bench", &ps), None);
    }

    /// Every guard query has a short deadline: a Docker that never answers costs 15 s at most, not forever.
    #[test]
    fn queries_have_deadlines() {
        let f = Fake::default();
        *f.hang.lock().unwrap() = true;
        let t0 = std::time::Instant::now();
        assert!(databases(&f, "postgres", &[]).unwrap_err().starts_with("timed out"));
        assert!(volumes(&f).is_err());
        assert!(set_read_only(&f, "postgres", 1, true).is_err());
        assert!(t0.elapsed() < Duration::from_secs(20));
        let ts = f.timeouts.lock().unwrap().clone();
        assert_eq!(ts, vec![QUERY, VOLUMES, QUERY]);
        // Root passwords never on the command line (they come from the container's environment).
        let f = Fake::default();
        let _ = databases(&f, "mysql", &[]);
        let _ = databases(&f, "mongo", &[]);
        let calls = f.calls();
        assert!(calls.iter().any(|c| c.contains("process.env.MONGO_INITDB_ROOT_PASSWORD")), "{calls:?}");
    }

    /// Live, by hand only (`cargo test live_cap_round_trip -- --ignored --nocapture`): on the real forge-postgres,
    /// a throwaway `forge_guard_test_<pid> x|y` database (an odd name on purpose) is created and walked through the
    /// ladder by oid: capped (an insert fails); read-only reset outside Forge (the SQL a database's owner can run)
    /// and the rules, from what is measured, put it back one stage up; closed (a new connection is refused, the
    /// superuser's too) while measuring goes on from `postgres`; opened again (connections work); dropped, and no
    /// `forge_guard_test_<pid>` database left. Nothing else in the container is touched (no look, no role).
    #[test]
    #[ignore]
    fn live_cap_round_trip() {
        use super::super::decide::{self, Capped, Limits, Past};
        use crate::containers::Real;
        let prefix = format!("forge_guard_test_{}", std::process::id());
        let db = format!("{prefix} x|y");
        let psql = |d: &str, sql: &str| Real.docker(&["exec", "forge-postgres", "psql", "-tA", "-U", "postgres", "-d", &conninfo(d), "-c", sql], Duration::from_secs(30));
        let mine = || databases(&Real, "postgres", &[]).and_then(|v| v.into_iter().find(|d| d.name == db).ok_or_else(|| "not measured".to_string()));
        psql("postgres", &format!("CREATE DATABASE \"{db}\"")).unwrap();
        let out = (|| {
            psql(&db, "CREATE TABLE t (x int); INSERT INTO t VALUES (1)")?;
            let m = mine()?;
            println!("measured {:?} = {} bytes, oid {:?}, read_only={}, closed={}", m.name, m.bytes, m.oid, m.read_only, m.closed);
            let oid = m.oid.ok_or("no oid")?;
            // 1. cap -> an insert is refused.
            set_read_only(&Real, "postgres", oid, true)?;
            let capped = psql(&db, "INSERT INTO t VALUES (2)");
            println!("insert after cap: {capped:?}");
            // 2. RESET outside Forge -> measured as not read-only -> the rules cap it again at the next stage.
            psql("postgres", &format!("ALTER DATABASE \"{db}\" RESET default_transaction_read_only"))?;
            let reset = mine()?;
            let id = reset.id();
            let lim = Limits { total_cap: 1 << 50, total_warn: 1 << 50, ..Limits::default() };
            let past = Past { capped: [(id.clone(), Capped { base: reset.bytes, stage: decide::CAPPED, ..Default::default() })].into(), ..Default::default() };
            let acts = decide::decide(std::slice::from_ref(&reset), &[], &["postgres".to_string()], &lim, None, &past);
            let again = acts.iter().find_map(|a| if let decide::Action::Cap { stage, oid: o, text, .. } = a { Some((*stage, *o, text.clone())) } else { None });
            println!("after RESET: read_only={} -> {again:?}", reset.read_only);
            let (stage, o, _) = again.clone().ok_or("not capped again")?;
            set_read_only(&Real, "postgres", o, true)?;
            let recapped = psql(&db, "INSERT INTO t VALUES (3)");
            println!("insert after re-cap (stage {stage}): {recapped:?}");
            // 3. close -> a new connection is refused, the superuser's too; measuring still works.
            set_connections(&Real, "postgres", oid, false)?;
            let refused = psql(&db, "SELECT 1");
            println!("connect after close: {refused:?}");
            let closed = mine()?;
            println!("measured while closed: {} bytes, closed={}", closed.bytes, closed.closed);
            // 4. open again -> a connection works (it stays read-only).
            set_connections(&Real, "postgres", oid, true)?;
            let opened = psql(&db, "SELECT count(*) FROM t");
            println!("connect after open again: {opened:?}");
            Ok::<_, String>((capped, reset.read_only, stage, recapped, refused, closed.closed, opened))
        })();
        let dropped = psql("postgres", &format!("DROP DATABASE \"{db}\" WITH (FORCE)"));
        let left = psql("postgres", &format!("SELECT count(*) FROM pg_database WHERE datname LIKE '{prefix}%'"));
        println!("dropped {db:?}: {:?}; left with the prefix: {left:?}", dropped.is_ok());
        let (capped, reset_ro, stage, recapped, refused, closed, opened) = out.unwrap();
        assert!(capped.unwrap_err().contains("read-only transaction"));
        assert!(!reset_ro);
        assert_eq!(stage, decide::ENDED);
        assert!(recapped.unwrap_err().contains("read-only transaction"));
        assert!(refused.unwrap_err().contains("not currently accepting connections"));
        assert!(closed);
        assert_eq!(opened.unwrap().trim().lines().last(), Some("1"));
        assert!(dropped.is_ok());
        assert_eq!(left.unwrap().trim(), "0");
    }
}
