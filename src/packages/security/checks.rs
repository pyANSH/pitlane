//! The checks, each a function of what it reads (files, git output, listening sockets, docker answers) so tests feed
//! them directly:
//!
//! - `secrets`: the working tree (git's tracked and untracked-not-ignored files; every file when it isn't a repo).
//! - `history`: lines added in the last commits of every branch (`git log -p`).
//! - `dotenv`: env files on disk (they belong in the vault: the window's "Move to vault").
//! - `config`: `.forge/*.md` package configs holding a secret value (only vault names belong there).
//! - `ports`: services and the project's containers listening on every interface (0.0.0.0 / ::).
//! - `images`: the project's containers running as root.
//! - `dependencies`: OSV advisories (`osv`).

use super::rules::{self, Finding, Severity};
use crate::containers::Cli;
use std::path::Path;
use std::time::Duration;

/// Folders no check walks into.
pub const SKIP_DIRS: &[&str] = &["node_modules", ".git", "target", "dist", "build", ".next", ".nuxt", ".venv", "venv", "__pycache__", "vendor", ".cache", ".turbo", ".gradle", ".idea", "coverage", ".svelte-kit", ".parcel-cache"];
/// Files read per working-tree scan, and bytes.
const MAX_FILES: usize = 20_000;
const MAX_BYTES: u64 = 300 * 1024 * 1024;
/// Commits `history` reads (newest first, every branch), and the most output it reads.
pub const HISTORY_COMMITS: usize = 300;

/// `*` matches anything (slashes too); a pattern without `*` matches the path itself or anything under it.
pub fn glob_match(pat: &str, path: &str) -> bool {
    let pat = pat.trim().trim_start_matches("./");
    if pat.is_empty() {
        return false;
    }
    if !pat.contains('*') {
        let p = pat.trim_end_matches('/');
        return path == p || path.starts_with(&format!("{p}/"));
    }
    let parts: Vec<&str> = pat.split('*').collect();
    let mut rest = path;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            let Some(r) = rest.strip_prefix(part) else { return false };
            rest = r;
        } else if i == parts.len() - 1 {
            return rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(x) => rest = &rest[x + part.len()..],
                None => return false,
            }
        }
    }
    rest.is_empty()
}

fn git(root: &Path, args: &[&str], secs: u64) -> Option<String> {
    let mut c = std::process::Command::new("git");
    c.arg("-C").arg(root).args(args).env("GIT_TERMINAL_PROMPT", "0").env("LC_ALL", "C");
    match crate::supervisor::run_capture(&mut c, Duration::from_secs(secs)) {
        Ok((0, out)) => Some(out),
        _ => None,
    }
}

pub fn is_repo(root: &Path) -> bool {
    root.join(".git").exists()
}

/// The files the working-tree scan reads: git's tracked and untracked-not-ignored files in a repo (what could be
/// committed), else every file outside [`SKIP_DIRS`]. Relative, with `/`.
pub fn tree_files(root: &Path) -> Vec<String> {
    if is_repo(root)
        && let Some(out) = git(root, &["ls-files", "-z", "-co", "--exclude-standard"], 60)
    {
        let mut v: Vec<String> = out.split('\0').map(str::trim).filter(|s| !s.is_empty()).filter(|s| !s.split('/').any(|seg| SKIP_DIRS.contains(&seg))).map(String::from).collect();
        v.sort();
        v.dedup();
        v.truncate(MAX_FILES);
        return v;
    }
    fn walk(root: &Path, rel: &str, depth: usize, out: &mut Vec<String>) {
        if out.len() >= MAX_FILES || depth > 12 {
            return;
        }
        let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut ents: Vec<_> = rd.flatten().collect();
        ents.sort_by_key(|e| e.file_name());
        for f in ents {
            let name = f.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let Ok(m) = std::fs::symlink_metadata(f.path()) else { continue };
            if m.is_dir() && !SKIP_DIRS.contains(&name.as_str()) {
                walk(root, &child, depth + 1, out);
            } else if m.is_file() {
                out.push(child);
            }
        }
    }
    let mut out = vec![];
    walk(root, "", 0, &mut out);
    out
}

/// Secrets in the working tree. Env files are the `dotenv` check's, not this one's (a `.env` holds secrets by design).
pub fn secrets(root: &Path, skip: &dyn Fn(&str) -> bool) -> Vec<Finding> {
    let mut out = vec![];
    let mut read: u64 = 0;
    for rel in tree_files(root) {
        let name = rel.rsplit('/').next().unwrap_or(&rel);
        if skip(&rel) || crate::ext::envplus::files::is_env_name(name) {
            continue;
        }
        let p = root.join(&rel);
        let Ok(m) = std::fs::symlink_metadata(&p) else { continue };
        if !m.is_file() || m.len() > 2 * 1024 * 1024 {
            continue;
        }
        read += m.len();
        if read > MAX_BYTES {
            break;
        }
        let Ok(bytes) = std::fs::read(&p) else { continue };
        if !rules::scannable(name, &bytes) {
            continue;
        }
        out.extend(rules::scan_text(&rel, &String::from_utf8_lossy(&bytes)));
    }
    out
}

/// Lines added in `git log -p` output (`commits` newest first, `-U0`): each (commit, file) block scanned once, its
/// findings named `path@<commit>` at the line it had in that commit.
pub fn history_from_log(log: &str, skip: &dyn Fn(&str) -> bool) -> Vec<Finding> {
    struct Block {
        sha: String,
        path: String,
        lines: Vec<(usize, String)>,
    }
    let mut blocks: Vec<Block> = vec![];
    let (mut sha, mut path, mut next) = (String::new(), String::new(), 0usize);
    for l in log.lines() {
        if let Some(s) = l.strip_prefix("commit:") {
            sha = s.trim().chars().take(12).collect();
            path.clear();
        } else if let Some(p) = l.strip_prefix("+++ ") {
            path = p.strip_prefix("b/").unwrap_or(p).to_string();
            if path == "/dev/null" {
                path.clear();
            }
        } else if l.starts_with("@@") {
            // `@@ -a,b +c,d @@`: added lines start at c.
            next = l.split_whitespace().find_map(|w| w.strip_prefix('+')).and_then(|w| w.split(',').next()?.parse().ok()).unwrap_or(1);
        } else if let Some(added) = l.strip_prefix('+') {
            if path.is_empty() || sha.is_empty() {
                continue;
            }
            match blocks.last_mut() {
                Some(b) if b.sha == sha && b.path == path => b.lines.push((next, added.to_string())),
                _ => blocks.push(Block { sha: sha.clone(), path: path.clone(), lines: vec![(next, added.to_string())] }),
            }
            next += 1;
        }
    }
    let mut out: Vec<Finding> = vec![];
    for b in blocks {
        let name = b.path.rsplit('/').next().unwrap_or(&b.path);
        if skip(&b.path) || crate::ext::envplus::files::is_env_name(name) || !rules::scannable(name, b"") {
            continue;
        }
        let text: Vec<&str> = b.lines.iter().map(|x| x.1.as_str()).collect();
        for mut f in rules::scan_text(&b.path, &text.join("\n")) {
            // The same secret in several commits is one finding (its newest commit): the fingerprint has no commit.
            let fp = rules::fingerprint(&["history", &f.fingerprint]);
            if out.iter().any(|x| x.fingerprint == fp) {
                continue;
            }
            f.check = "history".into();
            f.line = b.lines.get(f.line.saturating_sub(1)).map(|x| x.0).unwrap_or(0);
            f.detail = format!("{} · in commit {}", f.detail, b.sha);
            f.path = format!("{}@{}", b.path, b.sha);
            f.fingerprint = fp;
            out.push(f);
        }
    }
    out
}

/// Secrets in the last [`HISTORY_COMMITS`] commits of every branch. None: not a repo, or git failed.
pub fn history(root: &Path, skip: &dyn Fn(&str) -> bool) -> Option<Vec<Finding>> {
    if !is_repo(root) {
        return Some(vec![]);
    }
    let n = format!("-n{HISTORY_COMMITS}");
    let log = git(root, &["log", "--all", "-p", "-U0", "--no-color", "--no-ext-diff", "--no-renames", "--diff-filter=AM", &n, "--format=commit:%H"], 120)?;
    Some(history_from_log(&log, skip))
}

/// Env files on disk: their values belong in the vault. Tracked by git: worse (they are in the repo too).
pub fn dotenv(root: &Path, skip: &dyn Fn(&str) -> bool) -> Vec<Finding> {
    use crate::ext::envplus::files::{OnDisk, disk_files};
    let tracked: Vec<String> = if is_repo(root) { git(root, &["ls-files", "-z"], 30).map(|o| o.split('\0').map(String::from).collect()).unwrap_or_default() } else { vec![] };
    disk_files(root)
        .into_iter()
        .filter(|(rel, k)| *k == OnDisk::File && !skip(rel))
        .map(|(rel, _)| {
            let in_git = tracked.iter().any(|t| t == &rel);
            let (sev, title) = if in_git { (Severity::High, "Env file committed to git") } else { (Severity::Medium, "Env file on disk, outside the vault") };
            Finding::new("dotenv", if in_git { "dotenv-committed" } else { "dotenv-on-disk" }, sev, title, &rel, 0, "Its values belong in Forge's vault: Move to vault takes them in and the file off the disk.", "").with_fix("move-to-vault")
        })
        .collect()
}

/// `.forge/*.md` package configs: a secret value in them (front matter or body) is a finding. Only vault names go
/// there (PLAN-v5 §0.4).
pub fn forge_configs(root: &Path) -> Vec<Finding> {
    let dir = root.join(".forge");
    let Ok(rd) = std::fs::read_dir(&dir) else { return vec![] };
    let mut out = vec![];
    let mut files: Vec<_> = rd.flatten().filter(|f| f.file_name().to_string_lossy().ends_with(".md")).collect();
    files.sort_by_key(|f| f.file_name());
    for f in files {
        let rel = format!(".forge/{}", f.file_name().to_string_lossy());
        let Ok(text) = std::fs::read_to_string(f.path()) else { continue };
        let mut found: Vec<Finding> = rules::scan_text(&rel, &text);
        // The front matter by the config's own rule (a non-name under `password:`, a long random value).
        if let Ok(doc) = crate::packages::frontmatter::parse_doc(&text) {
            let mut bad = vec![];
            front_secrets("", &serde_json::Value::Object(doc.front), &mut bad);
            for (key, v) in bad {
                let line = text.lines().position(|l| l.trim_start().starts_with(&format!("{key}:")) || l.contains(&v)).map(|x| x + 1).unwrap_or(0);
                if !found.iter().any(|x| x.line == line && line > 0) {
                    found.push(Finding::new("config", "config-secret", Severity::High, format!("`{key}` holds a value that looks like a secret"), &rel, line, rules::mask(&v), &rules::fingerprint(&[&v])));
                }
            }
        }
        for mut x in found {
            x.check = "config".into();
            x.severity = x.severity.max(Severity::High);
            out.push(x);
        }
    }
    out
}

fn front_secrets(key: &str, v: &serde_json::Value, out: &mut Vec<(String, String)>) {
    use serde_json::Value;
    match v {
        Value::String(s) if key != "status" && key != "package" && crate::packages::config::looks_secret(key, s) => out.push((key.to_string(), s.clone())),
        Value::Array(a) => a.iter().for_each(|x| front_secrets(key, x, out)),
        Value::Object(m) => m.iter().for_each(|(k, x)| front_secrets(if key.is_empty() { k } else { key }, x, out)),
        _ => {}
    }
}

// ports --------------------------------------------------------------------------------------------------------------------

/// A listening TCP socket: its address (`0.0.0.0`, `::`, `127.0.0.1`) and port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listener {
    pub addr: String,
    pub port: u16,
}

impl Listener {
    pub fn everywhere(&self) -> bool {
        matches!(self.addr.as_str(), "0.0.0.0" | "::" | "*" | "[::]")
    }
}

/// `/proc/net/tcp` and `/proc/net/tcp6` lines in state 0A (listen).
pub fn parse_proc_net(text: &str, v6: bool) -> Vec<Listener> {
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() < 4 || f[3] != "0A" {
                return None;
            }
            let (a, p) = f[1].split_once(':')?;
            let port = u16::from_str_radix(p, 16).ok()?;
            let addr = if v6 {
                if a.chars().all(|c| c == '0') { "::".to_string() } else if a == "00000000000000000000000001000000" { "::1".to_string() } else { a.to_string() }
            } else {
                let n = u32::from_str_radix(a, 16).ok()?.to_le_bytes();
                format!("{}.{}.{}.{}", n[0], n[1], n[2], n[3])
            };
            Some(Listener { addr, port })
        })
        .collect()
}

/// `netstat -an` (macOS, Windows): `tcp4 0 0 *.3000 *.* LISTEN`, `TCP 0.0.0.0:3000 0.0.0.0:0 LISTENING`.
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub fn parse_netstat(text: &str) -> Vec<Listener> {
    text.lines()
        .filter(|l| l.contains("LISTEN"))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            // macOS / Linux: `proto recv-q send-q local ...`; Windows: `proto local ...`.
            let local = if f.get(1).is_some_and(|x| x.parse::<u64>().is_ok()) { f.get(3)? } else { f.get(1)? };
            let (addr, port) = if local.contains(':') { local.rsplit_once(':')? } else { local.rsplit_once('.')? };
            Some(Listener { addr: addr.trim_matches(['[', ']']).to_string(), port: port.parse().ok()? })
        })
        .collect()
}

/// This computer's listening TCP sockets.
pub fn listeners() -> Vec<Listener> {
    #[cfg(target_os = "linux")]
    {
        let mut v = parse_proc_net(&std::fs::read_to_string("/proc/net/tcp").unwrap_or_default(), false);
        v.extend(parse_proc_net(&std::fs::read_to_string("/proc/net/tcp6").unwrap_or_default(), true));
        v
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut c = std::process::Command::new("netstat");
        c.args(["-an"]);
        crate::supervisor::run_capture(&mut c, Duration::from_secs(10)).map(|(_, o)| parse_netstat(&o)).unwrap_or_default()
    }
}

/// Services (name, port) listening on every interface.
pub fn ports(services: &[(String, u16)], listening: &[Listener]) -> Vec<Finding> {
    services
        .iter()
        .filter_map(|(name, port)| {
            let l = listening.iter().find(|l| l.port == *port && l.everywhere())?;
            Some(Finding::new(
                "ports",
                "bound-to-all",
                Severity::Medium,
                format!("{name} listens on every network interface"),
                name,
                0,
                format!("{}:{port}: anyone on the same network can reach it. Bind it to 127.0.0.1 (e.g. --host 127.0.0.1) unless that is wanted.", l.addr),
                &port.to_string(),
            ))
        })
        .collect()
}

// containers -------------------------------------------------------------------------------------------------------------

/// The project's containers: Forge's dev container (`forge-dc-<project>`), its compose project and anything labelled
/// `forge.project=<id>`. `docker ps --format '{{.ID}}\t{{.Names}}\t{{.Ports}}\t{{.Labels}}'` lines -> (id, name, ports).
pub fn project_containers(ps: &str, project: &str) -> Vec<(String, String, String)> {
    let dc = crate::ext::devtools::devcontainer::dc_name(project);
    ps.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.splitn(4, '\t').collect();
            if f.len() < 4 {
                return None;
            }
            let labels = f[3];
            let mine = f[1] == dc
                || f[1].starts_with(&format!("{dc}-"))
                || f[1].starts_with(&format!("{dc}_"))
                || labels.split(',').any(|kv| kv == format!("forge.project={project}") || kv == format!("com.docker.compose.project={dc}"));
            mine.then(|| (f[0].to_string(), f[1].to_string(), f[2].to_string()))
        })
        .collect()
}

pub const PS_FORMAT: &str = "{{.ID}}\t{{.Names}}\t{{.Ports}}\t{{.Labels}}";

/// Ports a container publishes on every interface (`0.0.0.0:5432->5432/tcp`, `:::5432->5432/tcp`).
pub fn published_everywhere(ports: &str) -> Vec<String> {
    ports
        .split(", ")
        .filter(|p| p.contains("->") && (p.starts_with("0.0.0.0:") || p.starts_with(":::") || p.starts_with("[::]:")))
        .map(|p| p.split("->").next().unwrap_or(p).to_string())
        .collect()
}

/// `ports` and `images` for the project's running containers, through Docker. Err: Docker didn't answer.
pub fn containers(cli: &dyn Cli, project: &str, want_ports: bool, want_images: bool) -> Result<Vec<Finding>, String> {
    let ps = cli.docker(&["ps", "--no-trunc", "--format", PS_FORMAT], Duration::from_secs(15))?;
    let mine = project_containers(&ps, project);
    let mut out = vec![];
    for (id, name, ports) in &mine {
        if want_ports {
            for at in published_everywhere(ports) {
                out.push(Finding::new("ports", "container-bound-to-all", Severity::Medium, format!("Container {name} publishes a port on every interface"), name, 0, format!("{at}: anyone on the same network can reach it. Publish it on 127.0.0.1 instead."), &at));
            }
        }
        if want_images {
            let user = cli.docker(&["inspect", "--format", "{{.Config.User}}|{{.Config.Image}}", "--", id], Duration::from_secs(15)).unwrap_or_default();
            let (u, image) = user.trim().split_once('|').unwrap_or((user.trim(), ""));
            if runs_as_root(u) {
                out.push(Finding::new("images", "runs-as-root", Severity::Low, format!("Container {name} runs as root"), name, 0, format!("Image {image} has no USER (or USER root): a break-out from the app is root in the container. Add a non-root USER to its Dockerfile or devcontainer (remoteUser)."), image));
            }
        }
    }
    Ok(out)
}

/// Docker's `Config.User`: empty, `root`, `0` or `0:0` is root.
pub fn runs_as_root(user: &str) -> bool {
    let u = user.trim();
    u.is_empty() || u == "root" || u.split(':').next() == Some("0") || u.starts_with("root:")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs() {
        assert!(glob_match("fixtures", "fixtures/a/b.ts"));
        assert!(glob_match("fixtures/", "fixtures/a.ts"));
        assert!(!glob_match("fixtures", "fixturesx/a.ts"));
        assert!(glob_match("*.test.ts", "src/a.test.ts"));
        assert!(glob_match("src/*/keys.json", "src/a/keys.json"));
        assert!(!glob_match("src/*/keys.json", "src/a/keys.yaml"));
        assert!(!glob_match("", "x"));
    }

    #[test]
    fn history_names_the_commit_and_the_line_it_had() {
        let gh = format!("ghp_{}", "Zq81LmN0pR".repeat(4)).chars().take(40).collect::<String>();
        let log = format!(
            "commit:aaaaaaaaaaaaaaaa\n\ndiff --git a/src/k.ts b/src/k.ts\n--- a/src/k.ts\n+++ b/src/k.ts\n@@ -10,0 +11,2 @@\n+const a = 1;\n+const t = \"{gh}\";\ncommit:bbbbbbbbbbbbbbbb\n+++ b/src/k.ts\n@@ -1 +1 @@\n+const t = \"{gh}\";\n+++ b/.env\n@@ -0,0 +1 @@\n+TOKEN={gh}\n"
        );
        let f = history_from_log(&log, &|_| false);
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!((f[0].check.as_str(), f[0].path.as_str(), f[0].line), ("history", "src/k.ts@aaaaaaaaaaaa", 12));
        assert!(!f[0].detail.contains(&gh));
        assert!(history_from_log(&log, &|p| p.starts_with("src")).is_empty());
    }

    #[test]
    fn listeners_are_read() {
        let tcp = "  sl  local_address rem_address   st\n   0: 00000000:0BB8 00000000:0000 0A 0\n   1: 0100007F:1F90 00000000:0000 0A 0\n   2: 0100007F:1F91 0100007F:9999 01 0\n";
        assert_eq!(parse_proc_net(tcp, false), [Listener { addr: "0.0.0.0".into(), port: 3000 }, Listener { addr: "127.0.0.1".into(), port: 8080 }]);
        let tcp6 = "  sl\n   0: 00000000000000000000000000000000:1388 00000000000000000000000000000000:0000 0A 0\n";
        assert_eq!(parse_proc_net(tcp6, true), [Listener { addr: "::".into(), port: 5000 }]);
        let mac = "tcp4       0      0  *.3000                 *.*                    LISTEN\ntcp4       0      0  127.0.0.1.8080         *.*                    LISTEN\n";
        assert_eq!(parse_netstat(mac), [Listener { addr: "*".into(), port: 3000 }, Listener { addr: "127.0.0.1".into(), port: 8080 }]);
        let win = "  TCP    0.0.0.0:3000           0.0.0.0:0              LISTENING\n  TCP    127.0.0.1:8080         0.0.0.0:0              LISTENING\n";
        assert_eq!(parse_netstat(win), [Listener { addr: "0.0.0.0".into(), port: 3000 }, Listener { addr: "127.0.0.1".into(), port: 8080 }]);
        let svcs = vec![("web".to_string(), 3000), ("api".to_string(), 8080)];
        let f = ports(&svcs, &parse_netstat(win));
        assert_eq!(f.iter().map(|x| x.path.as_str()).collect::<Vec<_>>(), ["web"]);
    }

    #[test]
    fn containers_through_a_fake_docker() {
        use crate::containers::tests::Fake;
        let fake = Fake::default();
        fake.answer("ps", Ok("c1\tforge-dc-shop\t0.0.0.0:3000->3000/tcp, 127.0.0.1:9229->9229/tcp\tforge.project=shop\nc2\tforge-postgres\t127.0.0.1:18032->5432/tcp\tforge.managed=1\nc3\tother\t0.0.0.0:80->80/tcp\t\n"));
        fake.answer("inspect", Ok("|node:22\n"));
        let f = containers(&fake, "shop", true, true).unwrap();
        assert_eq!(f.iter().map(|x| x.rule.as_str()).collect::<Vec<_>>(), ["container-bound-to-all", "runs-as-root"]);
        assert!(fake.calls().iter().any(|c| c.starts_with("inspect --format") && c.ends_with("-- c1")));
        assert!(!fake.calls().iter().any(|c| c.ends_with("c3")), "another project's container is never inspected");
        assert!(runs_as_root("0:0") && runs_as_root("") && !runs_as_root("node") && !runs_as_root("1000:1000"));
    }

    #[test]
    fn dotenv_and_config_checks_on_a_folder() {
        let d = std::env::temp_dir().join(format!("forge-sec-checks-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(d.join(".forge")).unwrap();
        std::fs::write(d.join(".env"), "A=1\n").unwrap();
        std::fs::write(d.join(".env.example"), "A=\n").unwrap();
        let pw = format!("{}{}", "Hk29fLq8", "Zr71Wp03");
        std::fs::write(d.join(".forge/deploy.md"), format!("---\npackage: deploy\nversion: 1\nstatus: ready\npassword: {pw}\n---\n# Deploy\n")).unwrap();
        std::fs::write(d.join(".forge/git.md"), "---\npackage: git\nversion: 1\nstatus: ready\nsecrets: [GITHUB_TOKEN]\n---\n").unwrap();
        let f = dotenv(&d, &|_| false);
        assert_eq!(f.iter().map(|x| (x.path.as_str(), x.fix.as_deref())).collect::<Vec<_>>(), [(".env", Some("move-to-vault"))]);
        let c = forge_configs(&d);
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!((c[0].path.as_str(), c[0].line, c[0].severity), (".forge/deploy.md", 5, Severity::High));
        assert!(!c[0].detail.contains(&pw));
        let _ = std::fs::remove_dir_all(d);
    }
}
