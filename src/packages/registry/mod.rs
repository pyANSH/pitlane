//! The package registry: Forge finds packages in an index published on GitHub (default source: the `pyANSH/pitlane`
//! repo, `source::index_url`; the person adds other GitHub repos in Settings > Packages > Browse > Sources) and
//! installs them from there. Docs: docs/PACKAGES.md, "Registry".
//!
//! For now the registry is **mocked** (`source::MockGitHubSource`, the default while `FORGE_REGISTRY` is unset or
//! `mock`): its index is built from the packages compiled into this Forge, as if downloaded from GitHub, and
//! "downloading" one verifies the mock entry (SHA-256 and signature) and enables the compiled-in module.
//! `FORGE_REGISTRY=github` reads the real index (`source::GitHubSource`): a compiled-in package's bundle is downloaded
//! and verified against the release keys (`update::release_keys`, the same check as updates) before it is enabled; a
//! package that is not compiled in is refused (Phase B bundles are not supported yet).
//!
//! Who installs: the person (the window, `POST /api/packages/registry/install`), or an agent with `package_install`
//! (which asks the person, like before). `forge package install <a> <b> | --all` from a terminal asks in the window
//! too; with `--yes` typed at a terminal (stdin is a TTY) it leaves a one-use grant in the data folder
//! (`terminal-grant.json`) that only that exact request can use, so the window doesn't ask. No MCP tool or route
//! writes that file.
//!
//!   GET  /api/packages/registry[?refresh=1]   the merged index with each package's state (agents may read)
//!   POST /api/packages/registry/refresh       fetch the sources again (the person's)
//!   PUT  /api/packages/registry/sources {sources}   the GitHub repos searched, in order (the person's)
//!   POST /api/packages/registry/install {name | names | all, project?}   the person's
//!
//! MCP: `package_search {query?}` (read-only); `package_install {name | names | all}` installs registry entries.

pub mod source;
#[cfg(test)]
mod tests;

use crate::authority::ToolGate;
use crate::engine::Engine;
use crate::mcp::{arg, b, s, tool};
use crate::update::manifest as mf;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use source::{DEFAULT_REPO, GitHubSource, MockGitHubSource, RegistrySource};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tiny_http::Method;

/// The setting holding the sources (`["pyANSH/pitlane", ...]`).
pub const SETTING_SOURCES: &str = "packages.registry.sources";
/// At most this many sources.
const MAX_SOURCES: usize = 10;
/// A real index is fetched again after this long (Refresh fetches it now).
const CACHE_FOR: Duration = Duration::from_secs(600);
/// A terminal grant (`forge package install --yes`) is good this long, once.
const GRANT_FOR_MS: u64 = 120_000;
const GRANT_FILE: &str = "terminal-grant.json";

// the index -------------------------------------------------------------------------------------------------------------

/// What a package needs from this computer, shown before it is installed.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    #[serde(default)]
    pub docker: bool,
    #[serde(default)]
    pub network: bool,
    /// Vault names it reads (names only).
    #[serde(default)]
    pub vault: Vec<String>,
    #[serde(default)]
    pub git: bool,
}

impl Permissions {
    /// What a compiled-in package declares: Docker, network and git by package, vault names from its config's
    /// `Secrets` defaults.
    pub fn of(p: &dyn super::Package) -> Permissions {
        let (docker, network, git) = match p.name() {
            "git" => (false, true, true),
            "git-insights" => (false, false, true),
            "worktrees" | "checkpoints" | "pipelines" => (true, false, true),
            "security" | "team" => (false, true, true),
            "cleanup" | "databases" => (true, false, false),
            "deploy" => (true, true, true),
            "share" | "local-domains" | "phone" => (false, true, false),
            _ => (false, false, false),
        };
        let vault = p
            .config()
            .iter()
            .filter(|f| f.kind == super::Kind::Secrets)
            .filter_map(|f| super::frontmatter::parse_inline(f.default).ok())
            .flat_map(|v| v.as_array().cloned().unwrap_or_default())
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        Permissions { docker, network, vault, git }
    }

    /// "Docker, network, git, vault: A, B" (or "nothing beyond Forge").
    pub fn words(&self) -> String {
        let mut w: Vec<String> = vec![];
        if self.docker {
            w.push("Docker".into());
        }
        if self.network {
            w.push("network".into());
        }
        if self.git {
            w.push("git".into());
        }
        if !self.vault.is_empty() {
            w.push(format!("vault: {}", self.vault.join(", ")));
        }
        if w.is_empty() { "nothing beyond Forge".into() } else { w.join(", ") }
    }
}

/// One package in an index.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub title: String,
    pub summary: String,
    pub version: u32,
    #[serde(default)]
    pub needs: Vec<String>,
    pub min_forge_version: String,
    pub download_url: String,
    /// Hex SHA-256 of the bundle.
    pub sha256: String,
    /// Hex Ed25519 signature over `statement()`, by the release key.
    pub signature: String,
    #[serde(default)]
    pub permissions: Permissions,
    #[serde(default)]
    pub changelog: String,
    /// The repo it was found in (set when read, not part of the published index).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
}

impl Entry {
    /// What the signature covers: the bundle's hash and everything the person is shown before installing.
    pub fn statement(&self) -> String {
        let p = &self.permissions;
        format!(
            "forge-package v1\nname={}\nversion={}\nsha256={}\nneeds={}\nmin_forge={}\ndocker={} network={} git={}\nvault={}\n",
            self.name,
            self.version,
            self.sha256,
            self.needs.join(","),
            self.min_forge_version,
            p.docker,
            p.network,
            p.git,
            p.vault.join(",")
        )
    }
}

/// A source's index (`forge-packages.json`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Index {
    pub format: u32,
    pub packages: Vec<Entry>,
}

fn plain_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') && !n.starts_with('-')
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Reads and checks an index: format 1, plain names, hashes and signatures of the right shape, HTTPS URLs, vault
/// names only, no name twice.
pub fn parse_index(bytes: &[u8]) -> Result<Index, String> {
    let ix: Index = serde_json::from_slice(bytes).map_err(|x| format!("the package index can't be read ({x})"))?;
    if ix.format != 1 {
        return Err(format!("the package index has format {}, which this Forge doesn't read", ix.format));
    }
    for (i, p) in ix.packages.iter().enumerate() {
        let vault_ok = p.permissions.vault.iter().all(|v| !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'));
        let ok = plain_name(&p.name)
            && p.needs.iter().all(|n| plain_name(n))
            && is_hex(&p.sha256, 64)
            && is_hex(&p.signature, 128)
            && p.download_url.starts_with("https://")
            && mf::parse_version(&p.min_forge_version).is_some()
            && vault_ok
            && !ix.packages[..i].iter().any(|x| x.name == p.name);
        if !ok {
            return Err(format!("the package index has a bad entry ({})", p.name));
        }
    }
    Ok(ix)
}

// mode and sources ------------------------------------------------------------------------------------------------------

/// True while the registry is the mock: `FORGE_REGISTRY` unset, `mock`, or anything but `github`.
pub fn mocked() -> bool {
    std::env::var("FORGE_REGISTRY").map(|v| v.trim() != "github").unwrap_or(true)
}

fn source_for(repo: &str) -> Box<dyn RegistrySource> {
    if mocked() { Box::new(MockGitHubSource { repo: repo.into() }) } else { Box::new(GitHubSource { repo: repo.into() }) }
}

/// The keys an entry's signature must verify against: the release keys (as for updates), or the mock's own key.
fn trusted_keys() -> Option<Vec<u8>> {
    if mocked() { Some(source::mock_key()) } else { crate::update::release_keys() }
}

/// `owner/repo` from what the person typed (`owner/repo`, `https://github.com/owner/repo[.git]`). None: not a repo.
pub fn normalize_repo(s: &str) -> Option<String> {
    let t = s.trim().trim_end_matches('/');
    let t = t.strip_prefix("https://github.com/").or_else(|| t.strip_prefix("github.com/")).unwrap_or(t);
    let t = t.strip_suffix(".git").unwrap_or(t);
    let (owner, repo) = t.split_once('/')?;
    let part = |p: &str| !p.is_empty() && p.len() <= 100 && !p.starts_with('.') && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    (part(owner) && part(repo)).then(|| format!("{owner}/{repo}"))
}

/// The GitHub repos searched, in order (default: `pyANSH/pitlane`).
pub fn sources(e: &Engine) -> Vec<String> {
    match e.store.setting(SETTING_SOURCES).and_then(|v| v.as_array().cloned()) {
        Some(a) => a.iter().filter_map(|x| x.as_str().and_then(normalize_repo)).collect(),
        None => vec![DEFAULT_REPO.to_string()],
    }
}

/// Saves the sources (each `owner/repo` on GitHub, no repeats, at most ten).
pub fn set_sources(e: &Engine, list: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = vec![];
    for s in list {
        let r = normalize_repo(s).ok_or_else(|| format!("{s} is not a GitHub repo (owner/repo)"))?;
        if !out.iter().any(|x| x.eq_ignore_ascii_case(&r)) {
            out.push(r);
        }
    }
    if out.len() > MAX_SOURCES {
        return Err(format!("at most {MAX_SOURCES} sources"));
    }
    e.store.set_setting(SETTING_SOURCES, &json!(out)).map_err(|x| x.to_string())?;
    CACHE.lock().unwrap().remove(&e.data);
    e.bump();
    Ok(out)
}

// fetching ------------------------------------------------------------------------------------------------------------

struct Cached {
    at: Instant,
    sources: Vec<String>,
    entries: Vec<Entry>,
    errors: Vec<String>,
}

/// The last real fetch per engine (the mock is built fresh each time).
static CACHE: Mutex<BTreeMap<PathBuf, Cached>> = Mutex::new(BTreeMap::new());

/// Every source's entries, merged (a name found in an earlier source wins), and each source's error.
pub fn index(e: &Engine, refresh: bool) -> (Vec<Entry>, Vec<String>) {
    let srcs = sources(e);
    if !mocked()
        && !refresh
        && let Some(c) = CACHE.lock().unwrap().get(&e.data).filter(|c| c.at.elapsed() < CACHE_FOR && c.sources == srcs)
    {
        return (c.entries.clone(), c.errors.clone());
    }
    let (mut entries, mut errors): (Vec<Entry>, Vec<String>) = (vec![], vec![]);
    for repo in &srcs {
        let src = source_for(repo);
        match src.fetch_index() {
            Ok(ix) => {
                for mut p in ix.packages {
                    if !entries.iter().any(|x| x.name == p.name) {
                        p.source = src.repo().to_string();
                        entries.push(p);
                    }
                }
            }
            Err(x) => errors.push(format!("{repo}: {x}")),
        }
    }
    if !mocked() {
        CACHE.lock().unwrap().insert(e.data.clone(), Cached { at: Instant::now(), sources: srcs, entries: entries.clone(), errors: errors.clone() });
    }
    (entries, errors)
}

// states --------------------------------------------------------------------------------------------------------------

fn installed_version(e: &Engine, name: &str) -> Option<u32> {
    e.store.with(|c| c.query_row("SELECT version FROM packages WHERE name=?", [name], |r| r.get::<_, i64>(0))).ok().map(|v| v.max(0) as u32)
}

/// `installed`, `update` (a later version is published), `available`, or `unsupported` (not compiled into this
/// Forge: a Phase B bundle).
pub fn state_of(e: &Engine, p: &Entry) -> &'static str {
    match (super::get(&p.name).is_some(), installed_version(e, &p.name)) {
        (false, _) => "unsupported",
        (true, Some(v)) if p.version > v => "update",
        (true, Some(_)) => "installed",
        (true, None) => "available",
    }
}

fn entry_view(e: &Engine, p: &Entry) -> Value {
    json!({
        "name": p.name, "title": p.title, "summary": p.summary, "version": p.version, "installedVersion": installed_version(e, &p.name),
        "needs": p.needs, "minForgeVersion": p.min_forge_version, "permissions": p.permissions, "permissionWords": p.permissions.words(),
        "changelog": p.changelog, "source": p.source, "downloadUrl": p.download_url, "state": state_of(e, p),
    })
}

/// The registry as the window and `package_search` show it. `query`: words matched in name, title or summary.
pub fn view(e: &Engine, refresh: bool, query: Option<&str>) -> Value {
    let (entries, errors) = index(e, refresh);
    let q = query.map(|q| q.trim().to_lowercase()).filter(|q| !q.is_empty());
    let hit = |p: &Entry| q.as_ref().is_none_or(|q| q.split_whitespace().all(|w| p.name.contains(w) || p.title.to_lowercase().contains(w) || p.summary.to_lowercase().contains(w)));
    json!({
        "mock": mocked(),
        "sources": sources(e).iter().map(|r| json!({"repo": r, "url": source::index_url(r), "mock": source_for(r).mocked()})).collect::<Vec<_>>(),
        "packages": entries.iter().filter(|p| hit(p)).map(|p| entry_view(e, p)).collect::<Vec<_>>(),
        "errors": errors,
    })
}

// planning ------------------------------------------------------------------------------------------------------------

/// What `names` (or every entry, `all`) needs installed, needs first; entries already installed at their published
/// version are left out. Unknown names and loops are refused.
pub fn plan(e: &Engine, entries: &[Entry], names: &[String], all: bool) -> Result<Vec<Entry>, String> {
    fn walk<'a>(entries: &'a [Entry], name: &str, out: &mut Vec<&'a Entry>, path: &mut Vec<String>) -> Result<(), String> {
        if out.iter().any(|x| x.name == name) {
            return Ok(());
        }
        if path.iter().any(|x| x == name) {
            return Err(format!("packages need each other in a loop: {} -> {name}", path.join(" -> ")));
        }
        let p = entries.iter().find(|x| x.name == name).ok_or_else(|| match path.last() {
            Some(by) => format!("{by} needs {name}, which no package source has"),
            None => format!("No package source has a package named {name}; package_search lists them."),
        })?;
        path.push(name.to_string());
        for n in &p.needs {
            walk(entries, n, out, path)?;
        }
        path.pop();
        out.push(p);
        Ok(())
    }
    let wanted: Vec<String> = if all { entries.iter().map(|p| p.name.clone()).collect() } else { names.to_vec() };
    if wanted.is_empty() {
        return Err("name a package (or all: true)".into());
    }
    let mut out = vec![];
    for n in &wanted {
        walk(entries, n, &mut out, &mut vec![])?;
    }
    Ok(out.into_iter().filter(|p| state_of(e, p) != "installed").cloned().collect())
}

/// A request's names (`name` or `names`), whether it is `all`, and its project.
fn request(a: &Value) -> (Vec<String>, bool, Option<String>) {
    let mut names: Vec<String> = a.get("names").and_then(|v| v.as_array()).map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    if let Some(n) = arg(a, "name") {
        names.insert(0, n.to_string());
    }
    let mut seen = std::collections::HashSet::new();
    names.retain(|n| seen.insert(n.clone()));
    (names, a.get("all").and_then(|v| v.as_bool()).unwrap_or(false), arg(a, "projectId").or_else(|| arg(a, "project")).map(String::from))
}

/// The request as a terminal grant names it: sorted names, all, project.
pub fn grant_request(names: &[String], all: bool, project: Option<&str>) -> String {
    let mut n = names.to_vec();
    n.sort();
    format!("{}|all={all}|project={}", n.join(","), project.unwrap_or(""))
}

// verifying and installing ----------------------------------------------------------------------------------------------

fn phase_b(p: &Entry) -> String {
    format!("{} ({} from {}) is not built into this Forge: Phase B bundles (packages downloaded and run on their own) are not supported yet.", p.title, p.name, p.source)
}

/// Downloads an entry's bundle and checks it: this Forge is new enough, the bytes match its SHA-256, and its signature
/// verifies against `keys` (the update check, `update::manifest::verify`).
pub fn verify(src: &dyn RegistrySource, p: &Entry, keys: &[u8]) -> Result<(), String> {
    if mf::newer(&p.min_forge_version, env!("CARGO_PKG_VERSION")) {
        return Err(format!("{} needs Forge {} or later (this is {}).", p.title, p.min_forge_version, env!("CARGO_PKG_VERSION")));
    }
    let sig = mf::unhex(&p.signature).ok_or_else(|| format!("{}: its signature can't be read", p.title))?;
    if !mf::verify(keys, p.statement().as_bytes(), &sig) {
        return Err(format!("{} is not signed by Forge's release key: not installed.", p.title));
    }
    let bytes = src.download(&p.download_url)?;
    let (sha, _) = mf::sha256_of(&bytes[..]).map_err(|x| x.to_string())?;
    if !sha.eq_ignore_ascii_case(&p.sha256) {
        return Err(format!("{}: the downloaded bundle doesn't match its SHA-256: not installed.", p.title));
    }
    Ok(())
}

/// Verifies then installs (or updates) each planned entry, in order. Compiled-in packages are enabled; anything else
/// is refused (Phase B).
pub fn install_entries(e: &Engine, todo: &[Entry], project: Option<&str>, requested: &[String]) -> Result<Value, String> {
    if let Some(p) = todo.iter().find(|p| super::get(&p.name).is_none()) {
        return Err(phase_b(p));
    }
    let keys = trusted_keys().ok_or("This Forge has no release key compiled in, so it can't check packages from GitHub (FORGE_REGISTRY=mock uses the built-in ones).")?;
    for p in todo {
        verify(source_for(&p.source).as_ref(), p, &keys)?;
    }
    let (mut installed, mut updated) = (vec![], vec![]);
    for p in todo {
        let pkg = super::get(&p.name).ok_or_else(|| phase_b(p))?;
        if super::installed(e, &p.name) {
            super::migrate(e, pkg)?;
            e.store.with(|c| c.execute("UPDATE packages SET version=? WHERE name=?", rusqlite::params![p.version, p.name])).map_err(|x| x.to_string())?;
            e.store.add_event("package.updated", project, Some(&format!("package:{}", p.name)), &format!("{} package updated to {}", p.title, p.version));
            updated.push(p.name.clone());
        } else {
            let proj = if requested.contains(&p.name) { project } else { None };
            super::install(e, &p.name, proj)?;
            installed.push(p.name.clone());
        }
    }
    e.bump();
    let mut v = json!({"installed": installed, "updated": updated, "mock": mocked()});
    if let [one] = requested
        && let Some(p) = super::get(one)
    {
        v["package"] = super::view(e, p);
    }
    Ok(v)
}

/// `package_install` and the window's install: plans the request against the registry and installs it.
pub fn install_call(e: &Engine, a: &Value) -> Result<Value, String> {
    let (names, all, project) = request(a);
    let (entries, errors) = index(e, false);
    let todo = plan(e, &entries, &names, all).map_err(|x| with_errors(x, &errors))?;
    install_entries(e, &todo, project.as_deref(), &names)
}

fn with_errors(x: String, errors: &[String]) -> String {
    if errors.is_empty() { x } else { format!("{x} (sources that failed: {})", errors.join("; ")) }
}

// the gate --------------------------------------------------------------------------------------------------------------

/// The gate for `package_install` from an agent (the person passes before this): nothing to do is free, a terminal
/// grant matching this exact request is free once, anything else asks with what is installed, from where, and what it
/// may use.
pub fn install_gate(e: &Engine, a: &Value) -> ToolGate {
    let (names, all, project) = request(a);
    let (entries, errors) = index(e, false);
    let todo = match plan(e, &entries, &names, all) {
        Ok(t) => t,
        Err(x) => return ToolGate::Refuse(with_errors(x, &errors)),
    };
    if todo.is_empty() {
        return ToolGate::Free;
    }
    if let Some(p) = todo.iter().find(|p| super::get(&p.name).is_none()) {
        return ToolGate::Refuse(phase_b(p));
    }
    if terminal_grant_ok(e, a, &grant_request(&names, all, project.as_deref())) {
        return ToolGate::Free;
    }
    let title_of = |n: &str| todo.iter().find(|p| p.name == n).map(|p| p.title.clone()).unwrap_or_else(|| n.to_string());
    let single = (!all && names.len() == 1).then(|| names[0].clone());
    let mut sp = match &single {
        Some(n) => {
            let verb = if todo.iter().any(|p| &p.name == n && state_of(e, p) == "update") { "update" } else { "install" };
            let mut sp = crate::approvals::Spec::new("package", &format!("{verb} the {} package", title_of(n)));
            if let Some(p) = todo.iter().find(|p| &p.name == n) {
                sp.lines.push(p.summary.clone());
            }
            sp
        }
        None => crate::approvals::Spec::new("package", &format!("install {} packages{}", todo.len(), if all { " (everything in the registry)" } else { "" })),
    };
    let with: Vec<String> = todo.iter().filter(|p| !names.contains(&p.name)).map(|p| p.title.clone()).collect();
    if single.is_some() && !with.is_empty() {
        sp.lines.push(format!("Also installs what it needs: {}", with.join(", ")));
    }
    for p in &todo {
        sp.lines.push(format!("{} {} from github.com/{}{} · uses {}", p.title, p.version, p.source, if mocked() { " (mock registry)" } else { "" }, p.permissions.words()));
    }
    let tools: Vec<&str> = todo.iter().filter_map(|p| super::get(&p.name)).flat_map(|p| p.tool_names().iter().copied()).collect();
    if !tools.is_empty() {
        sp.lines.push(format!("Agents get {}: {}", if single.is_some() { "its tools" } else { "these tools" }, tools.join(", ")));
    }
    if todo.iter().filter_map(|p| super::get(&p.name)).any(|p| p.needs_setup()) {
        sp.lines.push("Some need setting up: an agent (or you, from its checklist) follows the setup brief.".into());
    }
    let mut target: Vec<String> = if all { vec!["all".into()] } else { names.clone() };
    target.sort();
    sp.target = target.join(",");
    ToolGate::Ask(Box::new(sp))
}

// the terminal grant ----------------------------------------------------------------------------------------------------

fn grant_path(data: &Path) -> PathBuf {
    data.join("packages").join(GRANT_FILE)
}

fn sha_hex(s: &str) -> String {
    mf::hex(ring::digest::digest(&ring::digest::SHA256, s.as_bytes()).as_ref())
}

/// `forge package install --yes` at a terminal: a one-use grant for this exact request (its hash of a fresh nonce,
/// the request, an expiry), written into the data folder by the CLI. Returns the nonce the CLI sends with the call.
pub fn write_terminal_grant(data: &Path, request: &str) -> Result<String, String> {
    let nonce = crate::vault::hex(&crate::vault::random_bytes::<32>());
    let path = grant_path(data);
    std::fs::create_dir_all(path.parent().unwrap_or(data)).map_err(|x| x.to_string())?;
    let body = json!({"hash": sha_hex(&nonce), "request": request, "expires": crate::logs::now_ms() + GRANT_FOR_MS}).to_string();
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    std::io::Write::write_all(&mut o.open(&path).map_err(|x| x.to_string())?, body.as_bytes()).map_err(|x| x.to_string())?;
    Ok(nonce)
}

/// Whether the call carries the nonce of a live grant for this exact request; a matching grant is used up.
fn terminal_grant_ok(e: &Engine, a: &Value, request: &str) -> bool {
    let Some(nonce) = arg(a, "terminalGrant") else { return false };
    let path = grant_path(&e.data);
    let Some(g) = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return false };
    if g["expires"].as_u64().unwrap_or(0) < crate::logs::now_ms() {
        let _ = std::fs::remove_file(&path);
        return false;
    }
    let ok = crate::vault::same_secret(g["hash"].as_str().unwrap_or(""), &sha_hex(nonce)) && g["request"].as_str() == Some(request);
    if ok {
        let _ = std::fs::remove_file(&path);
        e.store.add_event("package.terminal", None, Some("package:registry"), &format!("Packages installed from the terminal (forge package install --yes): {request}"));
    }
    ok
}

// MCP -----------------------------------------------------------------------------------------------------------------

pub fn tools() -> Vec<Value> {
    vec![tool(
        "package_search",
        "Search the package registry (packages published on GitHub; the sources are the person's, in Settings > Packages). Each with its version, source, what it needs, the permissions it uses (Docker, network, vault names, git), its changelog and state: available, installed, update or unsupported. Install with package_install {name} or {names: [..]} (the person approves). mock: true while the registry is mocked from the built-in packages.",
        json!({"query": s("words to match in a package's name, title or summary (optional)")}),
        &[],
    )]
}

/// `package_install`'s inputs (the registry form).
pub fn install_tool_def() -> Value {
    tool(
        "package_install",
        "Install packages from the registry (and the packages they need, in order): name, or names: [..], or all: true. Each bundle is verified (SHA-256 and release-key signature) before it is enabled. Asks the person in the Forge window, showing versions, sources and permissions. A package that needs setup opens a setup request: read package_doc, follow its setup brief, ask the person for secrets with set_env_from_user (never in chat), save results with package_config_set {done: true}.",
        json!({"name": s("package name (package_search lists them)"), "names": {"type": "array", "items": {"type": "string"}, "description": "several packages at once"}, "all": b("every package in the registry"), "projectId": s("the project the setup is for (optional)")}),
        &[],
    )
}

pub fn search_call(e: &Engine, a: &Value) -> Result<Value, String> {
    Ok(view(e, false, arg(a, "query")))
}

// HTTP ----------------------------------------------------------------------------------------------------------------

/// `/api/packages/registry...` (before the manager's own `/api/packages/:name` routes).
pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Option<Result<Value, (u16, String)>> {
    use Method::*;
    Some(match (m, seg) {
        (Get, ["api", "packages", "registry"]) => Ok(view(e, q.get("refresh").is_some_and(|v| v == "1" || v == "true"), q.get("query").map(|s| s.as_str()))),
        (Post, ["api", "packages", "registry", "refresh"]) => Ok(view(e, true, None)),
        (Put, ["api", "packages", "registry", "sources"]) => {
            let list: Vec<String> = b.get("sources").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            set_sources(e, &list).map(|_| view(e, false, None)).map_err(|x| (400, x))
        }
        (Post, ["api", "packages", "registry", "install"]) => install_call(e, b).map_err(|x| (400, x)),
        (_, ["api", "packages", "registry", ..]) => Err((404, "no such registry route".into())),
        _ => return None,
    })
}

// CLI -----------------------------------------------------------------------------------------------------------------

type Mcp<'a> = &'a dyn Fn(&str, Value) -> Result<Value, String>;

/// `forge package search [words]`.
pub fn cli_search(mcp: Mcp, rest: &[&str]) -> Result<(), String> {
    let v = mcp("package_search", json!({"query": rest.join(" ")}))?;
    if v["mock"] == true {
        println!("(mock registry: built-in packages, published as if from GitHub)");
    }
    for p in v["packages"].as_array().into_iter().flatten() {
        println!("{:<14} {:<4} {:<12} {:<16} {}", p["name"].as_str().unwrap_or(""), p["version"], p["state"].as_str().unwrap_or(""), p["source"].as_str().unwrap_or(""), p["permissionWords"].as_str().unwrap_or(""));
    }
    for x in v["errors"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        eprintln!("forge: {x}");
    }
    Ok(())
}

/// `forge package install <a> <b> ... | --all [--project <id>] [--yes]`. Asks in the Forge window (and waits for the
/// answer); `--yes` typed at a terminal leaves a one-use grant for this request instead (`write_terminal_grant`).
pub fn cli_install(mcp: Mcp, rest: &[&str], tty: bool) -> Result<(), String> {
    let project = rest.iter().position(|x| *x == "--project").and_then(|i| rest.get(i + 1)).map(|s| s.to_string());
    let all = rest.contains(&"--all");
    let names: Vec<String> = rest.iter().enumerate().filter(|(i, x)| !x.starts_with("--") && (*i == 0 || rest[i - 1] != "--project")).map(|(_, x)| x.to_string()).collect();
    if names.is_empty() && !all {
        return Err("usage: forge package install <name> [<name> ...] | --all [--project <id>] [--yes]".into());
    }
    let mut args = json!({"names": names, "all": all, "projectId": project});
    if rest.contains(&"--yes") {
        if tty {
            args["terminalGrant"] = json!(write_terminal_grant(&crate::platform::data_dir(), &grant_request(&names, all, project.as_deref()))?);
        } else {
            eprintln!("forge: --yes only counts when typed at a terminal; asking in the Forge window instead.");
        }
    }
    let mut v = mcp("package_install", args)?;
    if v["pending"] == true {
        let id = v["approvalId"].as_str().unwrap_or("").to_string();
        println!("Waiting for you in the Forge window: allow it there (approval {id}).");
        let until = Instant::now() + Duration::from_secs(600);
        loop {
            let w = mcp("wait_approval", json!({"approvalId": id, "waitSeconds": 50}))?;
            match w["state"].as_str() {
                Some("pending") if Instant::now() < until => continue,
                Some("allowed") => {
                    v = w["result"].clone();
                    break;
                }
                _ => return Err(w["message"].as_str().unwrap_or("not installed").to_string()),
            }
        }
    }
    let list = |k: &str| v[k].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default();
    let (inst, upd) = (list("installed"), list("updated"));
    if inst.is_empty() && upd.is_empty() {
        println!("Nothing to install: already up to date.");
    }
    if !inst.is_empty() {
        println!("Installed: {inst}");
    }
    if !upd.is_empty() {
        println!("Updated: {upd}");
    }
    if v["mock"] == true {
        println!("(from the mock registry: the built-in packages)");
    }
    Ok(())
}
