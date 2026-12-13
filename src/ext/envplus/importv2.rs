//! `forge import-v2`: carries a v2 install (Postgres in the forge-stack-forge-db-1 container) over into v3's SQLite.
//!
//! There is no Postgres driver: each table comes out as JSON from `psql` inside the container (its local socket needs
//! no password), `SELECT coalesce(json_agg(t), '[]') FROM (...) t`. Read-only on the v2 side. On the v3 side a dry run
//! (the default) opens the database read-only and only counts; `--apply` writes in one transaction. Ids are kept and
//! rows whose id is already there are skipped, so running it twice is harmless.
//!
//! Not carried over: env values (v2 kept them outside its database: set them again in Forge's vault, or re-connect
//! the databases), check run history, shares, deploys, machines, notifications.

use rusqlite::{Connection, OpenFlags, OptionalExtension, Params, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

type R<T> = Result<T, String>;

pub const CONTAINER: &str = "forge-stack-forge-db-1";

/// v2 tables and what is read from each, in the order they are written (parents first).
pub const TABLES: &[(&str, &str)] = &[
    ("settings", "SELECT key, value FROM settings WHERE key IN ('projectFolders', 'editor')"),
    ("project_groups", "SELECT * FROM project_groups"),
    ("projects", "SELECT * FROM projects"),
    ("services", "SELECT * FROM services"),
    ("service_links", "SELECT * FROM service_links"),
    ("resources", "SELECT * FROM resources"),
    ("edges", "SELECT * FROM edges"),
    ("canvas_layouts", "SELECT * FROM canvas_layouts"),
    ("events", "SELECT * FROM events ORDER BY id DESC LIMIT 20000"),
    ("git_profiles", "SELECT * FROM git_profiles"),
    ("objectives", "SELECT * FROM objectives"),
    ("milestones", "SELECT * FROM milestones"),
    ("tasks", "SELECT * FROM tasks"),
    ("task_checks", "SELECT * FROM task_checks"),
    ("plan_proposals", "SELECT * FROM plan_proposals"),
    ("env_bases", "SELECT * FROM env_bases"),
];

pub fn sql_for(inner: &str) -> String {
    format!("SELECT coalesce(json_agg(t), '[]'::json) FROM ({inner}) t")
}

#[derive(Default)]
pub struct Source {
    pub tables: BTreeMap<String, Vec<Value>>,
    /// Tables this v2 doesn't have (an older install).
    pub missing: Vec<String>,
}

impl Source {
    pub fn rows(&self, t: &str) -> &[Value] {
        self.tables.get(t).map(Vec::as_slice).unwrap_or(&[])
    }

    /// `{"projects": [...], ...}`: the same shape the container gives (for tests and offline imports).
    pub fn from_json(v: &Value) -> R<Self> {
        let o = v.as_object().ok_or("expected an object of tables")?;
        let mut s = Source::default();
        for (t, _) in TABLES {
            match o.get(*t).and_then(|x| x.as_array()) {
                Some(a) => {
                    s.tables.insert(t.to_string(), a.clone());
                }
                None => s.missing.push(t.to_string()),
            }
        }
        Ok(s)
    }
}

/// The JSON `psql -At` printed (anything after it, like notices on stderr, is ignored).
pub fn parse_psql(out: &str) -> R<Vec<Value>> {
    let mut it = serde_json::Deserializer::from_str(out.trim_start()).into_iter::<Value>();
    match it.next() {
        Some(Ok(Value::Array(a))) => Ok(a),
        Some(Ok(_)) => Err("psql did not print a JSON array".into()),
        Some(Err(e)) => Err(format!("psql output: {e}")),
        None => Err("psql printed nothing".into()),
    }
}

/// Reads every table from the v2 container. SELECT only.
pub fn fetch(container: &str) -> R<Source> {
    let bin = crate::containers::engine().ok_or("Docker is not installed: v2's database runs in a Docker container")?;
    let mut s = Source::default();
    for (t, q) in TABLES {
        let mut c = std::process::Command::new(&bin);
        c.args(["exec", "-i", container, "psql", "-X", "-q", "-v", "ON_ERROR_STOP=1", "-U", "forge", "-d", "forge", "-At", "-c"]).arg(sql_for(q));
        let (code, out) = crate::supervisor::run_capture(&mut c, Duration::from_secs(180))?;
        if code != 0 {
            if out.contains("does not exist") && out.contains("relation") {
                s.missing.push(t.to_string());
                continue;
            }
            if out.contains("No such container") || out.contains("is not running") {
                return Err(format!("v2's database container `{container}` is not running (start v2's stack, or pass --container NAME)"));
            }
            return Err(format!("reading {t}: {}", out.trim().lines().last().unwrap_or("psql failed")));
        }
        s.tables.insert(t.to_string(), parse_psql(&out)?);
    }
    Ok(s)
}

// timestamps ---------------------------------------------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Postgres JSON timestamps (`2026-10-15T08:12:33.123456+00:00`, `...Z`, `...+05:30`) or epoch ms -> epoch ms.
pub fn ts_ms(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    let s = v.as_str()?;
    let num = |a: usize, b: usize| s.get(a..b).and_then(|x| x.parse::<i64>().ok());
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let mut ms = days_from_civil(y, mo, d) * 86_400_000;
    if s.len() <= 10 {
        return Some(ms);
    }
    let (h, mi, se) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    ms += ((h * 60 + mi) * 60 + se) * 1000;
    let rest = s.get(19..).unwrap_or("");
    let tz_at = rest.find(['+', '-', 'Z']).unwrap_or(rest.len());
    if let Some(frac) = rest[..tz_at].strip_prefix('.') {
        let f: String = frac.chars().chain("000".chars()).take(3).collect();
        ms += f.parse::<i64>().unwrap_or(0);
    }
    let tz = &rest[tz_at..];
    if let Some(sign) = tz.chars().next().filter(|c| *c == '+' || *c == '-') {
        let digits: String = tz[1..].chars().filter(char::is_ascii_digit).collect();
        let oh: i64 = digits.get(0..2).and_then(|x| x.parse().ok()).unwrap_or(0);
        let om: i64 = digits.get(2..4).and_then(|x| x.parse().ok()).unwrap_or(0);
        let off = (oh * 60 + om) * 60_000;
        ms -= if sign == '+' { off } else { -off };
    }
    Some(ms)
}

// the import ---------------------------------------------------------------------------------------------------------

#[derive(Default, Debug, Clone, PartialEq)]
pub struct Count {
    pub v2: usize,
    pub new: usize,
    pub existing: usize,
    /// Rows whose parent didn't come over (or clash with a v3 row under another id).
    pub skipped: usize,
}

#[derive(Default, Debug)]
pub struct Report {
    pub counts: Vec<(&'static str, Count)>,
    /// Project id -> env names whose connection URL v2 kept outside its database (not carried over).
    pub reconnect: BTreeMap<String, Vec<String>>,
    pub notes: Vec<String>,
}

#[cfg(test)]
impl Report {
    pub fn count(&self, t: &str) -> Count {
        self.counts.iter().find(|x| x.0 == t).map(|x| x.1.clone()).unwrap_or_default()
    }
}

struct Ctx<'a> {
    c: &'a Connection,
    dry: bool,
    made: HashSet<String>,
}

impl Ctx<'_> {
    fn has(&self, sql: &str, p: impl Params) -> bool {
        self.c.query_row(sql, p, |_| Ok(())).optional().ok().flatten().is_some()
    }
    fn known(&self, table: &str, key: &str, id: &str) -> bool {
        self.made.contains(&format!("{table}:{id}")) || self.has(&format!("SELECT 1 FROM {table} WHERE {key}=?"), [id])
    }
    fn insert(&mut self, table: &str, id: &str, sql: &str, p: impl Params) -> R<()> {
        if !self.dry {
            self.c.execute(sql, p).map_err(|e| format!("{table} {id}: {e}"))?;
        }
        self.made.insert(format!("{table}:{id}"));
        Ok(())
    }
}

fn st(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(s) => Some(s.clone()),
        Value::Null => None,
        x => Some(x.to_string()),
    }
}
fn txt(v: &Value, k: &str, default: &str) -> String {
    st(v, k).unwrap_or_else(|| default.to_string())
}
/// A jsonb / array column as JSON text.
fn js(v: &Value, k: &str, default: &str) -> String {
    match v.get(k) {
        None | Some(Value::Null) => default.to_string(),
        Some(x) => x.to_string(),
    }
}
fn ms(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(ts_ms)
}
fn flag(v: &Value, k: &str, default: bool) -> i64 {
    v.get(k).and_then(|x| x.as_bool()).unwrap_or(default) as i64
}
fn one_of(v: Option<String>, ok: &[&str], default: &str) -> String {
    v.filter(|x| ok.contains(&x.as_str())).unwrap_or_else(|| default.to_string())
}

/// The v2 folder name a path is under (longest match), else personal / work by its path.
fn folder_for(path: &str, folders: &[(String, String)]) -> String {
    folders
        .iter()
        .filter(|(_, root)| !root.is_empty() && (path == root || path.starts_with(&format!("{}/", root.trim_end_matches('/')))))
        .max_by_key(|(_, root)| root.len())
        .map(|(k, _)| k.clone())
        .unwrap_or_else(|| if path.contains("/work/") { "work".into() } else { "personal".into() })
}

/// Writes (or with `dry`, only counts) everything in `src` into the v3 database behind `c`.
pub fn run(c: &Connection, src: &Source, dry: bool) -> R<Report> {
    let mut x = Ctx { c, dry, made: HashSet::new() };
    let mut rep = Report::default();
    let now = crate::store::now();
    let mut pmap: HashMap<String, String> = HashMap::new();
    let mut smap: HashMap<String, String> = HashMap::new();
    // v3 service id -> its v3 project id (for the reconnect list).
    let mut sproj: HashMap<String, String> = HashMap::new();

    // settings: v2's folders are added where v3 has no folder of that name; the editor when v3 has none.
    let mut folders: Vec<(String, String)> = vec![];
    {
        let mut n = Count::default();
        for r in src.rows("settings") {
            let key = txt(r, "key", "");
            let val = r.get("value").cloned().unwrap_or(Value::Null);
            let cur: Option<Value> = c.query_row("SELECT value FROM settings WHERE key=?", [&key], |q| q.get::<_, String>(0)).optional().ok().flatten().and_then(|s| serde_json::from_str(&s).ok());
            match key.as_str() {
                "projectFolders" => {
                    let Some(o) = val.as_object() else { continue };
                    folders = o.iter().filter_map(|(k, v)| v.as_str().map(|p| (k.clone(), p.to_string()))).collect();
                    let mut merged = cur.as_ref().and_then(|v| v.as_object().cloned()).unwrap_or_default();
                    n.v2 += o.len();
                    for (k, v) in o {
                        if merged.contains_key(k) {
                            n.existing += 1;
                        } else {
                            merged.insert(k.clone(), v.clone());
                            n.new += 1;
                        }
                    }
                    if merged.len() != cur.as_ref().and_then(|v| v.as_object()).map(|o| o.len()).unwrap_or(0) {
                        x.insert("settings", &key, "INSERT INTO settings(key,value,updated_at) VALUES(?,?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at", params![key, Value::Object(merged).to_string(), now])?;
                    }
                }
                "editor" => {
                    n.v2 += 1;
                    if cur.is_some() {
                        n.existing += 1;
                    } else {
                        n.new += 1;
                        x.insert("settings", &key, "INSERT INTO settings(key,value,updated_at) VALUES(?,?,?)", params![key, val.to_string(), now])?;
                    }
                }
                _ => {}
            }
        }
        rep.counts.push(("settings", n));
    }

    // groups
    let mut n = Count::default();
    for r in src.rows("project_groups") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        if x.known("project_groups", "id", &id) {
            n.existing += 1;
            continue;
        }
        x.insert("project_groups", &id, "INSERT INTO project_groups(id,name,created_at) VALUES(?,?,?)", params![id, txt(r, "name", &id), ms(r, "created_at").unwrap_or(now)])?;
        n.new += 1;
    }
    rep.counts.push(("groups", n));

    // projects: ids and paths kept; a folder v3 already has under another id keeps v3's id.
    let mut n = Count::default();
    let mut gone = 0;
    for r in src.rows("projects") {
        n.v2 += 1;
        let (id, path) = (txt(r, "id", ""), txt(r, "path", ""));
        if x.known("projects", "id", &id) {
            pmap.insert(id.clone(), id);
            n.existing += 1;
            continue;
        }
        if let Some(other) = c.query_row("SELECT id FROM projects WHERE path=?", [&path], |q| q.get::<_, String>(0)).optional().ok().flatten() {
            rep.notes.push(format!("v2 project {id} is v3's {other} (same folder)"));
            pmap.insert(id, other);
            n.existing += 1;
            continue;
        }
        if !std::path::Path::new(&path).is_dir() {
            gone += 1;
        }
        let group = st(r, "group_id").filter(|g| x.known("project_groups", "id", g));
        x.insert(
            "projects",
            &id,
            "INSERT INTO projects(id,name,path,stack,stacks,kind,group_id,run_env,git_profile,scout,folder,created_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                id,
                txt(r, "name", &id),
                path,
                txt(r, "stack", "unknown"),
                js(r, "stacks", "[]"),
                one_of(st(r, "kind"), &["app", "mcp"], "app"),
                group,
                txt(r, "run_env", "dev"),
                st(r, "git_profile"),
                r.get("scout").filter(|v| !v.is_null()).map(|v| v.to_string()),
                folder_for(&path, &folders),
                ms(r, "created_at").unwrap_or(now)
            ],
        )?;
        pmap.insert(id.clone(), id);
        n.new += 1;
    }
    if gone > 0 {
        rep.notes.push(format!("{gone} new project folders are not on this computer (paths kept as in v2)"));
    }
    rep.counts.push(("projects", n));

    // services
    let mut n = Count::default();
    for r in src.rows("services") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let Some(pid) = st(r, "project_id").and_then(|p| pmap.get(&p).cloned()) else {
            n.skipped += 1;
            continue;
        };
        let name = txt(r, "name", "app");
        if x.known("services", "id", &id) {
            let owner = c.query_row("SELECT project_id FROM services WHERE id=?", [&id], |q| q.get::<_, String>(0)).optional().ok().flatten();
            sproj.insert(id.clone(), owner.unwrap_or_else(|| pid.clone()));
            smap.insert(id.clone(), id);
            n.existing += 1;
            continue;
        }
        if let Some(other) = c.query_row("SELECT id FROM services WHERE project_id=? AND name=?", params![pid, name], |q| q.get::<_, String>(0)).optional().ok().flatten() {
            sproj.insert(other.clone(), pid.clone());
            smap.insert(id, other);
            n.existing += 1;
            continue;
        }
        let port = r.get("port").and_then(|p| p.as_i64()).filter(|p| (1..=65535).contains(p));
        x.insert(
            "services",
            &id,
            "INSERT INTO services(id,project_id,name,kind,command,cwd,port,framework,stack,internal_only,runner,created_at) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                id,
                pid,
                name,
                one_of(st(r, "kind"), &["app", "worker", "cron", "gateway"], "app"),
                txt(r, "command", ""),
                txt(r, "cwd", "."),
                port,
                st(r, "framework"),
                st(r, "stack"),
                flag(r, "internal_only", false),
                txt(r, "runner", "host"),
                ms(r, "created_at").unwrap_or(now)
            ],
        )?;
        sproj.insert(id.clone(), pid);
        smap.insert(id.clone(), id);
        n.new += 1;
    }
    rep.counts.push(("services", n));

    // links
    let mut n = Count::default();
    for r in src.rows("service_links") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let (Some(from), Some(to)) = (st(r, "from_service_id").and_then(|s| smap.get(&s).cloned()), st(r, "to_service_id").and_then(|s| smap.get(&s).cloned())) else {
            n.skipped += 1;
            continue;
        };
        let env_name = txt(r, "env_name", "");
        if x.known("service_links", "id", &id) || x.has("SELECT 1 FROM service_links WHERE from_service_id=? AND env_name=?", params![from, env_name]) {
            n.existing += 1;
            continue;
        }
        x.insert("service_links", &id, "INSERT INTO service_links(id,from_service_id,to_service_id,env_name,path,created_at) VALUES(?,?,?,?,?,?)", params![id, from, to, env_name, txt(r, "path", ""), ms(r, "created_at").unwrap_or(now)])?;
        n.new += 1;
    }
    rep.counts.push(("links", n));

    // resources: marked, their URLs were not in v2's database. A kind v3 has no container for is external.
    let mut n = Count::default();
    for r in src.rows("resources") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let pid = match st(r, "project_id") {
            Some(p) => match pmap.get(&p) {
                Some(v) => Some(v.clone()),
                None => {
                    n.skipped += 1;
                    continue;
                }
            },
            None => None,
        };
        if x.known("resources", "id", &id) {
            n.existing += 1;
            continue;
        }
        let kind = txt(r, "kind", "external");
        let mut mode = one_of(st(r, "mode"), &["shared", "dedicated", "external"], "external");
        if mode != "external" && crate::containers::kind(&kind).is_none() {
            mode = "external".into();
        }
        let mut info = r.get("info").and_then(|v| v.as_object().cloned()).unwrap_or_default();
        info.insert("importedFromV2".into(), json!(true));
        info.insert("urlIn".into(), json!("v2"));
        info.insert("note".into(), json!("its connection URL was not carried over from v2: re-connect this database on the canvas, or set it in Forge's vault"));
        x.insert(
            "resources",
            &id,
            "INSERT INTO resources(id,project_id,kind,name,mode,info,created_at) VALUES(?,?,?,?,?,?,?)",
            params![id, pid, kind, txt(r, "name", &kind), mode, Value::Object(info).to_string(), ms(r, "created_at").unwrap_or(now)],
        )?;
        n.new += 1;
    }
    rep.counts.push(("resources", n));

    // edges (connections): names kept, values were not in v2's database.
    let mut n = Count::default();
    for r in src.rows("edges") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let rid = txt(r, "resource_id", "");
        let Some(sid) = st(r, "service_id").and_then(|s| smap.get(&s).cloned()).filter(|_| x.known("resources", "id", &rid)) else {
            n.skipped += 1;
            continue;
        };
        let env_name = txt(r, "env_name", "DATABASE_URL");
        if x.known("edges", "id", &id) || x.has("SELECT 1 FROM edges WHERE service_id=? AND env_name=?", params![sid, env_name]) {
            n.existing += 1;
            continue;
        }
        x.insert(
            "edges",
            &id,
            "INSERT INTO edges(id,service_id,resource_id,env_name,secret_path,created_at) VALUES(?,?,?,?,?,?)",
            params![id, sid, rid, env_name, txt(r, "secret_path", &format!("dev:/{env_name}")), ms(r, "created_at").unwrap_or(now)],
        )?;
        let pid = sproj.get(&sid).cloned().unwrap_or_default();
        let names = rep.reconnect.entry(pid).or_default();
        if !names.contains(&env_name) {
            names.push(env_name);
        }
        n.new += 1;
    }
    rep.counts.push(("connections", n));

    // canvas layouts
    let mut n = Count::default();
    for r in src.rows("canvas_layouts") {
        n.v2 += 1;
        let scope = txt(r, "scope", "");
        if x.known("canvas_layouts", "scope", &scope) {
            n.existing += 1;
            continue;
        }
        x.insert(
            "canvas_layouts",
            &scope,
            "INSERT INTO canvas_layouts(scope,direction,positions,collapsed,updated_at) VALUES(?,?,?,?,?)",
            params![scope, one_of(st(r, "direction"), &["RIGHT", "DOWN"], "RIGHT"), js(r, "positions", "{}"), js(r, "collapsed", "[]"), ms(r, "updated_at").unwrap_or(now)],
        )?;
        n.new += 1;
    }
    rep.counts.push(("canvas layouts", n));

    // events: each keeps its v2 id in data (so it's never imported twice); then ids are renumbered by time, so
    // History (newest id first) shows them where they happened.
    let mut n = Count::default();
    let seen: HashSet<i64> = c
        .prepare("SELECT json_extract(data, '$.v2id') FROM events WHERE data LIKE '%v2id%'")
        .and_then(|mut s| s.query_map([], |q| q.get::<_, Option<i64>>(0))?.collect::<Result<Vec<_>, _>>())
        .map(|v| v.into_iter().flatten().collect())
        .unwrap_or_default();
    for r in src.rows("events") {
        n.v2 += 1;
        let v2id = r.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
        if seen.contains(&v2id) {
            n.existing += 1;
            continue;
        }
        let mut data = r.get("data").and_then(|v| v.as_object().cloned()).unwrap_or_default();
        data.insert("v2id".into(), json!(v2id));
        let project = st(r, "project_id").map(|p| pmap.get(&p).cloned().unwrap_or(p));
        x.insert(
            "events",
            &v2id.to_string(),
            "INSERT INTO events(at,kind,project_id,subject,summary,data) VALUES(?,?,?,?,?,?)",
            params![ms(r, "at").unwrap_or(now), txt(r, "kind", "event"), project, st(r, "subject"), txt(r, "summary", ""), Value::Object(data).to_string()],
        )?;
        n.new += 1;
    }
    if n.new > 0 && !dry {
        c.execute_batch(
            "CREATE TEMP TABLE forge_ev AS SELECT at, kind, project_id, subject, summary, data FROM events ORDER BY at, id;
             DELETE FROM events;
             INSERT INTO events(id, at, kind, project_id, subject, summary, data) SELECT rowid, at, kind, project_id, subject, summary, data FROM temp.forge_ev ORDER BY rowid;
             DROP TABLE temp.forge_ev;
             UPDATE sqlite_sequence SET seq = (SELECT max(id) FROM events) WHERE name = 'events';",
        )
        .map_err(|e| format!("events: {e}"))?;
    }
    rep.counts.push(("events", n));

    // git profiles (the git feature's table)
    let mut n = Count::default();
    for r in src.rows("git_profiles") {
        n.v2 += 1;
        let name = txt(r, "name", "");
        if x.known("git_profiles", "name", &name) {
            n.existing += 1;
            continue;
        }
        x.insert(
            "git_profiles",
            &name,
            "INSERT INTO git_profiles(name,author_name,author_email,key_path,hosts,gh_account,folder_rules,remote_rules,signing,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)",
            params![
                name,
                txt(r, "author_name", ""),
                txt(r, "author_email", ""),
                txt(r, "key_path", ""),
                js(r, "hosts", "[]"),
                st(r, "gh_account"),
                js(r, "folder_rules", "[]"),
                js(r, "remote_rules", "[]"),
                flag(r, "signing", false),
                ms(r, "created_at").unwrap_or(now),
                ms(r, "updated_at").unwrap_or(now)
            ],
        )?;
        n.new += 1;
    }
    rep.counts.push(("git profiles", n));

    // objectives, milestones, tasks, checks, plans (the objectives feature's tables)
    let mut n = Count::default();
    for r in src.rows("objectives") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let Some(pid) = st(r, "project_id").and_then(|p| pmap.get(&p).cloned()) else {
            n.skipped += 1;
            continue;
        };
        if x.known("objectives", "id", &id) {
            n.existing += 1;
            continue;
        }
        x.insert(
            "objectives",
            &id,
            "INSERT INTO objectives(id,project_id,title,statement,success_metrics,status,created_at,updated_at) VALUES(?,?,?,?,?,?,?,?)",
            params![id, pid, txt(r, "title", ""), txt(r, "statement", ""), js(r, "success_metrics", "[]"), one_of(st(r, "status"), &["active", "paused", "done"], "active"), ms(r, "created_at").unwrap_or(now), ms(r, "updated_at").unwrap_or(now)],
        )?;
        n.new += 1;
    }
    rep.counts.push(("objectives", n));

    let mut n = Count::default();
    for r in src.rows("milestones") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let oid = txt(r, "objective_id", "");
        if !x.known("objectives", "id", &oid) {
            n.skipped += 1;
            continue;
        }
        if x.known("milestones", "id", &id) {
            n.existing += 1;
            continue;
        }
        x.insert(
            "milestones",
            &id,
            "INSERT INTO milestones(id,objective_id,title,position,due,created_at) VALUES(?,?,?,?,?,?)",
            params![id, oid, txt(r, "title", ""), r.get("position").and_then(|v| v.as_i64()).unwrap_or(0), st(r, "due"), ms(r, "created_at").unwrap_or(now)],
        )?;
        n.new += 1;
    }
    rep.counts.push(("milestones", n));

    let mut n = Count::default();
    for r in src.rows("tasks") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let oid = txt(r, "objective_id", "");
        let Some(pid) = st(r, "project_id").and_then(|p| pmap.get(&p).cloned()).filter(|_| x.known("objectives", "id", &oid)) else {
            n.skipped += 1;
            continue;
        };
        if x.known("tasks", "id", &id) {
            n.existing += 1;
            continue;
        }
        let slug = txt(r, "slug", &id);
        if x.has("SELECT 1 FROM tasks WHERE project_id=? AND slug=?", params![pid, slug]) {
            n.skipped += 1;
            continue;
        }
        let milestone = st(r, "milestone_id").filter(|m| x.known("milestones", "id", m));
        let copy = st(r, "copy_project_id").and_then(|p| pmap.get(&p).cloned());
        x.insert(
            "tasks",
            &id,
            "INSERT INTO tasks(id,objective_id,milestone_id,project_id,title,brief,status,position,depends_on,slug,branch,worktree_path,copy_project_id,t3_thread_id,db_branch,preview_url,blocked_by,created_at,updated_at,started_at,done_at,finish_requested_at)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                id,
                oid,
                milestone,
                pid,
                txt(r, "title", ""),
                txt(r, "brief", ""),
                one_of(st(r, "status"), &["todo", "doing", "blocked", "done"], "todo"),
                r.get("position").and_then(|v| v.as_i64()).unwrap_or(0),
                js(r, "depends_on", "[]"),
                slug,
                st(r, "branch"),
                st(r, "worktree_path"),
                copy,
                st(r, "t3_thread_id"),
                js(r, "db_branch", "[]"),
                st(r, "preview_url"),
                js(r, "blocked_by", "[]"),
                ms(r, "created_at").unwrap_or(now),
                ms(r, "updated_at").unwrap_or(now),
                ms(r, "started_at"),
                ms(r, "done_at"),
                ms(r, "finish_requested_at")
            ],
        )?;
        n.new += 1;
    }
    rep.counts.push(("tasks", n));

    let mut n = Count::default();
    for r in src.rows("task_checks") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let tid = txt(r, "task_id", "");
        if !x.known("tasks", "id", &tid) {
            n.skipped += 1;
            continue;
        }
        if x.known("task_checks", "id", &id) {
            n.existing += 1;
            continue;
        }
        x.insert(
            "task_checks",
            &id,
            "INSERT INTO task_checks(id,task_id,title,kind,spec,position,last_status,last_run,last_output_excerpt,approved) VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![
                id,
                tid,
                txt(r, "title", ""),
                txt(r, "kind", "command"),
                js(r, "spec", "{}"),
                r.get("position").and_then(|v| v.as_i64()).unwrap_or(0),
                one_of(st(r, "last_status"), &["pass", "fail", "unknown"], "unknown"),
                ms(r, "last_run"),
                st(r, "last_output_excerpt"),
                flag(r, "approved", true)
            ],
        )?;
        n.new += 1;
    }
    rep.counts.push(("checks", n));

    let mut n = Count::default();
    for r in src.rows("plan_proposals") {
        n.v2 += 1;
        let id = txt(r, "id", "");
        let Some(pid) = st(r, "project_id").and_then(|p| pmap.get(&p).cloned()) else {
            n.skipped += 1;
            continue;
        };
        if x.known("plan_proposals", "id", &id) {
            n.existing += 1;
            continue;
        }
        x.insert(
            "plan_proposals",
            &id,
            "INSERT INTO plan_proposals(id,project_id,status,plan,created_at,decided_at) VALUES(?,?,?,?,?,?)",
            params![id, pid, one_of(st(r, "status"), &["proposed", "accepted", "rejected", "superseded"], "proposed"), js(r, "plan", "{}"), ms(r, "created_at").unwrap_or(now), ms(r, "decided_at")],
        )?;
        n.new += 1;
    }
    rep.counts.push(("plans", n));

    // combined environments (env_bases): this feature's own tables.
    let mut n = Count::default();
    for r in src.rows("env_bases") {
        n.v2 += 1;
        let (env, base) = (txt(r, "env", ""), txt(r, "base", ""));
        let Some(pid) = st(r, "project_id").and_then(|p| pmap.get(&p).cloned()).filter(|_| env != base && !env.is_empty()) else {
            n.skipped += 1;
            continue;
        };
        let key = format!("{pid}/{env}");
        if x.made.contains(&format!("env_bases:{key}")) || x.has("SELECT 1 FROM env_bases WHERE project_id=? AND env=?", params![pid, env]) {
            n.existing += 1;
            continue;
        }
        x.insert("env_bases", &key, "INSERT INTO env_bases(project_id,env,base) VALUES(?,?,?)", params![pid, env, base])?;
        x.insert(
            "env_environments",
            &key,
            "INSERT OR IGNORE INTO env_environments(project_id,slug,name,mode,created_at) VALUES(?,?,?,'combined',?)",
            params![pid, env, super::layers::title_of(&env), now],
        )?;
        n.new += 1;
    }
    rep.counts.push(("env bases", n));

    for t in &src.missing {
        rep.notes.push(format!("v2 has no {t} table (older install): nothing to bring"));
    }

    let total: usize = rep.counts.iter().map(|x| x.1.new).sum();
    if !dry && total > 0 {
        for (pid, names) in &rep.reconnect {
            let s = format!("{pid}: imported from v2; {} had their values outside v2's database: re-connect on the canvas, or set them in Forge's vault", names.join(", "));
            c.execute("INSERT INTO events(at,kind,project_id,subject,summary) VALUES(?,?,?,?,?)", params![crate::store::now(), "import.v2", pid, Option::<String>::None, s]).map_err(|e| e.to_string())?;
        }
        c.execute("INSERT INTO events(at,kind,summary) VALUES(?,?,?)", params![crate::store::now(), "import.v2", format!("Imported from Forge v2: {total} rows")]).map_err(|e| e.to_string())?;
    }
    Ok(rep)
}

pub fn print(rep: &Report, dry: bool, target: &std::path::Path) {
    println!("Forge v2 -> v3 ({})", if dry { "dry run: nothing written; add --apply to write" } else { "written" });
    println!("  into {}", target.display());
    println!("  {:<16} {:>6} {:>6} {:>9} {:>8}", "", "in v2", "new", "in v3", "skipped");
    for (t, c) in &rep.counts {
        println!("  {t:<16} {:>6} {:>6} {:>9} {:>8}", c.v2, c.new, c.existing, c.skipped);
    }
    let n: usize = rep.reconnect.values().map(Vec::len).sum();
    if n > 0 {
        println!(
            "  {n} connection URLs ({} projects) were not carried over from v2: re-connect them on the canvas, or set them in Forge's vault",
            rep.reconnect.len()
        );
    }
    for x in &rep.notes {
        if !x.starts_with("v2 project ") {
            println!("  note: {x}");
        }
    }
    let same = rep.notes.iter().filter(|x| x.starts_with("v2 project ")).count();
    if same > 0 {
        println!("  note: {same} v2 projects matched a v3 project in the same folder (v3's id kept)");
    }
}

/// `forge import-v2 [--apply] [--container NAME] [--json FILE]`
pub fn cli(rest: &[&str]) -> i32 {
    let mut apply = false;
    let mut container = CONTAINER.to_string();
    let mut file: Option<String> = None;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match *a {
            "--apply" => apply = true,
            "--container" => container = it.next().map(|s| s.to_string()).unwrap_or(container),
            "--json" => file = it.next().map(|s| s.to_string()),
            "-h" | "--help" => {
                println!(
                    "forge import-v2 [--apply] [--container NAME] [--json FILE]\n  Brings a Forge v2 install (projects, services, groups, links, databases, canvas, events, git profiles,\n  objectives, settings) into this one. Dry run unless --apply. Reads v2's database with psql in its\n  container (default {CONTAINER}); --json reads an export of the same tables instead."
                );
                return 0;
            }
            x => {
                eprintln!("forge import-v2: unknown option {x}");
                return 2;
            }
        }
    }
    let src = match &file {
        Some(f) => std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}")).and_then(|t| serde_json::from_str::<Value>(&t).map_err(|e| e.to_string())).and_then(|v| Source::from_json(&v)),
        None => fetch(&container),
    };
    let src = match src {
        Ok(s) => s,
        Err(e) => {
            eprintln!("forge import-v2: {e}");
            return 1;
        }
    };
    let target = crate::platform::data_dir().join("forge.db");
    let res = if apply {
        crate::store::Store::open(&target).and_then(|s| {
            s.with(|c| {
                let tx = c.unchecked_transaction()?;
                let r = run(c, &src, false);
                if r.is_ok() {
                    tx.commit()?;
                }
                Ok(r)
            })?
        })
    } else if target.is_file() {
        Connection::open_with_flags(&target, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string()).and_then(|c| run(&c, &src, true))
    } else {
        Connection::open_in_memory().map_err(|e| e.to_string()).and_then(|c| run(&c, &src, true))
    };
    match res {
        Ok(rep) => {
            print(&rep, !apply, &target);
            0
        }
        Err(e) => {
            eprintln!("forge import-v2: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    fn fixture() -> Value {
        json!({
            "settings": [{"key": "projectFolders", "value": {"personal": "/home/u/projects/personal", "work": "/home/u/projects/work", "dvmp": "/home/u/projects/work/dvmp"}}],
            "project_groups": [{"id": "storefront", "name": "Storefront", "created_at": "2026-09-01T10:00:00.5+00:00", "infisical_project_id": null}],
            "projects": [
                {"id": "shop", "name": "shop", "path": "/home/u/projects/personal/shop", "stack": "node", "stacks": ["node"], "kind": null, "group_id": "storefront", "run_env": "staging", "infisical_project_id": "inf-1", "git_profile": "personal", "scout": {"envNames": ["DATABASE_URL"]}, "tools": {}, "created_at": "2026-09-01T10:00:00+00:00", "task_of": null, "mcp": {}},
                {"id": "api", "name": "api", "path": "/home/u/projects/work/dvmp/api", "stack": "python", "stacks": ["python"], "kind": "mcp", "group_id": null, "run_env": "dev", "created_at": "2026-09-02T10:00:00+00:00"},
                {"id": "old-id", "name": "same", "path": "/already/here", "stack": "go", "stacks": [], "created_at": "2026-09-02T10:00:00+00:00"}
            ],
            "services": [
                {"id": "shop:web", "project_id": "shop", "name": "web", "kind": "app", "command": "npm run dev", "cwd": ".", "port": 5173, "framework": "vite", "stack": "node", "runner": "host", "internal_only": false, "created_at": "2026-09-01T10:00:00+00:00"},
                {"id": "api:api", "project_id": "api", "name": "api", "kind": "worker", "command": "uv run main.py", "cwd": ".", "port": 8000, "internal_only": true},
                {"id": "old-id:svc", "project_id": "old-id", "name": "svc", "kind": "app", "command": "go run .", "cwd": "."},
                {"id": "ghost:x", "project_id": "ghost", "name": "x"}
            ],
            "service_links": [{"id": "shop:web>API_URL", "from_service_id": "shop:web", "to_service_id": "api:api", "env_name": "API_URL", "path": "/v1"}],
            "resources": [
                {"id": "shop:postgres", "project_id": "shop", "kind": "postgres", "name": "shop postgres", "mode": "shared", "info": {"database": "shop_dev"}},
                {"id": "shop:minio", "project_id": "shop", "kind": "minio", "name": "files", "mode": "shared", "info": {}}
            ],
            "edges": [
                {"id": "e1", "service_id": "shop:web", "resource_id": "shop:postgres", "env_name": "DATABASE_URL", "secret_path": "dev:/DATABASE_URL"},
                {"id": "e2", "service_id": "shop:web", "resource_id": "shop:minio", "env_name": "S3_URL", "secret_path": "dev:/S3_URL"}
            ],
            "canvas_layouts": [{"scope": "project:shop", "direction": "DOWN", "positions": {"shop:web": {"x": 1, "y": 2}}, "collapsed": []}],
            "events": [
                {"id": 7, "at": "2026-09-03T00:00:00+00:00", "kind": "dev.start", "project_id": "shop", "subject": null, "summary": "started", "data": {}},
                {"id": 6, "at": "2026-09-02T00:00:00+00:00", "kind": "project.added", "project_id": "shop", "subject": null, "summary": "added shop", "data": {"names": ["A"]}}
            ],
            "git_profiles": [{"name": "personal", "author_name": "Me", "author_email": "me@example.com", "key_path": "/home/u/.ssh/key_personal", "hosts": ["github.com"], "gh_account": "me", "folder_rules": ["/home/u/projects/personal"], "remote_rules": [], "signing": true}],
            "objectives": [{"id": "o1", "project_id": "shop", "title": "Sell", "statement": "", "success_metrics": ["10 orders"], "status": "active"}],
            "milestones": [{"id": "m1", "objective_id": "o1", "title": "MVP", "position": 0, "due": "2026-12-01"}],
            "tasks": [{"id": "t1", "objective_id": "o1", "milestone_id": "m1", "project_id": "shop", "title": "Cart", "status": "doing", "position": 1, "depends_on": [], "slug": "cart", "db_branch": [], "blocked_by": [], "copy_project_id": "nope", "started_at": "2026-09-05T00:00:00Z"}],
            "task_checks": [{"id": "c1", "task_id": "t1", "title": "tests", "kind": "command", "spec": {"command": "npm test"}, "position": 0, "last_status": "pass", "approved": false}],
            "plan_proposals": [{"id": "pp1", "project_id": "shop", "status": "accepted", "plan": {"objective": {"title": "Sell"}}}],
            "env_bases": [{"project_id": "shop", "env": "staging", "base": "dev"}]
        })
    }

    #[test]
    fn timestamps() {
        assert_eq!(ts_ms(&json!("1970-01-01T00:00:00+00:00")), Some(0));
        assert_eq!(ts_ms(&json!("1970-01-01T01:00:00.25+01:00")), Some(250));
        assert_eq!(ts_ms(&json!("2026-11-06T12:30:00Z")), Some(1_793_968_200_000));
        assert_eq!(ts_ms(&json!("2026-11-06T12:30:00.123456-05:30")), Some(1_793_968_200_123 + 19_800_000));
        assert_eq!(ts_ms(&json!("2000-03-01")), Some(951_868_800_000));
        assert_eq!(ts_ms(&json!(42)), Some(42));
        assert_eq!(ts_ms(&json!(null)), None);
    }

    #[test]
    fn psql_output() {
        assert_eq!(parse_psql("[{\"a\":1}, \n {\"a\":2}]\nNOTICE: x\n").unwrap().len(), 2);
        assert!(parse_psql("ERROR: nope").is_err());
        assert_eq!(folder_for("/home/u/projects/work/dvmp/api", &[("work".into(), "/home/u/projects/work".into()), ("dvmp".into(), "/home/u/projects/work/dvmp".into())]), "dvmp");
        assert_eq!(folder_for("/x/work/y", &[]), "work");
    }

    #[test]
    fn import_fixture_twice() {
        let store = Store::memory();
        store
            .with(|c| {
                c.execute("INSERT INTO projects(id,name,path,created_at) VALUES('here','same','/already/here',1)", [])?;
                c.execute("INSERT INTO events(at,kind,summary) VALUES(9999999999999,'forge.start','v3 event')", [])
            })
            .unwrap();
        let src = Source::from_json(&fixture()).unwrap();
        assert!(src.missing.is_empty());
        // Dry run: counts, writes nothing.
        let rep = store.with(|c| Ok(run(c, &src, true))).unwrap().unwrap();
        assert_eq!(rep.count("projects"), Count { v2: 3, new: 2, existing: 1, skipped: 0 });
        assert_eq!(rep.count("services").skipped, 1);
        assert_eq!(store.projects().len(), 1);
        // Apply.
        let rep = store.with(|c| Ok(run(c, &src, false))).unwrap().unwrap();
        assert_eq!(rep.count("services"), Count { v2: 4, new: 3, existing: 0, skipped: 1 });
        assert_eq!(rep.count("connections").new, 2);
        assert_eq!(rep.count("tasks").new, 1);
        assert_eq!(rep.reconnect["shop"], vec!["DATABASE_URL", "S3_URL"]);
        let shop = store.project("shop").unwrap();
        assert_eq!((shop.group_id.as_deref(), shop.run_env.as_str(), shop.folder.as_str(), shop.kind.as_str()), (Some("storefront"), "staging", "personal", "app"));
        assert_eq!(store.project("api").unwrap().folder, "dvmp");
        assert_eq!(store.service("old-id:svc").unwrap().project_id, "here", "same folder keeps v3's id");
        assert!(store.service("api:api").unwrap().internal_only);
        let res = store.resources(Some("shop"));
        let minio = res.iter().find(|r| r.kind == "minio").unwrap();
        assert_eq!(minio.mode, "external");
        assert_eq!(minio.info["importedFromV2"], true);
        assert_eq!(store.links().len(), 1);
        assert_eq!(store.layout("project:shop").0, "DOWN");
        // Events: the old ones sit before v3's own, ordered by time.
        let ev = store.events(None, 10);
        assert_eq!(ev.last().unwrap().summary, "added shop");
        assert!(ev.iter().position(|e| e.summary == "v3 event").unwrap() < ev.iter().position(|e| e.summary == "started").unwrap());
        let (signing, hosts): (i64, String) = store.with(|c| c.query_row("SELECT signing, hosts FROM git_profiles WHERE name='personal'", [], |r| Ok((r.get(0)?, r.get(1)?)))).unwrap();
        assert_eq!((signing, hosts.as_str()), (1, "[\"github.com\"]"));
        let (copy, deps, started): (Option<String>, String, Option<i64>) =
            store.with(|c| c.query_row("SELECT copy_project_id, depends_on, started_at FROM tasks WHERE id='t1'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))).unwrap();
        assert_eq!((copy, deps.as_str()), (None, "[]"));
        assert_eq!(started, ts_ms(&json!("2026-09-05T00:00:00Z")));
        let approved: i64 = store.with(|c| c.query_row("SELECT approved FROM task_checks WHERE id='c1'", [], |r| r.get(0))).unwrap();
        assert_eq!(approved, 0);
        let base: String = store.with(|c| c.query_row("SELECT base FROM env_bases WHERE project_id='shop' AND env='staging'", [], |r| r.get(0))).unwrap();
        assert_eq!(base, "dev");
        let folders = store.setting("projectFolders").unwrap();
        assert_eq!(folders["dvmp"], "/home/u/projects/work/dvmp");
        // Twice: nothing new.
        let n_events = store.events(None, 100).len();
        let rep = store.with(|c| Ok(run(c, &src, false))).unwrap().unwrap();
        let new: usize = rep.counts.iter().map(|x| x.1.new).sum();
        assert_eq!(new, 0, "{:?}", rep.counts);
        assert_eq!(store.events(None, 100).len(), n_events, "no events either");
    }
}
