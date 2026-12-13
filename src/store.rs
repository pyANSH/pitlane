//! Forge's own state in one SQLite file (replaces the always-on forge-db Postgres container). WAL mode, one writer
//! connection behind a mutex: Forge writes a few rows a minute, so contention is not a thing. Table and column names
//! follow the v2 Postgres schema so data can be carried over.

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};

const SCHEMA: &[&str] = &[
    // v1
    r#"
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE secret_settings (key TEXT PRIMARY KEY, sealed TEXT NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE project_groups (id TEXT PRIMARY KEY, name TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE projects (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT NOT NULL UNIQUE, stack TEXT NOT NULL DEFAULT 'unknown',
  stacks TEXT NOT NULL DEFAULT '[]', kind TEXT NOT NULL DEFAULT 'app' CHECK (kind IN ('app','mcp')),
  group_id TEXT REFERENCES project_groups(id) ON DELETE SET NULL, run_env TEXT NOT NULL DEFAULT 'dev',
  infisical_project_id TEXT, git_profile TEXT, scout TEXT, folder TEXT NOT NULL DEFAULT 'personal',
  created_at INTEGER NOT NULL);
CREATE TABLE services (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, name TEXT NOT NULL,
  kind TEXT NOT NULL DEFAULT 'app' CHECK (kind IN ('app','worker','cron','gateway')), command TEXT NOT NULL DEFAULT '',
  cwd TEXT NOT NULL DEFAULT '.', port INTEGER CHECK (port BETWEEN 1 AND 65535), framework TEXT, stack TEXT,
  internal_only INTEGER NOT NULL DEFAULT 0, runner TEXT NOT NULL DEFAULT 'host', created_at INTEGER NOT NULL,
  UNIQUE (project_id, name));
CREATE TABLE resources (
  id TEXT PRIMARY KEY, project_id TEXT REFERENCES projects(id) ON DELETE CASCADE, kind TEXT NOT NULL,
  name TEXT NOT NULL, mode TEXT NOT NULL CHECK (mode IN ('shared','dedicated','external')),
  info TEXT NOT NULL DEFAULT '{}', created_at INTEGER NOT NULL);
CREATE TABLE edges (
  id TEXT PRIMARY KEY, service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  resource_id TEXT NOT NULL REFERENCES resources(id) ON DELETE CASCADE, env_name TEXT NOT NULL,
  secret_path TEXT NOT NULL, created_at INTEGER NOT NULL, UNIQUE (service_id, env_name));
CREATE TABLE service_links (
  id TEXT PRIMARY KEY, from_service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE,
  to_service_id TEXT NOT NULL REFERENCES services(id) ON DELETE CASCADE, env_name TEXT NOT NULL,
  path TEXT NOT NULL DEFAULT '', created_at INTEGER NOT NULL, UNIQUE (from_service_id, env_name),
  CHECK (from_service_id <> to_service_id));
CREATE TABLE canvas_layouts (
  scope TEXT PRIMARY KEY, direction TEXT NOT NULL DEFAULT 'RIGHT', positions TEXT NOT NULL DEFAULT '{}',
  collapsed TEXT NOT NULL DEFAULT '[]', updated_at INTEGER NOT NULL);
CREATE TABLE events (
  id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, kind TEXT NOT NULL, project_id TEXT, subject TEXT,
  summary TEXT NOT NULL, data TEXT NOT NULL DEFAULT '{}');
CREATE INDEX events_at ON events(at DESC);
CREATE INDEX events_project ON events(project_id, at DESC);
CREATE TABLE vault (
  owner TEXT NOT NULL, env TEXT NOT NULL, name TEXT NOT NULL, sealed TEXT NOT NULL, updated_at INTEGER NOT NULL,
  PRIMARY KEY (owner, env, name));
CREATE TABLE code_files (
  project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, path TEXT NOT NULL, hash TEXT NOT NULL,
  lang TEXT NOT NULL, lines INTEGER NOT NULL, PRIMARY KEY (project_id, path));
CREATE TABLE code_symbols (
  project_id TEXT NOT NULL, path TEXT NOT NULL, line INTEGER NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL,
  signature TEXT NOT NULL);
CREATE INDEX code_symbols_file ON code_symbols(project_id, path, line);
CREATE INDEX code_symbols_name ON code_symbols(name);
CREATE VIRTUAL TABLE code_chunks USING fts5(
  content, symbol, project_id UNINDEXED, path UNINDEXED, start_line UNINDEXED, end_line UNINDEXED,
  tokenize = 'porter unicode61');
"#,
];

/// Every migration by name, in the order they first ship. Names are forever; append only.
pub(crate) fn migrations() -> Vec<(String, &'static str)> {
    let mut v: Vec<(String, &'static str)> = vec![("core-1".into(), SCHEMA[0])];
    v.extend(crate::ext::NAMES.iter().zip(crate::ext::SCHEMAS).map(|(n, s)| (format!("ext-{n}"), *s)));
    v.push(("core-workspaces".into(), crate::workspace::SCHEMA));
    v.push(("core-bring".into(), crate::bring::SCHEMA));
    v.push(("ext-envplus-files".into(), crate::ext::envplus::files::FILES_SCHEMA));
    v.push(("ext-envplus-files-uid".into(), crate::ext::envplus::files::FILES_SCHEMA_UID));
    v.push(("core-remote".into(), REMOTE_SCHEMA));
    v.push(("core-remote-2".into(), REMOTE_SCHEMA_2));
    v.push(("core-remote-3".into(), REMOTE_SCHEMA_3));
    v.push(("core-project-deps".into(), crate::deps::SCHEMA));
    v.push(("ext-crashes".into(), crate::ext::retired::CRASHES));
    v.push(("core-project-deps-envs".into(), crate::deps::SCHEMA_ENVS));
    v.push(("ext-network-tunnel-envs".into(), crate::ext::network::TUNNEL_ENVS));
    v.push(("core-edges-envs".into(), EDGES_ENVS));
    v.push(("ext-envplus-profiles".into(), crate::ext::envplus::profiles::SCHEMA));
    v.push(("core-instances".into(), crate::instances::SCHEMA));
    v.push(("core-instances-shared".into(), crate::instances::SCHEMA_SHARED));
    v.push(("core-remote-4".into(), REMOTE_SCHEMA_4));
    v.push(("core-links-envs".into(), LINKS_ENVS));
    v.push(("core-group-parent".into(), GROUP_PARENT));
    v.push(("core-packages".into(), crate::packages::SCHEMA));
    v.push(("core-health".into(), crate::health::SCHEMA));
    v.push(("core-no-infisical".into(), NO_INFISICAL));
    v
}

// Remote access (paired computers and phones) is gone; its migrations stay so databases that ran them keep their
// history. The table is no longer read.

/// Migration `core-remote`. `secret` is K sealed with this computer's secret.key (AAD `forge-remote\0<id>`); `perms` is
/// what THAT computer may do HERE; `theirs` what it said we may do there (display only); `info` everything else.
const REMOTE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS remote_devices (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  os TEXT NOT NULL DEFAULT '',
  node_id TEXT NOT NULL DEFAULT '',
  ips TEXT NOT NULL DEFAULT '[]',
  port INTEGER,
  secret TEXT NOT NULL,
  perms TEXT NOT NULL DEFAULT '{}',
  theirs TEXT NOT NULL DEFAULT '{}',
  joined INTEGER NOT NULL DEFAULT 0,
  paired_at INTEGER NOT NULL,
  last_seen INTEGER,
  last_ip TEXT,
  info TEXT NOT NULL DEFAULT '{}'
);";

/// Migration `core-remote-2`: phones are paired devices too (`kind` = computer | phone, `model` = "Pixel 8").
const REMOTE_SCHEMA_2: &str = "
ALTER TABLE remote_devices ADD COLUMN kind TEXT NOT NULL DEFAULT 'computer';
ALTER TABLE remote_devices ADD COLUMN model TEXT NOT NULL DEFAULT '';";

/// Migration `core-remote-3` (decision 2026-11-08: no per-phone choices): every phone's record gets the one fixed set
/// (`phone_perms()`), and computers lose the phone-only `logs` / `alerts` keys.
const REMOTE_SCHEMA_3: &str = r#"
UPDATE remote_devices SET perms = '{"view":"allow","control":"allow","ports":"deny","shell":"deny","agents":"deny"}' WHERE kind = 'phone';
UPDATE remote_devices SET perms = json_remove(perms, '$.logs', '$.alerts') WHERE kind <> 'phone' AND json_valid(perms);"#;

/// Migration `core-remote-4` (REVIEW-1 L7): computers paired before shells asked kept `shell: allow`; only the default
/// changed. Every stored `allow` becomes `ask` once (the person can set it back on the computer's card).
const REMOTE_SCHEMA_4: &str = r#"
UPDATE remote_devices SET perms = json_set(perms, '$.shell', 'ask') WHERE kind <> 'phone' AND json_valid(perms) AND json_extract(perms, '$.shell') = 'allow';"#;

/// Migration `core-no-infisical`: Forge's own vault is the only place values live. What the Infisical integration
/// left behind goes: the project column, the vault-server settings and its machine identity, the `infisical` package
/// (its row, its sync history and the identity it kept under `package:infisical`). Nothing else in the vault is
/// touched. Its migration record and global config file go at `packages::on_open`.
pub const NO_INFISICAL: &str = "ALTER TABLE projects DROP COLUMN infisical_project_id;
DELETE FROM settings WHERE key = 'endpoints.infisical';
DELETE FROM secret_settings WHERE key IN ('infisicalClientId', 'infisicalClientSecret');
DELETE FROM packages WHERE name = 'infisical';
DROP TABLE IF EXISTS infisical_syncs;
DELETE FROM vault WHERE owner = 'package:infisical';";

/// A group's parent project (docs/PARENT-PROJECTS.md): the outer folder's project, not a member. `parent_manual`:
/// the person picked it (or picked none), so the automatic rule leaves the group alone. Existing groups get NULL / 0.
pub const GROUP_PARENT: &str = "ALTER TABLE project_groups ADD COLUMN parent_id TEXT;
ALTER TABLE project_groups ADD COLUMN parent_manual INTEGER NOT NULL DEFAULT 0;";

/// Links limited to some environments (comma-separated slugs like `edges.envs`; empty = every environment, so links
/// made before keep working everywhere).
pub const LINKS_ENVS: &str = "ALTER TABLE service_links ADD COLUMN envs TEXT NOT NULL DEFAULT '';";

/// Connections limited to some environments (comma-separated slugs, empty = every environment, like
/// `project_deps.envs`), names derived from the URL (JSON name -> template) and S3 buckets made at start (JSON list).
pub const EDGES_ENVS: &str = "ALTER TABLE edges ADD COLUMN envs TEXT NOT NULL DEFAULT '';
ALTER TABLE edges ADD COLUMN derive TEXT NOT NULL DEFAULT '{}';
ALTER TABLE edges ADD COLUMN buckets TEXT NOT NULL DEFAULT '[]';";

#[derive(Clone)]
pub struct Store(Arc<Mutex<Connection>>);

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub path: String,
    pub stack: String,
    pub stacks: Vec<String>,
    pub kind: String,
    pub group_id: Option<String>,
    pub run_env: String,
    pub folder: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Service {
    pub id: String,
    pub project_id: String,
    pub name: String,
    pub kind: String,
    pub command: String,
    pub cwd: String,
    pub port: Option<u16>,
    pub framework: Option<String>,
    pub stack: Option<String>,
    pub internal_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Resource {
    pub id: String,
    pub project_id: Option<String>,
    pub kind: String,
    pub name: String,
    pub mode: String,
    pub info: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Edge {
    pub id: String,
    pub service_id: String,
    pub resource_id: String,
    pub env_name: String,
    pub secret_path: String,
    /// Environments (slugs) it is used in; empty = every environment.
    #[serde(default)]
    pub envs: Vec<String>,
    /// Names computed from the URL at start: name -> template over `{url} {host} {port} {user} {password} {database}`.
    #[serde(default)]
    pub derive: std::collections::BTreeMap<String, String>,
    /// `s3` only: buckets made at start (names, or `$NAME` for a variable's value).
    #[serde(default)]
    pub buckets: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Link {
    pub id: String,
    pub from_service_id: String,
    pub to_service_id: String,
    pub env_name: String,
    pub path: String,
    /// The environments it applies in; empty: every one.
    #[serde(default)]
    pub envs: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Group {
    pub id: String,
    pub name: String,
    /// The parent project's id (`groups.parent_id`), when it still is a project outside the group.
    #[serde(default)]
    pub parent: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub id: i64,
    pub at: i64,
    pub kind: String,
    pub project_id: Option<String>,
    pub subject: Option<String>,
    pub summary: String,
}

pub fn now() -> i64 {
    crate::logs::now_ms() as i64
}

/// `my App_2` -> `my-app-2`: ids are the folder name, lower-case, dash-separated (same rule as v2).
pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_end_matches('-').to_string()
}

/// The database and its journal files are the user's alone (Unix: 0600). Quiet.
fn private_files(db: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for ext in ["", "-wal", "-shm"] {
            let mut f = db.as_os_str().to_owned();
            f.push(ext);
            let f = std::path::PathBuf::from(f);
            if f.is_file() {
                let _ = std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = db;
}

/// Forge's data folder is the user's alone (Unix: 0700), on every start. Quiet.
pub fn private_dir(dir: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

type R<T> = Result<T, String>;
fn e(err: rusqlite::Error) -> String {
    err.to_string()
}

impl Store {
    pub fn open(path: &Path) -> R<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let c = Connection::open(path).map_err(e)?;
        c.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA busy_timeout=5000;")
            .map_err(e)?;
        c.execute_batch("CREATE TABLE IF NOT EXISTS _migrations (name TEXT PRIMARY KEY, at INTEGER NOT NULL);").map_err(e)?;
        let all = migrations();
        // Databases from before named migrations counted them in user_version, in this same order.
        let legacy = c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0)).map_err(e)? as usize;
        let known: i64 = c.query_row("SELECT count(*) FROM _migrations", [], |r| r.get(0)).map_err(e)?;
        // A database that held nothing before this open: a fresh install (no packages installed by default).
        let fresh = known == 0 && legacy == 0;
        if known == 0 {
            for (name, _) in all.iter().take(legacy) {
                c.execute("INSERT INTO _migrations(name, at) VALUES(?, ?)", params![name, now()]).map_err(e)?;
            }
        }
        for (name, sql) in &all {
            let done: bool = c.query_row("SELECT count(*) FROM _migrations WHERE name=?", [name], |r| r.get::<_, i64>(0)).map_err(e)? > 0;
            if !done {
                c.execute_batch(&format!("BEGIN; {sql}\n INSERT INTO _migrations(name, at) VALUES('{name}', {}); COMMIT;", now()))
                    .map_err(|x| format!("migration {name}: {x}"))?;
                // Packages arrived: an existing install keeps what core had (nothing disappears on upgrade).
                if name == "core-packages" && !fresh {
                    crate::packages::seed_existing(&c).map_err(|x| format!("migration {name}: {x}"))?;
                }
            }
        }
        private_files(path);
        Ok(Store(Arc::new(Mutex::new(c))))
    }

    /// Whether the database holds anything sealed with `secret.key`: a local vault row, a sealed setting, an env
    /// file version, an environment's value history, a paired computer's secret, the LAN listener's key (L10). A
    /// table that isn't there counts as empty.
    pub fn has_sealed_rows(&self) -> bool {
        const TABLES: [&str; 5] = ["vault", "secret_settings", "env_file_versions", "env_snapshots", "remote_devices"];
        /// Plain settings whose value is sealed (the old home-network listener's key).
        const SEALED_SETTINGS: [&str; 1] = ["remote.lanKey"];
        let c = self.0.lock().unwrap();
        let any = |sql: &str, p: &[&dyn rusqlite::ToSql]| c.query_row(sql, p, |_| Ok(())).optional().ok().flatten().is_some();
        TABLES.iter().any(|t| any(&format!("SELECT 1 FROM {t} LIMIT 1"), &[])) || SEALED_SETTINGS.iter().any(|k| any("SELECT 1 FROM settings WHERE key=?1", &[k]))
    }

    #[cfg(test)]
    pub fn memory() -> Self {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        for (_, sql) in migrations() {
            c.execute_batch(sql).unwrap();
        }
        Store(Arc::new(Mutex::new(c)))
    }

    pub fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> R<T> {
        f(&self.0.lock().unwrap()).map_err(e)
    }

    // settings ---------------------------------------------------------------------------------------------------

    pub fn setting(&self, key: &str) -> Option<Value> {
        self.with(|c| {
            c.query_row("SELECT value FROM settings WHERE key=?", [key], |r| r.get::<_, String>(0)).optional()
        })
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
    }

    pub fn set_setting(&self, key: &str, v: &Value) -> R<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO settings(key,value,updated_at) VALUES(?,?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_at=excluded.updated_at",
                params![key, v.to_string(), now()],
            )
        })
        .map(|_| ())
    }

    pub fn delete_setting(&self, key: &str) -> R<()> {
        self.with(|c| c.execute("DELETE FROM settings WHERE key=?", [key])).map(|_| ())
    }

    /// The same database (two handles to one connection).
    pub fn same(&self, other: &Store) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub fn secret_setting(&self, key: &str) -> Option<String> {
        self.with(|c| c.query_row("SELECT sealed FROM secret_settings WHERE key=?", [key], |r| r.get(0)).optional())
            .ok()
            .flatten()
    }

    pub fn set_secret_setting(&self, key: &str, sealed: Option<&str>) -> R<()> {
        self.with(|c| match sealed {
            Some(s) => c.execute(
                "INSERT INTO secret_settings(key,sealed,updated_at) VALUES(?,?,?) ON CONFLICT(key) DO UPDATE SET sealed=excluded.sealed, updated_at=excluded.updated_at",
                params![key, s, now()],
            ),
            None => c.execute("DELETE FROM secret_settings WHERE key=?", [key]),
        })
        .map(|_| ())
    }

    // projects ---------------------------------------------------------------------------------------------------

    fn project_row(r: &rusqlite::Row) -> rusqlite::Result<Project> {
        Ok(Project {
            id: r.get(0)?,
            name: r.get(1)?,
            path: r.get(2)?,
            stack: r.get(3)?,
            stacks: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
            kind: r.get(5)?,
            group_id: r.get(6)?,
            run_env: r.get(7)?,
            folder: r.get(8)?,
            created_at: r.get(9)?,
        })
    }
    const PCOLS: &'static str =
        "id,name,path,stack,stacks,kind,group_id,run_env,folder,created_at";

    pub fn projects(&self) -> Vec<Project> {
        self.with(|c| {
            let mut st = c.prepare(&format!("SELECT {} FROM projects ORDER BY name COLLATE NOCASE", Self::PCOLS))?;
            st.query_map([], Self::project_row)?.collect()
        })
        .unwrap_or_default()
    }

    pub fn project(&self, id: &str) -> Option<Project> {
        self.with(|c| {
            c.query_row(&format!("SELECT {} FROM projects WHERE id=?1 OR path=?1", Self::PCOLS), [id], Self::project_row)
                .optional()
        })
        .ok()
        .flatten()
    }

    pub fn insert_project(&self, p: &Project) -> R<()> {
        self.with(|c| {
            c.execute(
                &format!("INSERT INTO projects({}) VALUES(?,?,?,?,?,?,?,?,?,?)", Self::PCOLS),
                params![
                    p.id,
                    p.name,
                    p.path,
                    p.stack,
                    serde_json::to_string(&p.stacks).unwrap(),
                    p.kind,
                    p.group_id,
                    p.run_env,
                    p.folder,
                    p.created_at
                ],
            )
        })
        .map(|_| ())
    }

    pub fn update_project_field(&self, id: &str, field: &str, v: Option<&str>) -> R<()> {
        const OK: &[&str] = &["name", "run_env", "group_id", "kind", "stack"];
        if !OK.contains(&field) {
            return Err(format!("unknown field {field}"));
        }
        self.with(|c| c.execute(&format!("UPDATE projects SET {field}=? WHERE id=?"), params![v, id])).map(|_| ())
    }

    pub fn delete_project(&self, id: &str) -> R<()> {
        self.with(|c| {
            c.execute("DELETE FROM code_chunks WHERE project_id=?", [id])?;
            c.execute("DELETE FROM code_symbols WHERE project_id=?", [id])?;
            c.execute("DELETE FROM projects WHERE id=?", [id])
        })
        .map(|_| ())
    }

    // services ---------------------------------------------------------------------------------------------------

    fn service_row(r: &rusqlite::Row) -> rusqlite::Result<Service> {
        Ok(Service {
            id: r.get(0)?,
            project_id: r.get(1)?,
            name: r.get(2)?,
            kind: r.get(3)?,
            command: r.get(4)?,
            cwd: r.get(5)?,
            port: r.get::<_, Option<i64>>(6)?.map(|p| p as u16),
            framework: r.get(7)?,
            stack: r.get(8)?,
            internal_only: r.get::<_, i64>(9)? != 0,
        })
    }
    const SCOLS: &'static str = "id,project_id,name,kind,command,cwd,port,framework,stack,internal_only";

    pub fn services(&self, project: Option<&str>) -> Vec<Service> {
        self.with(|c| {
            let mut st = c.prepare(&format!(
                "SELECT {} FROM services WHERE ?1 IS NULL OR project_id=?1 ORDER BY project_id, name",
                Self::SCOLS
            ))?;
            st.query_map([project], Self::service_row)?.collect()
        })
        .unwrap_or_default()
    }

    pub fn service(&self, id: &str) -> Option<Service> {
        self.with(|c| {
            c.query_row(&format!("SELECT {} FROM services WHERE id=?", Self::SCOLS), [id], Self::service_row).optional()
        })
        .ok()
        .flatten()
    }

    pub fn upsert_service(&self, s: &Service) -> R<()> {
        // `@` separates a service from an environment in its approval record (`cmdok.<id>@<env>`): a service named
        // `api@prod` would share the record of `api`'s own command in `prod` (REVIEW-3 T7). Every path slugs names.
        if s.id.contains('@') || s.name.contains('@') {
            return Err(format!("a service's name can't contain @: {}", s.name));
        }
        let before = self.service(&s.id).map(|o| (o.command, o.cwd));
        self.upsert_service_row(s)?;
        // Every path that makes or changes a command leaves a record of who did (REVIEW-2 N8).
        if before.is_none_or(|b| b != (s.command.clone(), s.cwd.clone())) {
            crate::authority::note_service_row(self, s);
        }
        Ok(())
    }

    fn upsert_service_row(&self, s: &Service) -> R<()> {
        self.with(|c| {
            c.execute(
                &format!(
                    "INSERT INTO services({},created_at) VALUES(?,?,?,?,?,?,?,?,?,?,?)
                     ON CONFLICT(id) DO UPDATE SET kind=excluded.kind, command=excluded.command, cwd=excluded.cwd,
                       port=excluded.port, framework=excluded.framework, stack=excluded.stack,
                       internal_only=excluded.internal_only",
                    Self::SCOLS
                ),
                params![
                    s.id,
                    s.project_id,
                    s.name,
                    s.kind,
                    s.command,
                    s.cwd,
                    s.port.map(|p| p as i64),
                    s.framework,
                    s.stack,
                    s.internal_only as i64,
                    now()
                ],
            )
        })
        .map(|_| ())
    }

    pub fn delete_service(&self, id: &str) -> R<()> {
        self.with(|c| c.execute("DELETE FROM services WHERE id=?", [id])).map(|_| ())
    }

    // resources, edges, links, groups ----------------------------------------------------------------------------

    pub fn resources(&self, project: Option<&str>) -> Vec<Resource> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id,project_id,kind,name,mode,info FROM resources WHERE ?1 IS NULL OR project_id=?1 OR project_id IS NULL ORDER BY name",
            )?;
            st.query_map([project], |r| {
                Ok(Resource {
                    id: r.get(0)?,
                    project_id: r.get(1)?,
                    kind: r.get(2)?,
                    name: r.get(3)?,
                    mode: r.get(4)?,
                    info: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or(Value::Null),
                })
            })?
            .collect()
        })
        .unwrap_or_default()
    }

    pub fn insert_resource(&self, r: &Resource) -> R<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO resources(id,project_id,kind,name,mode,info,created_at) VALUES(?,?,?,?,?,?,?)
                 ON CONFLICT(id) DO UPDATE SET info=excluded.info",
                params![r.id, r.project_id, r.kind, r.name, r.mode, r.info.to_string(), now()],
            )
        })
        .map(|_| ())
    }

    pub fn delete_resource(&self, id: &str) -> R<()> {
        self.with(|c| c.execute("DELETE FROM resources WHERE id=?", [id])).map(|_| ())
    }

    pub fn edges(&self, project: Option<&str>) -> Vec<Edge> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT e.id,e.service_id,e.resource_id,e.env_name,e.secret_path,e.envs,e.derive,e.buckets FROM edges e
                 JOIN services s ON s.id=e.service_id WHERE ?1 IS NULL OR s.project_id=?1",
            )?;
            st.query_map([project], |r| {
                Ok(Edge {
                    id: r.get(0)?,
                    service_id: r.get(1)?,
                    resource_id: r.get(2)?,
                    env_name: r.get(3)?,
                    secret_path: r.get(4)?,
                    envs: crate::deps::parse_envs(&r.get::<_, String>(5)?),
                    derive: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
                    buckets: serde_json::from_str(&r.get::<_, String>(7)?).unwrap_or_default(),
                })
            })?
            .collect()
        })
        .unwrap_or_default()
    }

    pub fn insert_edge(&self, x: &Edge) -> R<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO edges(id,service_id,resource_id,env_name,secret_path,created_at,envs,derive,buckets) VALUES(?,?,?,?,?,?,?,?,?)
                 ON CONFLICT(service_id,env_name) DO UPDATE SET resource_id=excluded.resource_id, secret_path=excluded.secret_path,
                   envs=excluded.envs, derive=excluded.derive, buckets=excluded.buckets",
                params![
                    x.id,
                    x.service_id,
                    x.resource_id,
                    x.env_name,
                    x.secret_path,
                    now(),
                    crate::deps::join_envs(&x.envs),
                    serde_json::to_string(&x.derive).unwrap_or_else(|_| "{}".into()),
                    serde_json::to_string(&x.buckets).unwrap_or_else(|_| "[]".into())
                ],
            )
        })
        .map(|_| ())
    }

    pub fn delete_edge(&self, id: &str) -> R<()> {
        self.with(|c| c.execute("DELETE FROM edges WHERE id=?", [id])).map(|_| ())
    }

    pub fn links(&self) -> Vec<Link> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id,from_service_id,to_service_id,env_name,path,envs FROM service_links")?;
            st.query_map([], |r| {
                Ok(Link {
                    id: r.get(0)?,
                    from_service_id: r.get(1)?,
                    to_service_id: r.get(2)?,
                    env_name: r.get(3)?,
                    path: r.get(4)?,
                    envs: crate::deps::parse_envs(&r.get::<_, String>(5)?),
                })
            })?
            .collect()
        })
        .unwrap_or_default()
    }

    pub fn insert_link(&self, l: &Link) -> R<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO service_links(id,from_service_id,to_service_id,env_name,path,created_at,envs) VALUES(?,?,?,?,?,?,?)
                 ON CONFLICT(from_service_id,env_name) DO UPDATE SET to_service_id=excluded.to_service_id, path=excluded.path, envs=excluded.envs",
                params![l.id, l.from_service_id, l.to_service_id, l.env_name, l.path, now(), crate::deps::join_envs(&l.envs)],
            )
        })
        .map(|_| ())
    }

    pub fn delete_link(&self, id: &str) -> R<()> {
        self.with(|c| c.execute("DELETE FROM service_links WHERE id=?", [id])).map(|_| ())
    }

    pub fn groups(&self) -> Vec<Group> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT g.id, g.name, p.id FROM project_groups g LEFT JOIN projects p ON p.id = g.parent_id AND (p.group_id IS NULL OR p.group_id <> g.id) ORDER BY g.name",
            )?;
            st.query_map([], |r| Ok(Group { id: r.get(0)?, name: r.get(1)?, parent: r.get(2)? }))?.collect()
        })
        .unwrap_or_default()
    }

    /// Sets a group's parent. `manual`: the person's choice (the automatic rule never changes it again).
    pub fn set_group_parent(&self, id: &str, parent: Option<&str>, manual: bool) -> R<()> {
        self.with(|c| c.execute("UPDATE project_groups SET parent_id=?, parent_manual=? WHERE id=?", params![parent, manual as i64, id])).map(|_| ())
    }

    /// Groups the automatic parent rule may still set: no parent picked by the person and none that is valid now.
    pub fn groups_wanting_parent(&self) -> Vec<String> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT g.id FROM project_groups g LEFT JOIN projects p ON p.id = g.parent_id AND (p.group_id IS NULL OR p.group_id <> g.id)
                 WHERE g.parent_manual = 0 AND p.id IS NULL",
            )?;
            st.query_map([], |r| r.get(0))?.collect()
        })
        .unwrap_or_default()
    }

    pub fn insert_group(&self, g: &Group) -> R<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO project_groups(id,name,created_at) VALUES(?,?,?) ON CONFLICT(id) DO UPDATE SET name=excluded.name",
                params![g.id, g.name, now()],
            )
        })
        .map(|_| ())
    }

    pub fn delete_group(&self, id: &str) -> R<()> {
        self.with(|c| c.execute("DELETE FROM project_groups WHERE id=?", [id])).map(|_| ())
    }

    // canvas layout ----------------------------------------------------------------------------------------------

    pub fn layout(&self, scope: &str) -> (String, Value) {
        self.with(|c| {
            c.query_row("SELECT direction, positions FROM canvas_layouts WHERE scope=?", [scope], |r| {
                Ok((r.get::<_, String>(0)?, serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or(Value::Null)))
            })
            .optional()
        })
        .ok()
        .flatten()
        .unwrap_or_else(|| ("RIGHT".into(), Value::Object(Default::default())))
    }

    pub fn save_layout(&self, scope: &str, direction: &str, positions: &Value) -> R<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO canvas_layouts(scope,direction,positions,updated_at) VALUES(?,?,?,?)
                 ON CONFLICT(scope) DO UPDATE SET direction=excluded.direction, positions=excluded.positions, updated_at=excluded.updated_at",
                params![scope, direction, positions.to_string(), now()],
            )
        })
        .map(|_| ())
    }

    // events -----------------------------------------------------------------------------------------------------

    pub fn add_event(&self, kind: &str, project: Option<&str>, subject: Option<&str>, summary: &str) -> i64 {
        self.with(|c| {
            c.execute(
                "INSERT INTO events(at,kind,project_id,subject,summary) VALUES(?,?,?,?,?)",
                params![now(), kind, project, subject, summary],
            )?;
            // Keep the table bounded: 20k events is months of history.
            c.execute("DELETE FROM events WHERE id < (SELECT MAX(id) - 20000 FROM events)", [])?;
            Ok(c.last_insert_rowid())
        })
        .unwrap_or(0)
    }

    pub fn events(&self, project: Option<&str>, limit: usize) -> Vec<Event> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id,at,kind,project_id,subject,summary FROM events WHERE ?1 IS NULL OR project_id=?1 ORDER BY id DESC LIMIT ?2",
            )?;
            st.query_map(params![project, limit as i64], |r| {
                Ok(Event {
                    id: r.get(0)?,
                    at: r.get(1)?,
                    kind: r.get(2)?,
                    project_id: r.get(3)?,
                    subject: r.get(4)?,
                    summary: r.get(5)?,
                })
            })?
            .collect()
        })
        .unwrap_or_default()
    }

    // local vault rows (values sealed by vault.rs) ---------------------------------------------------------------

    pub fn vault_names(&self, owner: &str, env: &str) -> Vec<(String, String)> {
        self.with(|c| {
            let mut st = c.prepare("SELECT name, sealed FROM vault WHERE owner=? AND env=? ORDER BY name")?;
            st.query_map(params![owner, env], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
        })
        .unwrap_or_default()
    }

    pub fn vault_put(&self, owner: &str, env: &str, name: &str, sealed: Option<&str>) -> R<()> {
        self.with(|c| match sealed {
            Some(s) => c.execute(
                "INSERT INTO vault(owner,env,name,sealed,updated_at) VALUES(?,?,?,?,?)
                 ON CONFLICT(owner,env,name) DO UPDATE SET sealed=excluded.sealed, updated_at=excluded.updated_at",
                params![owner, env, name, s, now()],
            ),
            None => c.execute("DELETE FROM vault WHERE owner=? AND env=? AND name=?", params![owner, env, name]),
        })
        .map(|_| ())
    }

    pub fn vault_envs(&self, owner: &str) -> Vec<String> {
        self.with(|c| {
            let mut st = c.prepare("SELECT DISTINCT env FROM vault WHERE owner=? ORDER BY env")?;
            st.query_map([owner], |r| r.get(0))?.collect()
        })
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L10: an environment's value history and the LAN listener's sealed key count as sealed data (a missing
    /// `secret.key` then stops the engine instead of making a new key).
    #[test]
    fn value_history_and_the_lan_key_are_sealed_rows() {
        let s = Store::memory();
        assert!(!s.has_sealed_rows());
        s.with(|c| {
            c.execute("INSERT INTO env_versions(owner_kind, owner_id, env, n, reason, created_at) VALUES('project','p','dev',1,'x',0)", [])?;
            c.execute("INSERT INTO env_snapshots(version_id, sealed) VALUES(last_insert_rowid(), 'sealed')", [])
        })
        .unwrap();
        assert!(s.has_sealed_rows());
        let s = Store::memory();
        s.set_setting("remote.lanKey", &serde_json::json!("sealed")).unwrap();
        assert!(s.has_sealed_rows());
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("My App_2"), "my-app-2");
        assert_eq!(slug("--x--"), "x");
    }
    #[test]
    fn crud_and_cascade() {
        let s = Store::memory();
        let p = Project {
            id: "p".into(),
            name: "P".into(),
            path: "/tmp/p".into(),
            stack: "node".into(),
            stacks: vec!["node".into()],
            kind: "app".into(),
            group_id: None,
            run_env: "dev".into(),
            folder: "personal".into(),
            created_at: now(),
        };
        s.insert_project(&p).unwrap();
        assert_eq!(s.project("/tmp/p").unwrap(), p);
        let svc = Service {
            id: "p:web".into(),
            project_id: "p".into(),
            name: "web".into(),
            kind: "app".into(),
            command: "npm run dev".into(),
            cwd: ".".into(),
            port: Some(5173),
            framework: Some("vite".into()),
            stack: Some("node".into()),
            internal_only: false,
        };
        s.upsert_service(&svc).unwrap();
        assert_eq!(s.services(Some("p")), vec![svc.clone()]);
        // REVIEW-3 T7: `api@prod` would share the record of `api`'s command in `prod`.
        assert!(s.upsert_service(&Service { id: "p:web@prod".into(), name: "web@prod".into(), ..svc }).is_err());
        assert_eq!(s.services(Some("p")).len(), 1);
        s.add_event("project.added", Some("p"), None, "added");
        assert_eq!(s.events(Some("p"), 10).len(), 1);
        s.delete_project("p").unwrap();
        assert!(s.services(None).is_empty());
    }
    #[test]
    fn a_database_from_before_profiles_upgrades_in_place() {
        let dir = std::env::temp_dir().join(format!("forge-mig-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("forge.db");
        {
            // The schema as the previous Forge left it: every migration before this track's, by name.
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE _migrations (name TEXT PRIMARY KEY, at INTEGER NOT NULL);").unwrap();
            for (name, sql) in migrations().into_iter().take_while(|(n, _)| n != "core-edges-envs") {
                c.execute_batch(sql).unwrap();
                c.execute("INSERT INTO _migrations(name, at) VALUES(?, 0)", [&name]).unwrap();
            }
            c.execute_batch(
                "INSERT INTO projects(id,name,path,created_at) VALUES('p','P','/tmp/p-mig',0);
                 INSERT INTO services(id,project_id,name,created_at) VALUES('p:api','p','api',0);
                 INSERT INTO resources(id,project_id,kind,name,mode,created_at) VALUES('p:postgres','p','postgres','P postgres','shared',0);
                 INSERT INTO edges(id,service_id,resource_id,env_name,secret_path,created_at) VALUES('p:api>DATABASE_URL','p:api','p:postgres','DATABASE_URL','dev:/DATABASE_URL',0);",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let e = s.edges(Some("p"));
        assert_eq!(e.len(), 1);
        assert!(e[0].envs.is_empty() && e[0].derive.is_empty() && e[0].buckets.is_empty(), "an old connection applies everywhere, as before");
        s.with(|c| c.execute("INSERT INTO env_profiles(project_id, env, updated_at) VALUES('p','local',0)", [])).unwrap();
        s.with(|c| c.execute("INSERT INTO service_env(service_id, env, enabled) VALUES('p:api','local',0)", [])).unwrap();
        assert!(s.with(|c| c.execute("INSERT INTO env_profiles(project_id, env, safety, updated_at) VALUES('p','x','careless',0)", [])).is_err());
        let mut x = e[0].clone();
        x.envs = vec!["local".into()];
        x.derive.insert("DB_HOST".into(), "{host}".into());
        s.insert_edge(&x).unwrap();
        assert_eq!(s.edges(Some("p"))[0], x);
        drop(s);
        // Opening again runs nothing twice.
        Store::open(&path).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fts5_available() {
        let s = Store::memory();
        s.with(|c| {
            c.execute(
                "INSERT INTO code_chunks(content,symbol,project_id,path,start_line,end_line) VALUES('fn start_server() {}','start_server','p','a.rs',1,1)",
                [],
            )?;
            c.query_row("SELECT count(*) FROM code_chunks WHERE code_chunks MATCH 'server'", [], |r| r.get::<_, i64>(0))
        })
        .map(|n| assert_eq!(n, 1))
        .unwrap();
    }

    #[test]
    fn a_database_with_infisical_leftovers_opens_without_them() {
        let dir = std::env::temp_dir().join(format!("forge-noinf-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("forge.db");
        {
            // The schema as the previous Forge left it, with the infisical package installed and used.
            let c = Connection::open(&path).unwrap();
            c.execute_batch("PRAGMA foreign_keys=ON; CREATE TABLE _migrations (name TEXT PRIMARY KEY, at INTEGER NOT NULL);").unwrap();
            for (name, sql) in migrations().into_iter().take_while(|(n, _)| n != "core-no-infisical") {
                c.execute_batch(sql).unwrap();
                c.execute("INSERT INTO _migrations(name, at) VALUES(?, 0)", [&name]).unwrap();
            }
            c.execute_batch(
                "INSERT INTO projects(id,name,path,run_env,infisical_project_id,created_at) VALUES('p','P','/tmp/p-noinf','staging','inf-1',0);
                 INSERT INTO settings(key,value,updated_at) VALUES('endpoints.infisical','\"https://vault.example.com\"',0), ('editor','\"zed\"',0);
                 INSERT INTO secret_settings(key,sealed,updated_at) VALUES('infisicalClientId','x',0), ('infisicalClientSecret','y',0);
                 INSERT INTO packages(name,version,installed_at) VALUES('infisical',1,0), ('git',1,0);
                 CREATE TABLE infisical_syncs (id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL);
                 INSERT INTO _migrations(name, at) VALUES('pkg:infisical:1', 0);
                 INSERT INTO vault(owner,env,name,sealed,updated_at) VALUES('package:infisical','dev','INFISICAL_CLIENT_ID','s',0), ('project:p','dev','DATABASE_URL','s',0);",
            )
            .unwrap();
        }
        let s = Store::open(&path).unwrap();
        let p = s.project("p").unwrap();
        assert_eq!((p.name.as_str(), p.run_env.as_str()), ("P", "staging"));
        let n = |sql: &str| s.with(|c| c.query_row(sql, [], |r| r.get::<_, i64>(0))).unwrap();
        assert_eq!(n("SELECT count(*) FROM pragma_table_info('projects') WHERE name='infisical_project_id'"), 0);
        assert_eq!(n("SELECT count(*) FROM settings WHERE key='endpoints.infisical'"), 0);
        assert_eq!(n("SELECT count(*) FROM settings WHERE key='editor'"), 1);
        assert_eq!(n("SELECT count(*) FROM secret_settings"), 0);
        assert_eq!(n("SELECT count(*) FROM packages WHERE name='infisical'"), 0);
        assert_eq!(n("SELECT count(*) FROM packages WHERE name='git'"), 1);
        assert_eq!(n("SELECT count(*) FROM sqlite_master WHERE name='infisical_syncs'"), 0);
        assert_eq!(s.vault_names("package:infisical", "dev").len(), 0);
        assert_eq!(s.vault_names("project:p", "dev").len(), 1, "the project's own values stay");
        // Inserting and opening again keep working on the new shape.
        let mut q = p.clone();
        q.id = "q".into();
        q.path = "/tmp/q-noinf".into();
        s.insert_project(&q).unwrap();
        drop(s);
        assert_eq!(Store::open(&path).unwrap().project("q").unwrap(), q);
        let _ = std::fs::remove_dir_all(dir);
    }
}
