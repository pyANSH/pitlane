//! Requirements preflight (v2 "Before you import"): what a folder needs from this computer, read from its files
//! (`.nvmrc`, `engines`, `.python-version`, `requires-python`, `go.mod`, `.tool-versions`, `mise.toml`, lock files,
//! `global.json`, `composer.json`...), its services' databases (Docker), the applied manifest's needs (runtimes,
//! system packages, resources, hardware) and the secrets only the user can give (names only). Each one is then
//! checked here: on PATH and at a version that satisfies it, the package manager's database, Docker, the vault.
//! Stored per project in `project_requirements`. Never a secret value: env files give names only.

use super::tools::{self, Os, Pm};
use crate::engine::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Requirement {
    /// `runtime:node@>=20`, `tool:pnpm`, `syslib:cairo`, `service:postgres`, `secret:STRIPE_KEY`, `hw:nvidia-gpu`.
    pub id: String,
    /// runtime | tool | system-lib | service | secret | hardware
    pub kind: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub evidence: Vec<Evidence>,
    /// present | missing | wrong-version | unsupported | unknown
    pub status: String,
    /// The version found here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub have: Option<String>,
    /// How to get it (tools::Plan values, or `{kind: "hint", label}`).
    #[serde(default)]
    pub install: Vec<Value>,
    /// System packages per manager (`apt`, `dnf`, `pacman`, `brew`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub packages: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `mise` when the version this project pins is not the one on PATH but Forge runs each service with it through
    /// mise (status stays `present`, nothing to do).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// With `via`: mise does not have that version yet, it is installed on the service's first start.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub will_install: bool,
}

pub fn req_id(kind: &str, name: &str, version: Option<&str>) -> String {
    let prefix = match kind {
        "system-lib" => "syslib",
        "hardware" => "hw",
        k => k,
    };
    match version.filter(|v| !v.is_empty() && kind != "service") {
        Some(v) => format!("{prefix}:{name}@{v}"),
        None => format!("{prefix}:{name}"),
    }
}

/// Requirements by id; a known one gains the new evidence.
#[derive(Default)]
pub struct Found(pub Vec<Requirement>);

impl Found {
    pub fn add(&mut self, kind: &str, name: &str, version: Option<&str>, file: &str, line: Option<usize>, text: &str) {
        let version = version.map(str::trim).filter(|v| !v.is_empty());
        let id = req_id(kind, name, version);
        let ev = Evidence { file: file.into(), line, text: text.chars().take(200).collect() };
        if let Some(r) = self.0.iter_mut().find(|r| r.id == id) {
            if !r.evidence.contains(&ev) {
                r.evidence.push(ev);
            }
            return;
        }
        // An unversioned need is covered by a versioned one of the same name.
        if version.is_none() && self.0.iter().any(|r| r.kind == kind && r.name == name) {
            return;
        }
        if version.is_some() {
            let plain = req_id(kind, name, None);
            if let Some(i) = self.0.iter().position(|r| r.id == plain) {
                let old = self.0.remove(i);
                self.0.push(Requirement { id, version: version.map(String::from), ..old });
                self.0.last_mut().unwrap().evidence.push(ev);
                return;
            }
        }
        self.0.push(Requirement {
            id,
            kind: kind.into(),
            name: name.into(),
            version: version.map(String::from),
            evidence: vec![ev],
            status: "missing".into(),
            have: None,
            install: vec![],
            packages: BTreeMap::new(),
            note: None,
            via: None,
            will_install: false,
        });
    }
}

fn read(p: &Path) -> Option<String> {
    let m = std::fs::metadata(p).ok()?;
    if !m.is_file() || m.len() > 1_000_000 {
        return None;
    }
    std::fs::read_to_string(p).ok()
}

fn rel(dir: &str, f: &str) -> String {
    if dir == "." || dir.is_empty() { f.to_string() } else { format!("{dir}/{f}") }
}

/// A line's 1-based number and text, for the first line containing `needle`.
fn line_of(text: &str, needle: &str) -> Option<(usize, String)> {
    text.lines().enumerate().find(|(_, l)| l.contains(needle)).map(|(i, l)| (i + 1, l.trim().to_string()))
}

fn quoted_after(line: &str, key: &str) -> Option<String> {
    let at = line.find(key)? + key.len();
    let rest = &line[at..];
    let q = rest.find(['"', '\''])?;
    let c = rest.as_bytes()[q] as char;
    let end = rest[q + 1..].find(c)?;
    Some(rest[q + 1..q + 1 + end].to_string())
}

/// mise / asdf names to Forge's.
fn runtime_name(n: &str) -> &str {
    match n {
        "nodejs" => "node",
        "golang" => "go",
        "python3" => "python",
        "ruby" | "java" | "php" | "elixir" | "erlang" | "deno" | "bun" | "dotnet" | "flutter" | "rust" | "go" | "node" | "python" => n,
        "dotnet-core" => "dotnet",
        x => x,
    }
}

fn clean_version(v: &str) -> Option<String> {
    let v = v.trim().trim_start_matches('v');
    if v.is_empty() || ["lts", "latest", "stable", "system", "*", "node", "lts/*"].contains(&v.to_lowercase().as_str()) || v.starts_with("lts/") {
        return None;
    }
    Some(v.to_string())
}

/// Reads one folder (`dir` relative to the root).
fn read_folder(root: &Path, dir: &str, f: &mut Found) {
    let d = if dir == "." { root.to_path_buf() } else { dir.split('/').fold(root.to_path_buf(), |p, c| p.join(c)) };
    let has = |n: &str| d.join(n).is_file();
    for n in [".nvmrc", ".node-version"] {
        if let Some(t) = read(&d.join(n)) {
            let v = t.lines().next().unwrap_or("").to_string();
            f.add("runtime", "node", clean_version(&v).as_deref(), &rel(dir, n), Some(1), &v);
        }
    }
    if let Some(t) = read(&d.join("package.json")) {
        let j: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
        let engine = j["engines"]["node"].as_str();
        let (line, text) = line_of(&t, "\"node\"").filter(|_| engine.is_some()).unwrap_or((1, "package.json".into()));
        f.add("runtime", "node", engine.and_then(clean_version).as_deref(), &rel(dir, "package.json"), Some(line), &text);
        if let Some(pm) = j["packageManager"].as_str() {
            let (name, ver) = pm.split_once('@').unwrap_or((pm, ""));
            let major = ver.split(['.', '+']).next().filter(|m| !m.is_empty());
            if ["pnpm", "yarn", "bun"].contains(&name) {
                let (l, tx) = line_of(&t, "packageManager").unwrap_or((1, pm.into()));
                f.add("tool", name, major, &rel(dir, "package.json"), Some(l), &tx);
            }
        }
    }
    for (lock, tool) in [("pnpm-lock.yaml", "pnpm"), ("yarn.lock", "yarn"), ("bun.lockb", "bun"), ("bun.lock", "bun"), ("uv.lock", "uv"), ("poetry.lock", "poetry")] {
        if has(lock) {
            f.add("tool", tool, None, &rel(dir, lock), None, lock);
        }
    }
    if let Some(t) = read(&d.join(".python-version")) {
        let v = t.lines().next().unwrap_or("").to_string();
        f.add("runtime", "python", clean_version(&v).as_deref(), &rel(dir, ".python-version"), Some(1), &v);
    }
    if let Some(t) = read(&d.join("pyproject.toml")) {
        let rp = line_of(&t, "requires-python");
        let v = rp.as_ref().and_then(|(_, l)| quoted_after(l, "requires-python"));
        let (l, tx) = rp.unwrap_or((1, "pyproject.toml".into()));
        f.add("runtime", "python", v.as_deref(), &rel(dir, "pyproject.toml"), Some(l), &tx);
        if t.contains("[tool.uv]") {
            f.add("tool", "uv", None, &rel(dir, "pyproject.toml"), line_of(&t, "[tool.uv]").map(|x| x.0), "[tool.uv]");
        }
        if t.contains("[tool.poetry]") && !has("uv.lock") {
            f.add("tool", "poetry", None, &rel(dir, "pyproject.toml"), line_of(&t, "[tool.poetry]").map(|x| x.0), "[tool.poetry]");
        }
    }
    for n in ["requirements.txt", "Pipfile", "setup.py", "manage.py"] {
        if has(n) {
            f.add("runtime", "python", None, &rel(dir, n), None, n);
        }
    }
    if let Some(t) = read(&d.join("go.mod")) {
        let gl = t.lines().enumerate().find(|(_, l)| l.starts_with("go "));
        let v = gl.map(|(_, l)| format!(">={}", l[3..].trim().split('.').take(2).collect::<Vec<_>>().join(".")));
        f.add("runtime", "go", v.as_deref(), &rel(dir, "go.mod"), gl.map(|x| x.0 + 1), gl.map(|x| x.1).unwrap_or("go.mod"));
    }
    if has("Cargo.toml") {
        f.add("runtime", "rust", None, &rel(dir, "Cargo.toml"), None, "Cargo.toml");
    }
    for n in ["rust-toolchain.toml", "rust-toolchain"] {
        if let Some(t) = read(&d.join(n)) {
            let v = if n.ends_with(".toml") { line_of(&t, "channel").and_then(|(_, l)| quoted_after(&l, "channel")) } else { t.lines().next().map(String::from) };
            let v = v.and_then(|v| clean_version(&v)).filter(|v| v.starts_with(|c: char| c.is_ascii_digit()));
            f.add("runtime", "rust", v.as_deref(), &rel(dir, n), Some(1), "toolchain");
        }
    }
    if let Some(t) = read(&d.join(".ruby-version")) {
        let v = t.lines().next().unwrap_or("").trim_start_matches("ruby-").to_string();
        f.add("runtime", "ruby", clean_version(&v).as_deref(), &rel(dir, ".ruby-version"), Some(1), &v);
    }
    if let Some(t) = read(&d.join("Gemfile")) {
        let rl = t.lines().enumerate().find(|(_, l)| l.trim_start().starts_with("ruby "));
        let v = rl.and_then(|(_, l)| quoted_after(l, "ruby"));
        f.add("runtime", "ruby", v.as_deref(), &rel(dir, "Gemfile"), rl.map(|x| x.0 + 1), rl.map(|x| x.1.trim()).unwrap_or("Gemfile"));
    }
    if let Some(t) = read(&d.join("composer.json")) {
        let j: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
        let v = j["require"]["php"].as_str().map(String::from);
        f.add("runtime", "php", v.as_deref(), &rel(dir, "composer.json"), line_of(&t, "\"php\"").map(|x| x.0), "composer.json");
        f.add("tool", "composer", None, &rel(dir, "composer.json"), None, "composer.json");
    }
    if has("mix.exs") {
        f.add("runtime", "elixir", None, &rel(dir, "mix.exs"), None, "mix.exs");
        f.add("runtime", "erlang", None, &rel(dir, "mix.exs"), None, "mix.exs");
    }
    if has("pom.xml") {
        f.add("runtime", "java", None, &rel(dir, "pom.xml"), None, "pom.xml");
        if !has("mvnw") {
            f.add("tool", "maven", None, &rel(dir, "pom.xml"), None, "pom.xml (no mvnw)");
        }
    }
    for n in ["build.gradle", "build.gradle.kts"] {
        if has(n) {
            f.add("runtime", "java", None, &rel(dir, n), None, n);
        }
    }
    if let Some(t) = read(&d.join("global.json")) {
        let j: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
        let v = j["sdk"]["version"].as_str().map(|v| v.split('.').next().unwrap_or(v).to_string());
        f.add("runtime", "dotnet", v.as_deref(), &rel(dir, "global.json"), line_of(&t, "\"version\"").map(|x| x.0), "global.json");
    }
    if let Ok(rd) = std::fs::read_dir(&d) {
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if n.ends_with(".csproj") || n.ends_with(".fsproj") {
                f.add("runtime", "dotnet", None, &rel(dir, &n), None, &n);
            }
        }
    }
    for n in ["deno.json", "deno.jsonc"] {
        if has(n) {
            f.add("runtime", "deno", None, &rel(dir, n), None, n);
        }
    }
    if let Some(t) = read(&d.join("pubspec.yaml")) {
        let flutter = t.contains("flutter:");
        f.add("runtime", if flutter { "flutter" } else { "dart" }, None, &rel(dir, "pubspec.yaml"), None, "pubspec.yaml");
    }
    if let Some(t) = read(&d.join(".tool-versions")) {
        for (i, l) in t.lines().enumerate() {
            let mut w = l.split_whitespace();
            if let (Some(n), Some(v)) = (w.next(), w.next())
                && !n.starts_with('#')
            {
                f.add("runtime", runtime_name(n), clean_version(v).as_deref(), &rel(dir, ".tool-versions"), Some(i + 1), l.trim());
            }
        }
    }
    for n in ["mise.toml", ".mise.toml"] {
        if let Some(t) = read(&d.join(n)) {
            let mut in_tools = false;
            for (i, l) in t.lines().enumerate() {
                let l = l.trim();
                if l.starts_with('[') {
                    in_tools = l == "[tools]";
                    continue;
                }
                if in_tools && let Some((k, v)) = l.split_once('=') {
                    let k = k.trim().trim_matches('"');
                    let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
                    if !k.contains(':') && !k.is_empty() {
                        f.add("runtime", runtime_name(k), clean_version(v).as_deref(), &rel(dir, n), Some(i + 1), l);
                    }
                }
            }
        }
    }
}

/// The env template files (`.env.example`...) at the root: names that look like secrets only the user has.
fn secret_names(root: &Path, f: &mut Found) {
    for n in [".env.example", ".env.sample", ".env.template", ".env.dist"] {
        let Some(t) = read(&root.join(n)) else { continue };
        for (i, l) in t.lines().enumerate() {
            let l = l.trim().trim_start_matches("export ");
            let Some((name, _)) = l.split_once('=') else { continue };
            let name = name.trim();
            if crate::vault::valid_name(name) && looks_secret(name) {
                f.add("secret", name, None, n, Some(i + 1), name);
            }
        }
    }
}

pub fn looks_secret(name: &str) -> bool {
    let u = name.to_uppercase();
    database_for(&u).is_none() && ["KEY", "SECRET", "TOKEN", "PASSWORD", "PASSWD", "PRIVATE", "CREDENTIAL", "DSN"].iter().any(|w| u.contains(w))
}

/// The catalog service a setting is the address of, when its name says so (Make it work provisions it).
pub fn database_for(name: &str) -> Option<&'static str> {
    let n = name.to_uppercase();
    let urlish = ["_URL", "_URI", "_DSN", "_BROKERS", "_ADDR"].iter().any(|s| n.ends_with(s));
    if !urlish {
        return None;
    }
    Some(if n.contains("MONGO") {
        "mongo"
    } else if n.contains("REDIS") || n.contains("VALKEY") || n == "CACHE_URL" {
        "valkey"
    } else if n.contains("MYSQL") || n.contains("MARIADB") {
        "mysql"
    } else if n.contains("KAFKA") {
        "kafka"
    } else if n.contains("AMQP") || n.contains("RABBIT") {
        "rabbitmq"
    } else if n.contains("NATS") {
        "nats"
    } else if n.contains("MEILI") {
        "meilisearch"
    } else if n.contains("CLICKHOUSE") {
        "clickhouse"
    } else if n.contains("SMTP") {
        "mailpit"
    } else if n == "DATABASE_URL" || n.contains("POSTGRES") || ["PG_URL", "PG_URI", "PG_DSN", "DB_URL", "DB_URI", "DB_DSN", "DATABASE_URI", "DATABASE_DSN"].contains(&n.as_str()) {
        "postgres"
    } else {
        return None;
    })
}

/// What a folder needs, from its files alone (no probing).
pub fn derive(root: &Path) -> Found {
    let sc = crate::scout::scout(root);
    let mut f = Found::default();
    let mut dirs: BTreeSet<String> = BTreeSet::from([".".to_string()]);
    dirs.extend(sc.services.iter().map(|s| s.cwd.clone()).filter(|c| !c.contains("..")));
    for d in &dirs {
        read_folder(root, d, &mut f);
    }
    for r in &sc.resources {
        if let Some(k) = crate::containers::kind(r) {
            f.add("service", k.kind, None, "repo", None, &format!("the code uses {r}"));
        }
    }
    secret_names(root, &mut f);
    f
}

/// Adds Docker when any service is needed (databases run in containers).
pub fn add_docker(f: &mut Found) {
    let kinds: Vec<String> = f.0.iter().filter(|r| r.kind == "service").map(|r| r.name.clone()).collect();
    if !kinds.is_empty() {
        f.add("tool", "docker", None, "Forge", None, &format!("{} run in containers", kinds.join(", ")));
    }
}

// versions -------------------------------------------------------------------------------------------------------------

fn nums(v: &str) -> Vec<u64> {
    v.trim().trim_start_matches(['v', '=']).split(['.', '-', '+']).map_while(|p| p.parse::<u64>().ok()).collect()
}

fn cmp(a: &[u64], b: &[u64]) -> std::cmp::Ordering {
    let n = a.len().max(b.len());
    (0..n).map(|i| a.get(i).unwrap_or(&0).cmp(b.get(i).unwrap_or(&0))).find(|o| o.is_ne()).unwrap_or(std::cmp::Ordering::Equal)
}

/// Does version `have` satisfy `spec` (`>=20`, `^3.1`, `~3.12`, `3.12`, `>=3.10,<4`, `18 || 20`, `lts`)?
pub fn satisfies(spec: Option<&str>, have: &str) -> bool {
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else { return true };
    let h = nums(have);
    if h.is_empty() {
        return true; // it runs, but says no version: give it the benefit of the doubt
    }
    spec.split("||").any(|alt| {
        let toks: Vec<String> = alt.split([',', ' ']).filter(|t| !t.is_empty()).map(String::from).collect();
        let mut i = 0;
        let mut ok = true;
        while i < toks.len() {
            let mut t = toks[i].clone();
            // `>= 20`: the operator alone, the version next
            if t.chars().all(|c| "<>=^~!".contains(c)) && i + 1 < toks.len() {
                t.push_str(&toks[i + 1]);
                i += 1;
            }
            i += 1;
            let lower = t.to_lowercase();
            if ["*", "x", "lts", "latest", "stable", "system"].contains(&lower.as_str()) || lower.starts_with("lts/") {
                continue;
            }
            let (op, v) = ["~=", ">=", "<=", "==", "!=", ">", "<", "^", "~", "="].iter().find_map(|op| t.strip_prefix(op).map(|v| (*op, v))).unwrap_or(("", t.as_str()));
            let v = v.trim_end_matches(".x").trim_end_matches(".*");
            let w = nums(v);
            if w.is_empty() {
                continue;
            }
            use std::cmp::Ordering::*;
            let c = cmp(&h, &w);
            let prefix = |n: usize| h.iter().take(n).eq(w.iter().take(n)) && h.len() >= n.min(w.len());
            ok &= match op {
                ">=" => c != Less,
                ">" => c == Greater,
                "<=" => c != Greater,
                "<" => c == Less,
                "!=" => c != Equal,
                "^" => h.first() == w.first() && c != Less,
                "~" => prefix(w.len().min(2)) && c != Less,
                "~=" => prefix(w.len().saturating_sub(1).max(1)) && c != Less,
                _ => prefix(w.len()),
            };
        }
        ok
    })
}

/// mise spec for a project's version: exact or major versions only (`node@20`); ranges use the tool's default.
pub fn mise_spec(name: &str, version: Option<&str>) -> Option<String> {
    let t = tools::get(name);
    let base = t.and_then(|t| t.mise).map(|m| m.split('@').next().unwrap_or(m).to_string()).unwrap_or_else(|| name.to_string());
    let v = version?.trim().trim_start_matches(['v', '=', '^', '~']);
    (!v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.')).then(|| format!("{base}@{v}"))
}

// probing --------------------------------------------------------------------------------------------------------------

/// The version of a runtime or tool on this computer (None: not here; Some(""): here, version unknown).
fn version_here(name: &str) -> Option<String> {
    let (bins, args): (Vec<&str>, Vec<&str>) = match tools::get(name) {
        Some(t) => (t.bins.to_vec(), t.version_args.to_vec()),
        None => (vec![name], vec!["--version"]),
    };
    let path = bins.iter().find_map(|b| tools::find(b))?;
    let mut c = Command::new(path);
    c.args(&args);
    let out = crate::supervisor::run_capture(&mut c, Duration::from_secs(10)).map(|x| x.1).unwrap_or_default();
    Some(tools::parse_version(&out).unwrap_or_default())
}

/// Which of these system packages are installed (the package manager's own database, one call).
pub fn installed_packages(names: &[String]) -> Option<BTreeSet<String>> {
    if names.is_empty() {
        return Some(BTreeSet::new());
    }
    let run = |prog: &str, args: Vec<String>| -> String {
        let Some(p) = crate::platform::which(prog) else { return String::new() };
        crate::supervisor::run_capture(Command::new(p).args(args), Duration::from_secs(20)).map(|x| x.1).unwrap_or_default()
    };
    let mut have = BTreeSet::new();
    match (tools::os(), tools::package_manager()) {
        (Os::Linux, Some(Pm::Apt)) => {
            let mut a = vec!["-W".to_string(), "-f=${Package}\t${Status}\n".to_string()];
            a.extend(names.iter().cloned());
            for l in run("dpkg-query", a).lines() {
                if let Some((n, st)) = l.split_once('\t')
                    && st.contains("install ok installed")
                {
                    have.insert(n.split(':').next().unwrap_or(n).to_string());
                }
            }
        }
        (Os::Linux, Some(Pm::Dnf | Pm::Zypper)) => {
            let mut a = vec!["-q".to_string(), "--qf".to_string(), "%{NAME}\n".to_string()];
            a.extend(names.iter().cloned());
            have.extend(run("rpm", a).lines().map(str::trim).filter(|l| names.iter().any(|n| n == l)).map(String::from));
        }
        (Os::Linux, Some(Pm::Pacman)) => {
            let mut a = vec!["-Q".to_string()];
            a.extend(names.iter().cloned());
            have.extend(run("pacman", a).lines().filter_map(|l| l.split_whitespace().next()).map(String::from));
        }
        (Os::Linux, Some(Pm::Apk)) => {
            for n in names {
                if crate::platform::which("apk").and_then(|p| crate::supervisor::run_capture(Command::new(p).args(["info", "-e", n]), Duration::from_secs(10)).ok()).is_some_and(|x| x.0 == 0) {
                    have.insert(n.clone());
                }
            }
        }
        (Os::Macos, _) => {
            let mut a = vec!["list".to_string(), "--versions".to_string()];
            a.extend(names.iter().cloned());
            have.extend(run("brew", a).lines().filter_map(|l| l.split_whitespace().next()).map(String::from));
        }
        _ => return None, // Windows: no system package database to ask
    }
    Some(have)
}

fn pm_key() -> Option<&'static str> {
    match (tools::os(), tools::package_manager()) {
        (Os::Macos, _) => Some("brew"),
        (Os::Linux, Some(Pm::Apt)) => Some("apt"),
        (Os::Linux, Some(Pm::Dnf | Pm::Zypper)) => Some("dnf"),
        (Os::Linux, Some(Pm::Pacman)) => Some("pacman"),
        _ => None,
    }
}

/// The package names of a system-lib requirement on this computer.
pub fn package_names(r: &Requirement) -> Vec<String> {
    let s = pm_key().and_then(|k| r.packages.get(k)).or(r.packages.get("apt")).cloned().unwrap_or(r.name.clone());
    s.split_whitespace().filter(|x| x.chars().all(|c| c.is_ascii_alphanumeric() || ".+_-:@".contains(c))).map(String::from).collect()
}

pub struct Ctx {
    pub project: Option<String>,
    /// Env names that have a value (the vault, plus the repo's own .env files before import). Names only.
    pub env_with_values: BTreeSet<String>,
}

/// Tool versions probed once per batch (importing 14 projects asks Node for its version once, not 14 times).
#[derive(Default, Clone)]
pub struct ProbeCache(std::sync::Arc<std::sync::Mutex<HashMap<String, Option<String>>>>);

impl ProbeCache {
    /// The versions of `names` here, probing (in parallel) only the ones this cache hasn't seen.
    pub fn versions(&self, names: &[String]) -> HashMap<String, Option<String>> {
        let todo: Vec<String> = {
            let g = self.0.lock().unwrap();
            names.iter().filter(|n| !g.contains_key(*n)).cloned().collect::<BTreeSet<_>>().into_iter().collect()
        };
        let handles: Vec<_> = todo.into_iter().map(|n| std::thread::spawn(move || (n.clone(), version_here(&n)))).collect();
        let found: Vec<(String, Option<String>)> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
        let mut g = self.0.lock().unwrap();
        g.extend(found);
        names.iter().map(|n| (n.clone(), g.get(n).cloned().flatten())).collect()
    }
}

/// Settles each requirement's status on this computer.
pub fn probe(reqs: Vec<Requirement>, ctx: &Ctx) -> Vec<Requirement> {
    probe_with(reqs, ctx, &ProbeCache::default())
}

/// `probe` with a shared tool-version cache.
pub fn probe_with(reqs: Vec<Requirement>, ctx: &Ctx, cache: &ProbeCache) -> Vec<Requirement> {
    let names: Vec<String> = reqs.iter().filter(|r| r.kind == "runtime" || r.kind == "tool").map(|r| r.name.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    let versions: HashMap<String, Option<String>> = cache.versions(&names);
    let libs: Vec<String> = reqs.iter().filter(|r| r.kind == "system-lib").flat_map(package_names).collect();
    let pkgs = installed_packages(&libs);
    let docker = crate::containers::engine().is_some();
    let gpu = reqs.iter().any(|r| r.id == "hw:nvidia-gpu")
        && crate::platform::which("nvidia-smi").and_then(|p| crate::supervisor::run_capture(Command::new(p).arg("-L"), Duration::from_secs(10)).ok()).is_some_and(|(c, o)| c == 0 && o.contains("GPU "));
    let mise = tools::find("mise").map(crate::runtimes::RealMise);
    reqs.into_iter()
        .map(|mut r| {
            r.install.clear();
            r.have = None;
            r.via = None;
            r.will_install = false;
            match r.kind.as_str() {
                "runtime" | "tool" => {
                    let have = versions.get(&r.name).cloned().flatten();
                    settle_runtime(&mut r, have, mise.as_ref().map(|m| m as &dyn crate::runtimes::Mise));
                }
                "system-lib" => {
                    let names = package_names(&r);
                    r.status = match &pkgs {
                        None => "unknown",
                        Some(p) if names.iter().all(|n| p.contains(n)) => "present",
                        Some(_) => "missing",
                    }
                    .into();
                    if r.status == "unknown" {
                        r.note = Some("Forge can't read installed system packages on this OS: check it yourself".into());
                    } else if r.status == "missing" {
                        r.install = syslib_install(&names);
                    }
                }
                "service" => {
                    r.status = if docker { "present" } else { "missing" }.into();
                    if !docker {
                        r.install = install_options("docker", None);
                    }
                }
                "secret" => {
                    r.status = if ctx.env_with_values.contains(&r.name) { "present" } else { "missing" }.into();
                    if r.status == "missing" {
                        let where_ = ctx.project.as_ref().map(|p| format!("Forge > {p} > Keys and settings > {}", r.name)).unwrap_or_else(|| "the project's Keys and settings after import".into());
                        r.install = vec![json!({"kind": "hint", "label": format!("Give Forge {} (you type the value): {where_}", r.name)})];
                    }
                }
                "hardware" => {
                    let (status, note) = hardware(&r, gpu);
                    r.status = status.into();
                    r.note = note;
                }
                _ => r.status = "present".into(),
            }
            r
        })
        .collect()
}

/// A runtime or tool's status from the version found here. A pin mise can provide per service is not a blocker:
/// status `present`, `via: mise`, `will_install` while mise lacks that version.
fn settle_runtime(r: &mut Requirement, have: Option<String>, mise: Option<&dyn crate::runtimes::Mise>) {
    r.status = match &have {
        None => "missing",
        Some(v) if satisfies(r.version.as_deref(), v) => "present",
        Some(_) => "wrong-version",
    }
    .into();
    r.have = have.filter(|v| !v.is_empty());
    if r.status != "present"
        && r.kind == "runtime"
        && let Some(spec) = per_service_spec(&r.name, r.version.as_deref())
        && let Some(m) = mise
    {
        let installed = m.bin_paths(&spec).map(|d| !d.is_empty()).unwrap_or(false);
        r.status = "present".into();
        r.via = Some("mise".into());
        r.will_install = !installed;
        r.note = Some(if installed {
            format!("provided by mise at start: the services that pin {} run with it, nothing else changes", r.version.as_deref().unwrap_or(""))
        } else {
            format!("provided by mise at start: {spec} will be installed on the first start of a service that pins it")
        });
    }
    if r.status != "present" {
        r.install = install_options(&r.name, r.version.as_deref());
    }
}

fn hardware(r: &Requirement, gpu: bool) -> (&'static str, Option<String>) {
    let want = r.version.as_deref().unwrap_or("");
    match r.name.as_str() {
        "nvidia-gpu" => if gpu { ("present", None) } else { ("unsupported", Some("No NVIDIA GPU here (nvidia-smi finds none): run it on a machine with one, or use the CPU build.".into())) },
        "min-cpus" => {
            let have = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
            let n: usize = want.parse().unwrap_or(0);
            if have >= n { ("present", None) } else { ("unsupported", Some(format!("{have} CPUs here, it wants {n}"))) }
        }
        "arch" => {
            let norm = |a: &str| match a.to_lowercase().as_str() {
                "amd64" | "x86_64" | "x64" => "x86_64".to_string(),
                "arm64" | "aarch64" => "aarch64".to_string(),
                x => x.to_string(),
            };
            if want.is_empty() || norm(want) == norm(std::env::consts::ARCH) { ("present", None) } else { ("unsupported", Some(format!("this computer is {}, it wants {want}", std::env::consts::ARCH))) }
        }
        "os" => {
            if want.is_empty() || want.eq_ignore_ascii_case(crate::platform::OS) || (want == "darwin" && crate::platform::OS == "macos") { ("present", None) } else { ("unsupported", Some(format!("it needs {want}, this is {}", crate::platform::OS))) }
        }
        _ => ("unknown", Some("Forge can't measure this here: check it yourself".into())),
    }
}

/// `node@24.11.0` when mise can run that pin per service (an exact version or a major / minor prefix of a runtime
/// Forge starts services with); None for ranges and everything else.
pub fn per_service_spec(name: &str, version: Option<&str>) -> Option<String> {
    if !crate::runtimes::provisionable(name) {
        return None;
    }
    let v = crate::runtimes::mise_version(name, version?)?;
    Some(format!("{name}@{v}"))
}

/// Install steps for mise itself, worded for a per-service version.
fn mise_first(name: &str, version: &str) -> Vec<Value> {
    let Some(t) = tools::get("mise") else { return vec![] };
    tools::plans_here(t, None)
        .into_iter()
        .map(|p| {
            let label = format!("Install mise first ({}): then each service runs with its own {name} {version}", p.label());
            json!(match p {
                tools::Plan::Run { argv, .. } => tools::Plan::Run { label, argv },
                tools::Plan::Terminal { line, sudo, .. } => tools::Plan::Terminal { label, line, sudo },
                tools::Plan::Link { url, .. } => tools::Plan::Link { label, url },
            })
        })
        .collect()
}

pub fn install_options(name: &str, version: Option<&str>) -> Vec<Value> {
    let spec = mise_spec(name, version);
    // mise missing and the pin is one it could run per service: install mise first, the global install after.
    let first = match (per_service_spec(name, version), tools::find("mise")) {
        (Some(_), None) => mise_first(name, version.unwrap_or("")),
        _ => vec![],
    };
    let rest: Vec<Value> = match tools::get(name) {
        Some(t) => tools::plans_here(t, spec.as_deref()).into_iter().map(|p| json!(p)).collect(),
        None => match (spec, tools::find("mise")) {
            (s, Some(_)) => {
                let s = s.unwrap_or_else(|| format!("{name}@latest"));
                vec![json!(tools::Plan::Run { label: format!("mise ({s}, no admin)"), argv: tools::mise_argv(&s) })]
            }
            _ => vec![json!({"kind": "hint", "label": format!("Install {name} (mise can: Setup > mise first)")})],
        },
    };
    first.into_iter().chain(rest).collect()
}

fn syslib_install(names: &[String]) -> Vec<Value> {
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    match (tools::os(), tools::package_manager()) {
        (Os::Macos, _) => vec![json!(tools::Plan::Run { label: "Homebrew".into(), argv: [vec!["brew".to_string(), "install".into()], names.to_vec()].concat() })],
        (Os::Linux, Some(pm)) => tools::combined_line(pm, &refs).map(|line| vec![json!(tools::Plan::Terminal { label: format!("{} (asks for your password)", pm.name()), line, sudo: true })]).unwrap_or_default(),
        _ => vec![],
    }
}

pub fn blocking(r: &Requirement) -> bool {
    matches!(r.status.as_str(), "missing" | "wrong-version" | "unsupported")
}

/// One terminal line per package manager for every missing system package.
pub fn commands(reqs: &[Requirement]) -> Vec<Value> {
    let names: Vec<String> = reqs.iter().filter(|r| r.kind == "system-lib" && r.status == "missing").flat_map(package_names).collect();
    if names.is_empty() {
        return vec![];
    }
    syslib_install(&names).into_iter().map(|p| json!({"manager": pm_key(), "command": p["line"].as_str().map(String::from).unwrap_or_else(|| p["argv"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default())})).collect()
}

/// `project`: whose agent jobs to attach (requirement jobs are keyed `<projectId>/<requirementId>`).
pub fn result(reqs: Vec<Requirement>, checked_at: i64, project: Option<&str>) -> Value {
    let blockers = reqs.iter().filter(|r| blocking(r)).count();
    let hard = reqs.iter().filter(|r| blocking(r) && r.kind != "secret").count();
    let list: Vec<Value> = reqs
        .iter()
        .map(|r| {
            let mut v = json!(r);
            if let Some(j) = project.and_then(|p| super::agent::job(&super::agent::req_key(p, &r.id))) {
                v["agent"] = json!(j);
            }
            v
        })
        .collect();
    json!({"requirements": list, "commands": commands(&reqs), "blockers": blockers, "hardBlockers": hard, "ready": blockers == 0, "checkedAt": checked_at})
}

// projects and folders --------------------------------------------------------------------------------------------------

/// Env names with a non-empty value in the folder's own .env files (values dropped as they're read).
pub(crate) fn repo_env_values(root: &Path) -> BTreeSet<String> {
    crate::mcp::env_files(root)
        .into_iter()
        .flat_map(|(f, _)| crate::vault::parse_dotenv(&std::fs::read_to_string(root.join(&f)).unwrap_or_default()).into_iter().filter(|(_, v)| !v.trim().is_empty()).map(|(k, _)| k))
        .collect()
}

/// A folder Forge may read for a preview: inside one of the project folders.
pub fn readable(e: &Engine, path: &str) -> Result<PathBuf, String> {
    let p = crate::platform::native_path(path).canonicalize().map_err(|x| format!("{path}: {x}"))?;
    let ok = e.all_roots().into_iter().filter_map(|(_, r)| r.canonicalize().ok()).any(|r| p.starts_with(&r));
    if !ok || !p.is_dir() {
        return Err("Forge checks folders under your project folders only".into());
    }
    Ok(p)
}

/// Preview for a folder (before import): nothing stored.
pub fn check_folder(e: &Engine, path: &str) -> Result<Value, String> {
    let root = readable(e, path)?;
    let mut f = derive(&root);
    add_docker(&mut f);
    let ctx = Ctx { project: None, env_with_values: repo_env_values(&root) };
    Ok(result(probe(f.0, &ctx), crate::store::now(), None))
}

/// Everything a project needs (its files, its connections, the applied manifest), probed.
pub fn check_project(e: &Engine, id: &str) -> Result<(String, Vec<Requirement>), String> {
    check_project_with(e, id, &ProbeCache::default())
}

/// The names a project's connections give it: each URL name and its derived parts.
fn connected_names(edges: &[crate::store::Edge]) -> BTreeSet<String> {
    edges.iter().flat_map(|x| std::iter::once(x.env_name.clone()).chain(x.derive.keys().cloned())).collect()
}

/// `check_project` with a shared tool-version cache (a batch of imports).
pub fn check_project_with(e: &Engine, id: &str, cache: &ProbeCache) -> Result<(String, Vec<Requirement>), String> {
    let p = e.project(id)?;
    let root = PathBuf::from(&p.path);
    let mut f = derive(&root);
    let res = e.store.resources(None);
    let sids: Vec<String> = e.store.services(Some(&p.id)).into_iter().map(|s| s.id).collect();
    for ed in e.store.edges(Some(&p.id)).into_iter().filter(|x| sids.contains(&x.service_id)) {
        if let Some(r) = res.iter().find(|r| r.id == ed.resource_id) {
            f.add("service", &r.kind, None, "Forge", None, &format!("{} is connected as {}", r.kind, ed.env_name));
        }
    }
    if let Some(m) = super::manifest::applied(e, &p.id) {
        super::manifest::needs(&m, &mut f);
    }
    add_docker(&mut f);
    let mut env: BTreeSet<String> = repo_env_values(&root);
    // A connection's URL name and the names Forge computes from it at start (DB_HOST, DB_PASSWORD…) have values even
    // though the vault never holds them (Phase 4: DB_PASSWORD read "missing" while Postgres was set up).
    env.extend(connected_names(&e.store.edges(Some(&p.id))));
    for envn in e.vault.envs(&format!("project:{}", p.id)).into_iter().chain(["dev".to_string()]) {
        env.extend(e.vault.names(&format!("project:{}", p.id), &envn).unwrap_or_default().into_iter().map(|n| n.name));
    }
    if let Some(g) = &crate::ext::envplus::family::key_group(e, &p) {
        env.extend(e.vault.names(&format!("group:{g}"), "dev").unwrap_or_default().into_iter().map(|n| n.name));
    }
    let ctx = Ctx { project: Some(p.id.clone()), env_with_values: env };
    Ok((p.id, probe_with(f.0, &ctx, cache)))
}

pub fn save(e: &Engine, project: &str, reqs: &[Requirement], at: i64) -> Result<(), String> {
    let text = serde_json::to_string(reqs).map_err(|x| x.to_string())?;
    e.store.with(|c| {
        c.execute(
            "INSERT INTO project_requirements(project_id, requirements, checked_at) VALUES(?,?,?) ON CONFLICT(project_id) DO UPDATE SET requirements=excluded.requirements, checked_at=excluded.checked_at",
            rusqlite::params![project, text, at],
        )
    })?;
    Ok(())
}

/// Every project's tools still missing from its last check (one query): requirement ids, no secrets or hardware.
pub fn all_blockers(e: &Engine) -> std::collections::HashMap<String, Vec<String>> {
    let rows: Vec<(String, String)> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT project_id, requirements FROM project_requirements")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()
        })
        .unwrap_or_default();
    rows.into_iter()
        .filter_map(|(p, t)| {
            let reqs: Vec<Requirement> = serde_json::from_str(&t).ok()?;
            let ids: Vec<String> = reqs.into_iter().filter(|r| blocking(r) && !matches!(r.kind.as_str(), "secret" | "hardware")).map(|r| r.id).collect();
            (!ids.is_empty()).then_some((p, ids))
        })
        .collect()
}

pub fn cached(e: &Engine, project: &str) -> Option<(Vec<Requirement>, i64)> {
    use rusqlite::OptionalExtension;
    let row: Option<(String, i64)> = e.store.with(|c| c.query_row("SELECT requirements, checked_at FROM project_requirements WHERE project_id=?", [project], |r| Ok((r.get(0)?, r.get(1)?))).optional()).ok().flatten();
    row.and_then(|(t, at)| serde_json::from_str(&t).ok().map(|v| (v, at)))
}

/// The last check, or a fresh one (stored) when asked or never checked.
pub fn for_project(e: &Engine, id: &str, fresh: bool) -> Result<Value, String> {
    let pid = e.project(id)?.id;
    if !fresh && let Some((reqs, at)) = cached(e, &pid) {
        return Ok(result(reqs, at, Some(&pid)));
    }
    let (pid, reqs) = check_project(e, &pid)?;
    let at = crate::store::now();
    save(e, &pid, &reqs, at)?;
    Ok(result(reqs, at, Some(&pid)))
}

/// Installs what Forge can for these requirement ids: runtimes and tools as Setup installs, system packages as one
/// terminal line, Docker for services; secrets say where to type them.
pub fn install(e: &Engine, ids: &[String]) -> Result<Value, String> {
    let mut results = vec![];
    let mut libs: Vec<String> = vec![];
    for id in ids {
        let Some((prefix, rest)) = id.split_once(':') else {
            results.push(json!({"id": id, "error": "Forge doesn't know that requirement"}));
            continue;
        };
        let (name, version) = match rest.split_once('@') {
            Some((n, v)) => (n, Some(v)),
            None => (rest, None),
        };
        match prefix {
            "runtime" | "tool" => {
                let spec = mise_spec(name, version);
                let r = match tools::get(name) {
                    Some(t) => tools::install(e, t.id, 0, spec.as_deref()),
                    None if tools::find("mise").is_some() => {
                        let s = spec.unwrap_or_else(|| format!("{name}@latest"));
                        tools::start_plan(e, name, name, tools::Plan::Run { label: format!("mise ({s})"), argv: tools::mise_argv(&s) })
                    }
                    None => Err(format!("no way to install {name} here: install mise first (Setup)")),
                };
                results.push(match r {
                    Ok(j) => json!({"id": id, "job": j}),
                    Err(x) => json!({"id": id, "error": x}),
                });
            }
            "syslib" if name.chars().all(|c| c.is_ascii_alphanumeric() || ".+_-".contains(c)) => libs.push(name.to_string()),
            "service" => results.push(match tools::install(e, "docker", 0, None) {
                Ok(j) => json!({"id": id, "job": j}),
                Err(x) => json!({"id": id, "error": x}),
            }),
            "secret" => results.push(json!({"id": id, "hint": format!("Set {name} in the project's Keys and settings (you type the value)")})),
            _ => results.push(json!({"id": id, "error": "nothing Forge can install"})),
        }
    }
    if !libs.is_empty() {
        let plan = syslib_install(&libs).into_iter().next().and_then(|v| serde_json::from_value::<tools::Plan>(v).ok());
        results.push(match plan {
            Some(p) => match tools::start_plan(e, "_packages", "system packages", p) {
                Ok(j) => json!({"id": "syslib", "job": j}),
                Err(x) => json!({"id": "syslib", "error": x}),
            },
            None => json!({"id": "syslib", "error": "install these with your system's tools: Forge has no package manager here", "packages": libs}),
        });
    }
    Ok(json!({"results": results}))
}

#[cfg(test)]
mod tests {
    #[test]
    fn derived_connection_names_count_as_set() {
        let ed = crate::store::Edge { id: "e".into(), service_id: "s".into(), resource_id: "r".into(), env_name: "DATABASE_URL".into(), secret_path: String::new(), envs: vec![], derive: [("DB_PASSWORD".to_string(), "{password}".to_string())].into(), buckets: vec![] };
        let n = connected_names(&[ed]);
        assert!(n.contains("DATABASE_URL") && n.contains("DB_PASSWORD"));
    }

    use super::*;

    #[test]
    fn version_specs() {
        assert!(satisfies(Some(">=20"), "22.11.0"));
        assert!(!satisfies(Some(">=20"), "18.19.1"));
        assert!(satisfies(Some("20"), "20.11.0"));
        assert!(!satisfies(Some("20"), "22.1.0"));
        assert!(satisfies(Some("^3.1"), "3.4.0"));
        assert!(!satisfies(Some("^3.1"), "4.0.0"));
        assert!(satisfies(Some("~3.12"), "3.12.4"));
        assert!(!satisfies(Some("~3.12"), "3.13.0"));
        assert!(satisfies(Some(">=3.10,<4"), "3.12.1"));
        assert!(!satisfies(Some(">=3.10,<4"), "4.0"));
        assert!(satisfies(Some(">= 1.22"), "1.23.2"));
        assert!(satisfies(Some("18 || 20"), "20.1.0"));
        assert!(satisfies(Some("lts"), "1.0"));
        assert!(satisfies(Some("3.12.x"), "3.12.9"));
        assert!(satisfies(Some("~=3.10"), "3.12.0") && !satisfies(Some("~=3.10"), "4.0"));
        assert!(satisfies(None, "1"));
        assert!(satisfies(Some(">=20"), ""));
        assert_eq!(mise_spec("node", Some("20")).as_deref(), Some("node@20"));
        assert_eq!(mise_spec("node", Some(">=20")), None);
        assert_eq!(mise_spec("java", Some("21")).as_deref(), Some("java@21"));
        assert_eq!(mise_spec("ruby", Some("3.3.0")).as_deref(), Some("ruby@3.3.0"));
    }

    #[test]
    fn reads_requirements_from_files() {
        let tmp = std::env::temp_dir().join(format!("forge-pre-{}", crate::vault::random_hex(4)));
        let api = tmp.join("api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(tmp.join(".nvmrc"), "v20.11.0\n").unwrap();
        std::fs::write(tmp.join("package.json"), r#"{"name":"x","engines":{"node":">=20"},"packageManager":"pnpm@9.1.0","scripts":{"dev":"vite"}}"#).unwrap();
        std::fs::write(tmp.join("pnpm-lock.yaml"), "").unwrap();
        std::fs::write(tmp.join(".tool-versions"), "golang 1.22.1\n# c\n").unwrap();
        std::fs::write(tmp.join(".env.example"), "DATABASE_URL=\nSTRIPE_SECRET_KEY=\nPORT=3000\nOPENAI_API_KEY=x\n").unwrap();
        std::fs::write(api.join("pyproject.toml"), "[project]\nname='api'\nrequires-python = \">=3.11\"\n[tool.uv]\n").unwrap();
        std::fs::write(api.join("main.py"), "from fastapi import FastAPI\napp = FastAPI()\n").unwrap();
        let f = derive(&tmp);
        let ids: Vec<&str> = f.0.iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"runtime:node@20.11.0"), "{ids:?}");
        assert!(ids.contains(&"runtime:node@>=20"), "{ids:?}");
        assert!(ids.contains(&"tool:pnpm@9"), "{ids:?}");
        assert!(!ids.contains(&"tool:pnpm"), "versioned covers plain: {ids:?}");
        assert!(ids.contains(&"runtime:go@1.22.1"), "{ids:?}");
        assert!(ids.contains(&"secret:STRIPE_SECRET_KEY") && ids.contains(&"secret:OPENAI_API_KEY"), "{ids:?}");
        assert!(!ids.contains(&"secret:DATABASE_URL") && !ids.contains(&"secret:PORT"), "{ids:?}");
        let node = f.0.iter().find(|r| r.id == "runtime:node@20.11.0").unwrap();
        assert_eq!(node.evidence[0].file, ".nvmrc");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn runtime(name: &str, v: &str) -> Requirement {
        let mut f = Found::default();
        f.add("runtime", name, Some(v), ".nvmrc", Some(1), v);
        f.0.remove(0)
    }

    struct M(Vec<&'static str>);
    impl crate::runtimes::Mise for M {
        fn bin_paths(&self, spec: &str) -> Result<Vec<PathBuf>, String> {
            Ok(if self.0.contains(&spec) { vec![PathBuf::from("/m/bin")] } else { vec![] })
        }
        fn install(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn pins_mise_can_provide_are_not_blockers() {
        // Three pins of one tool in one project (storefront): with mise, all fine; none is a conflict.
        let mise = M(vec!["node@24.11.0"]);
        let mut all: Vec<Requirement> = ["24.11.0", "24.22.1", "22"].iter().map(|v| runtime("node", v)).collect();
        for r in &mut all {
            settle_runtime(r, Some("24.11.1".into()), Some(&mise));
        }
        assert!(all.iter().all(|r| r.status == "present" && r.via.as_deref() == Some("mise") && !blocking(r)), "{all:?}");
        assert!(!all[0].will_install && all[1].will_install, "installed vs on first start");
        assert!(all[1].note.as_deref().unwrap().contains("installed on the first start"));
        assert!(all[1].install.is_empty());
        let j = serde_json::to_value(&all[0]).unwrap();
        assert_eq!(j["via"], "mise");
        assert!(j.get("willInstall").is_none() && serde_json::to_value(&all[1]).unwrap()["willInstall"] == true);
        // the version that is here stays plain present, no mise involved
        let mut here = runtime("node", "24.11.1");
        settle_runtime(&mut here, Some("24.11.1".into()), Some(&mise));
        assert_eq!((here.status.as_str(), here.via.clone()), ("present", None));
        // a range mise cannot run per service is still wrong-version
        let mut range = runtime("node", ">=30");
        settle_runtime(&mut range, Some("24.11.1".into()), Some(&mise));
        assert_eq!(range.status, "wrong-version");
        // without mise: still a blocker, mise offered before anything global
        let mut no = runtime("node", "24.22.1");
        settle_runtime(&mut no, Some("24.11.1".into()), None);
        assert_eq!(no.status, "wrong-version");
        assert!(blocking(&no));
        if tools::find("mise").is_none() {
            assert!(no.install[0]["label"].as_str().unwrap().starts_with("Install mise first"), "{:?}", no.install);
        }
        // missing runtime with mise: provided too
        let mut gone = runtime("python", "3.12.4");
        settle_runtime(&mut gone, None, Some(&mise));
        assert_eq!((gone.status.as_str(), gone.will_install), ("present", true));
    }

    #[test]
    fn probe_statuses() {
        let mut f = Found::default();
        f.add("secret", "API_KEY", None, ".env.example", Some(1), "API_KEY");
        f.add("secret", "OTHER_TOKEN", None, ".env.example", Some(2), "OTHER_TOKEN");
        f.add("tool", "surely-not-a-real-tool-xyz", None, "x", None, "x");
        f.add("hardware", "os", Some(crate::platform::OS), "manifest", None, "os");
        f.add("hardware", "nvidia-gpu", None, "manifest", None, "cuda");
        let ctx = Ctx { project: Some("p".into()), env_with_values: BTreeSet::from(["API_KEY".to_string()]) };
        let r = probe(f.0, &ctx);
        let st = |id: &str| r.iter().find(|x| x.id == id).unwrap().status.clone();
        assert_eq!(st("secret:API_KEY"), "present");
        assert_eq!(st("secret:OTHER_TOKEN"), "missing");
        assert_eq!(st("tool:surely-not-a-real-tool-xyz"), "missing");
        assert_eq!(st(&format!("hw:os@{}", crate::platform::OS)), "present");
        let v = result(r, 1, None);
        assert!(v["blockers"].as_u64().unwrap() >= 2);
        assert_eq!(database_for("DATABASE_URL"), Some("postgres"));
        assert_eq!(database_for("REDIS_URL"), Some("valkey"));
        assert_eq!(database_for("MONGODB_URI"), Some("mongo"));
        assert_eq!(database_for("KAFKA_BROKERS"), Some("kafka"));
        assert_eq!(database_for("API_URL"), None);
        assert_eq!(database_for("REDIS_PASSWORD"), None);
    }
}
