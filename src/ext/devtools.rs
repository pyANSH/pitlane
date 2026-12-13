//! Dev tools (v2 `devcontainers.ts`, `projectcontainers.ts`, core `devcontainer.ts`; migrations 0013 runner,
//! 0014 project_containers, 0025 project kind): the container / devcontainer runner. Native per OS: no wslpath.
//!
//!   GET    /api/projects/:id/runner                  {docker, devcontainer, services: [{runner, container...}]}
//!   PUT    /api/projects/:id/runner                  {service?, runner: host | container | devcontainer, image?, ...}

pub mod devcontainer;
pub mod runner;

use super::Routed;
use crate::engine::Engine;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;
use tiny_http::Method;

/// The engine hooks (see runner.rs): `wrap_spec` in `Engine::start`, `on_stop` in `Engine::stop`.
pub use runner::{on_remove, on_stop, wrap_spec};

pub const SCHEMA: &str = r#"
CREATE TABLE project_mcp (
  project_id TEXT PRIMARY KEY REFERENCES projects(id) ON DELETE CASCADE,
  service TEXT, transport TEXT CHECK (transport IN ('http','sse','stdio')), path TEXT, command TEXT,
  headers TEXT NOT NULL DEFAULT '{}', updated_at INTEGER NOT NULL);
CREATE TABLE project_containers (
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE, name TEXT NOT NULL,
  kind TEXT NOT NULL, image TEXT NOT NULL, ports TEXT NOT NULL DEFAULT '[]', env TEXT NOT NULL DEFAULT '{}',
  secret_env TEXT NOT NULL DEFAULT '[]', command TEXT, volume_path TEXT, host_network INTEGER NOT NULL DEFAULT 0,
  repo_mount TEXT, source TEXT NOT NULL, created_at INTEGER NOT NULL, UNIQUE (project_id, name));
"#;

pub(crate) type E = (u16, String);

pub(crate) fn bad(m: impl Into<String>) -> E {
    (400, m.into())
}
pub(crate) fn not_found() -> E {
    (404, "not found".into())
}
pub(crate) fn conflict(m: impl Into<String>) -> E {
    (409, m.into())
}

// shared helpers ------------------------------------------------------------------------------------------------------

/// Forge's own files for this feature (override configs, scripts, short-lived env files).
pub(crate) fn work_dir(e: &Engine) -> PathBuf {
    e.data.join("devtools")
}

pub(crate) fn quote_for(windows: bool, s: &str) -> String {
    let safe = !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_./:=@,+".contains(c) || (windows && c == '\\'));
    if safe {
        return s.to_string();
    }
    if windows {
        // Paths and names only go through here: a `"` can't be in a Windows path, so it is dropped.
        format!("\"{}\"", s.replace('"', ""))
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// `n` random bytes as hex (ids, the Inspector's token, temp file names).
pub(crate) fn rand_hex(n: usize) -> String {
    let b: [u8; 32] = crate::vault::random_bytes();
    crate::vault::hex(&b[..n.min(32)])
}

// HTTP ----------------------------------------------------------------------------------------------------------------

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, body: &Value) -> Routed {
    use Method::*;
    let _ = q;
    let r = match (m, seg) {
        (Get, ["api", "projects", id, "runner"]) => runner::view(e, id),
        (Put, ["api", "projects", id, "runner"]) => runner::set(e, id, body),
        _ => return None,
    };
    Some(r)
}

// background ----------------------------------------------------------------------------------------------------------

/// Nothing ticks. At start, any env file a crash left
/// behind (they live for the seconds `docker create` takes) is removed.
pub fn background(e: &Engine) {
    runner::sweep_env_files(e);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;

    pub fn engine() -> (Engine, std::path::PathBuf, String) {
        let tmp = std::env::temp_dir().join(format!("forge-devt-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("toolbox");
        std::fs::create_dir_all(proj.join("packages").join("mcp")).unwrap();
        std::fs::write(proj.join("package.json"), r#"{"scripts":{"dev":"node server.js"}}"#).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        (e, tmp, p.id)
    }

    pub fn api(e: &Engine, m: Method, path: &str, b: Value) -> Result<Value, E> {
        let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        route(e, &m, &seg, &BTreeMap::new(), &b).unwrap()
    }

    #[test]
    fn quoting_per_os() {
        assert_eq!(quote_for(false, "docker"), "docker");
        assert_eq!(quote_for(false, "/a b/c"), "'/a b/c'");
        assert_eq!(quote_for(false, "it's"), r"'it'\''s'");
        assert_eq!(quote_for(true, r"C:\Program Files\Android\adb.exe"), r#""C:\Program Files\Android\adb.exe""#);
        assert_eq!(quote_for(true, r"C:\sdk\adb.exe"), r"C:\sdk\adb.exe");
    }

    #[test]
    fn unknown_paths() {
        let (e, tmp, _) = engine();
        assert!(route(&e, &Method::Get, &["api", "nope"], &BTreeMap::new(), &json!({})).is_none());
        assert_eq!(api(&e, Method::Get, "/api/projects/nope/runner", json!({})).unwrap_err().0, 404);
        let _ = std::fs::remove_dir_all(tmp);
    }
}
