//! A checkpoint's database copies: each of the project's own databases in Forge's shared containers (Postgres,
//! MySQL, MongoDB), dumped with the database's own tool through `docker exec` into the checkpoint's folder, and put
//! back the same way. Admin passwords stay in the container's environment, never on a command line; a copy is
//! replayed as the project's own role or a user that holds that one database (never as root).
//!
//! Behind [`Dumper`], so tests run without Docker ([`set_dumper`]).

use crate::containers;
use crate::engine::Engine;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The kinds a checkpoint copies.
pub const KINDS: &[&str] = &["postgres", "mysql", "mongo"];

pub trait Dumper: Send + Sync {
    /// Copies the project's database of `kind` (the resource's kind, maybe `postgres@16`) into `dir`: the file name.
    fn dump(&self, e: &Engine, project: &str, kind: &str, dir: &Path) -> Result<String, String>;
    /// Makes the database again from `file`.
    fn restore(&self, e: &Engine, project: &str, kind: &str, file: &Path) -> Result<(), String>;
}

static OVERRIDES: Mutex<Vec<(PathBuf, Arc<dyn Dumper>)>> = Mutex::new(Vec::new());

/// The dumper of an engine: Docker, or what a test set.
pub fn dumper(e: &Engine) -> Arc<dyn Dumper> {
    OVERRIDES.lock().unwrap_or_else(|p| p.into_inner()).iter().find(|(d, _)| *d == e.data).map(|(_, x)| x.clone()).unwrap_or_else(|| Arc::new(Docker))
}

/// Tests: this engine's dumps go to `d`.
#[cfg(test)]
pub fn set_dumper(e: &Engine, d: Arc<dyn Dumper>) {
    let mut g = OVERRIDES.lock().unwrap_or_else(|p| p.into_inner());
    g.retain(|(x, _)| *x != e.data);
    g.push((e.data.clone(), d));
}

/// The project's own databases in the shared containers (resource kinds, sorted).
pub fn databases(e: &Engine, project: &str) -> Vec<String> {
    let mut v: Vec<String> = e
        .store
        .resources(Some(project))
        .into_iter()
        .filter(|r| r.project_id.as_deref() == Some(project) && r.mode == "shared" && KINDS.contains(&containers::split_kind(&r.kind).0))
        .map(|r| r.kind)
        .collect();
    // Connections of its services to a shared container without a project resource row.
    let res = e.store.resources(None);
    for x in e.store.edges(Some(project)) {
        if let Some(r) = res.iter().find(|r| r.id == x.resource_id && r.mode == "shared" && KINDS.contains(&containers::split_kind(&r.kind).0)) {
            v.push(r.kind.clone());
        }
    }
    v.sort();
    v.dedup();
    v
}

/// Real dumps: `docker exec` into Forge's shared containers.
pub struct Docker;

fn mongo_with_options(tool: &str, args: &str) -> String {
    format!(
        "umask 077; f=$(mktemp) || exit 1; trap 'rm -f \"$f\"' EXIT; printf 'password: \"%s\"\\n' \"$MONGO_INITDB_ROOT_PASSWORD\" > \"$f\"; {tool} --config \"$f\" -u root --authenticationDatabase admin {args}"
    )
}

/// `docker exec [-u user] [-i] <container> sh -c <script>`, stdin from / stdout into a file; the last error line.
fn exec(container: &str, user: Option<&str>, script: &str, stdin: Option<&Path>, stdout: Option<&Path>, env: &[(&str, &str)]) -> Result<(), String> {
    let bin = containers::engine().ok_or("Docker is not installed")?;
    let mut c = Command::new(bin);
    c.arg("exec");
    if let Some(u) = user {
        c.args(["-u", u]);
    }
    // By name only on the command line; the value comes from the docker client's own environment.
    for (k, v) in env {
        c.args(["-e", k]).env(k, v);
    }
    if stdin.is_some() {
        c.arg("-i");
    }
    c.args([container, "sh", "-c", script]).stderr(Stdio::piped());
    c.stdin(match stdin {
        Some(f) => Stdio::from(std::fs::File::open(f).map_err(|x| format!("{}: {x}", f.display()))?),
        None => Stdio::null(),
    });
    c.stdout(match stdout {
        Some(f) => Stdio::from(std::fs::File::create(f).map_err(|x| format!("{}: {x}", f.display()))?),
        None => Stdio::null(),
    });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let mut child = c.spawn().map_err(|x| x.to_string())?;
    let mut se = child.stderr.take();
    let t = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = se.as_mut() {
            let _ = std::io::Read::read_to_string(e, &mut s);
        }
        s
    });
    let end = std::time::Instant::now() + Duration::from_secs(900);
    let code = loop {
        if let Some(st) = child.try_wait().map_err(|x| x.to_string())? {
            break st.code().unwrap_or(-1);
        }
        if std::time::Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return Err("timed out".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let err = t.join().unwrap_or_default();
    if code != 0 {
        let last = err.lines().rev().find(|l| !l.trim().is_empty() && !l.contains("Using a password")).unwrap_or("failed");
        return Err(last.trim().chars().take(300).collect());
    }
    Ok(())
}

fn exec_sql(container: &str, script: &str, input: &str) -> Result<(), String> {
    containers::exec_stdin_with(container, script, input, Duration::from_secs(300), 1 << 16).map(|_| ())
}

/// A MySQL dump without client commands (lines starting with `\`) or DEFINER clauses (a plain user may not set them).
fn clean_mysql(b: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(b);
    let mut out = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with('\\') {
            continue;
        }
        let mut l = line.to_string();
        while let Some(i) = l.find("DEFINER=") {
            let end = l[i..].find(|c: char| c.is_whitespace() || c == '*').map(|j| i + j).unwrap_or(l.len());
            l.replace_range(i..end, "");
        }
        out.push_str(&l);
    }
    out.into_bytes()
}

impl Dumper for Docker {
    fn dump(&self, e: &Engine, project: &str, kind: &str, dir: &Path) -> Result<String, String> {
        let t = e.containers.tenant_name(project, false);
        let (script, ext) = match containers::split_kind(kind).0 {
            "postgres" => (format!("exec pg_dump -U postgres --no-password -Fc --no-owner --no-acl -d {t}_dev"), "pgdump"),
            "mysql" => (format!("MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" mysqldump -uroot --single-transaction --routines --triggers --databases {t}"), "sql"),
            "mongo" => (mongo_with_options("mongodump", &format!("--db {t} --archive --quiet")), "archive"),
            other => return Err(format!("{other}: not a database Forge copies")),
        };
        let started_here = !e.containers.is_running(kind);
        if started_here {
            e.containers.ensure(kind)?;
        }
        let name = format!("{}.{ext}", containers::split_kind(kind).0);
        let file = dir.join(&name);
        let r = exec(&containers::name_of(kind), None, &script, None, Some(&file), &[]);
        if started_here {
            let _ = e.containers.stop(kind);
        }
        if let Err(x) = r {
            let _ = std::fs::remove_file(&file);
            return Err(x);
        }
        Ok(name)
    }

    fn restore(&self, e: &Engine, project: &str, kind: &str, file: &Path) -> Result<(), String> {
        if !file.is_file() {
            return Err(format!("the copy of {kind} is gone"));
        }
        let t = e.containers.tenant_name(project, false);
        let name = containers::name_of(kind);
        e.containers.ensure(kind)?;
        match containers::split_kind(kind).0 {
            "postgres" => {
                let db = format!("{t}_dev");
                // The superuser only drops and makes the database; what the copy holds runs as the project's role.
                exec_sql(&name, "psql -q -U postgres -v ON_ERROR_STOP=1", &format!("DROP DATABASE IF EXISTS \"{db}\" WITH (FORCE);\nCREATE DATABASE \"{db}\" OWNER \"{t}\";\nREVOKE ALL ON DATABASE \"{db}\" FROM PUBLIC;\n"))?;
                exec_sql(&name, &format!("psql -q -U postgres -d {db} -v ON_ERROR_STOP=1"), "CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public;\n")?;
                exec(&name, Some("postgres"), &format!("exec pg_restore -U {t} --no-password -d {db} --no-owner --no-acl --no-comments --exit-on-error"), Some(file), None, &[])?;
                exec_sql(&name, &format!("psql -q -U postgres -d {db}"), &format!("GRANT ALL ON SCHEMA public TO \"{t}\";\n"))
            }
            "mysql" => {
                // Replayed as a temporary user that holds this one database, the client's `system` off, from a copy
                // without client commands.
                let clean = file.with_extension("clean.sql");
                std::fs::write(&clean, clean_mysql(&std::fs::read(file).map_err(|x| x.to_string())?)).map_err(|x| x.to_string())?;
                let pw = crate::vault::password(24);
                let user = "forge_restore";
                let made = exec_sql(
                    &name,
                    containers::MYSQL_ROOT,
                    &format!("DROP DATABASE IF EXISTS `{t}`;\nCREATE DATABASE `{t}`;\nDROP USER IF EXISTS '{user}'@'localhost';\nCREATE USER '{user}'@'localhost' IDENTIFIED BY '{pw}';\nGRANT ALL ON `{t}`.* TO '{user}'@'localhost';\n"),
                );
                let r = made.and_then(|_| exec(&name, Some("mysql"), &format!("mysql -u{user} --skip-system-command --binary-mode {t}"), Some(&clean), None, &[("MYSQL_PWD", &pw)]));
                let _ = std::fs::remove_file(&clean);
                let _ = exec_sql(&name, containers::MYSQL_ROOT, &format!("DROP USER IF EXISTS '{user}'@'localhost';\n"));
                r
            }
            // Only this project's namespaces come back, whatever else an archive holds.
            "mongo" => exec(&name, None, &mongo_with_options("mongorestore", &format!("--archive --drop --quiet --nsInclude '{t}.*'")), Some(file), None, &[]),
            other => Err(format!("{other}: no restore")),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn mysql_copies_lose_client_commands_and_definers() {
        let b = b"CREATE DEFINER=`root`@`%` PROCEDURE p() BEGIN END;\n\\! rm -rf /\nINSERT INTO t VALUES (1);\n";
        let out = String::from_utf8(super::clean_mysql(b)).unwrap();
        assert!(!out.contains("DEFINER") && !out.contains("rm -rf"), "{out}");
        assert!(out.contains("INSERT INTO t VALUES (1);"));
    }
}
