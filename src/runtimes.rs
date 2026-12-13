//! Runtime per service (track T1b). A service whose folder, or a parent up to the project root, pins a runtime
//! (`.nvmrc`, `.node-version`, `.tool-versions`, `mise.toml`, `.python-version`, `package.json` engines) runs with
//! exactly that runtime first on its PATH, provided by mise. Nothing global changes: no `mise use -g`, no mise config
//! is written; only that service's environment gets a longer PATH. Pure parts (pin discovery, version matching, the
//! PATH computation with a fake mise) are tested here; `apply` is the engine-facing wrapper.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Tools Forge pins per service (mise names).
const TOOLS: &[&str] = &["node", "python", "go", "ruby", "java", "bun", "deno"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pin {
    pub tool: String,
    /// What mise is asked for: `24.11.0`, `24`, `lts`, `lts-iron`.
    pub version: String,
    /// The file it came from, relative to the project root (`shop-api/.nvmrc`).
    pub file: String,
}

impl Pin {
    pub fn spec(&self) -> String {
        format!("{}@{}", self.tool, self.version)
    }
}

fn read(p: &Path) -> Option<String> {
    let m = std::fs::metadata(p).ok()?;
    (m.is_file() && m.len() <= 1_000_000).then(|| std::fs::read_to_string(p).ok()).flatten()
}

fn tool_name(n: &str) -> Option<&'static str> {
    let n = n.trim().trim_matches(['"', '\'']);
    let n = n.strip_prefix("core:").unwrap_or(n);
    let n = match n {
        "nodejs" => "node",
        "golang" => "go",
        "python3" => "python",
        x => x,
    };
    TOOLS.iter().find(|t| **t == n).copied()
}

/// Can Forge ask mise for this runtime per service?
pub fn provisionable(tool: &str) -> bool {
    TOOLS.contains(&tool)
}

/// A version as mise wants it, from what a pin file says. None: not a version mise can be asked for (a range, `system`,
/// `latest`, a virtualenv name).
pub fn mise_version(tool: &str, raw: &str) -> Option<String> {
    let v = raw.trim().trim_matches(['"', '\'']).trim();
    let v = v.split_whitespace().next().unwrap_or("");
    let lower = v.to_ascii_lowercase();
    if tool == "node" {
        if lower == "lts/*" || lower == "lts" {
            return Some("lts".into());
        }
        if let Some(name) = lower.strip_prefix("lts/") {
            return name.chars().all(|c| c.is_ascii_alphabetic()).then(|| format!("lts-{name}"));
        }
    }
    let v = v.strip_prefix(['v', '=']).unwrap_or(v);
    let v = v.strip_prefix("ruby-").unwrap_or(v);
    let v = v.trim_end_matches(".x").trim_end_matches(".*");
    let ok = !v.is_empty() && v.starts_with(|c: char| c.is_ascii_digit()) && v.chars().all(|c| c.is_ascii_digit() || c == '.') && !v.ends_with('.') && !v.contains("..");
    ok.then(|| v.to_string())
}

/// `engines.node`: only an exact version, a major / minor prefix, or `~x.y.z` (taken as `x.y`).
pub fn engines_version(raw: &str) -> Option<String> {
    let v = raw.trim();
    if v.contains(|c: char| c.is_whitespace() || "|,<>".contains(c)) {
        return None;
    }
    match v.strip_prefix('~') {
        Some(t) => {
            let t = mise_version("node", t)?;
            Some(t.split('.').take(2).collect::<Vec<_>>().join("."))
        }
        None => mise_version("node", v),
    }
}

/// The pins in one folder, strongest first: mise.toml, .tool-versions, version files, package.json engines.
pub fn pins_in(dir: &Path, rel: &str) -> Vec<Pin> {
    let mut out: Vec<Pin> = vec![];
    let file = |n: &str| if rel.is_empty() { n.to_string() } else { format!("{rel}/{n}") };
    let mut add = |tool: &str, v: Option<String>, f: String| {
        if let Some(version) = v
            && !out.iter().any(|p| p.tool == tool)
        {
            out.push(Pin { tool: tool.into(), version, file: f });
        }
    };
    for n in ["mise.toml", ".mise.toml"] {
        let Some(t) = read(&dir.join(n)) else { continue };
        let mut in_tools = false;
        for l in t.lines() {
            let l = l.trim();
            if l.starts_with('[') {
                in_tools = l == "[tools]";
                continue;
            }
            let Some((k, v)) = l.split_once('=').filter(|_| in_tools) else { continue };
            let Some(tool) = tool_name(k) else { continue };
            let v = v.trim();
            // "24", { version = "24" }, ["24", "22"]
            let raw = if let Some(i) = v.find("version") {
                v[i + 7..].split(['"', '\'']).nth(1).unwrap_or("").to_string()
            } else {
                v.trim_start_matches('[').split(['"', '\'']).nth(1).unwrap_or("").to_string()
            };
            add(tool, mise_version(tool, &raw), file(n));
        }
    }
    if let Some(t) = read(&dir.join(".tool-versions")) {
        for l in t.lines() {
            let mut w = l.split_whitespace();
            if let (Some(n), Some(v)) = (w.next(), w.next())
                && !n.starts_with('#')
                && let Some(tool) = tool_name(n)
            {
                add(tool, mise_version(tool, v), file(".tool-versions"));
            }
        }
    }
    for n in [".nvmrc", ".node-version"] {
        if let Some(t) = read(&dir.join(n)) {
            add("node", mise_version("node", t.lines().next().unwrap_or("")), file(n));
        }
    }
    if let Some(t) = read(&dir.join(".python-version")) {
        add("python", mise_version("python", t.lines().next().unwrap_or("")), file(".python-version"));
    }
    if let Some(t) = read(&dir.join(".ruby-version")) {
        add("ruby", mise_version("ruby", t.lines().next().unwrap_or("")), file(".ruby-version"));
    }
    if let Some(t) = read(&dir.join("package.json"))
        && let Ok(j) = serde_json::from_str::<serde_json::Value>(&t)
        && let Some(e) = j["engines"]["node"].as_str()
    {
        add("node", engines_version(e), file("package.json"));
    }
    out
}

/// The folders from `dir` up to `root` (both included); only `dir` when it is outside `root`.
fn chain(root: &Path, dir: &Path) -> Vec<PathBuf> {
    if !dir.starts_with(root) {
        return vec![dir.to_path_buf()];
    }
    dir.ancestors().take_while(|d| d.starts_with(root)).map(Path::to_path_buf).collect()
}

fn rel_of(root: &Path, d: &Path) -> String {
    d.strip_prefix(root).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_default()
}

/// The nearest pin of each tool walking up from `dir` to `root`.
pub fn nearest(root: &Path, dir: &Path) -> Vec<Pin> {
    let mut out: Vec<Pin> = vec![];
    for d in chain(root, dir) {
        for p in pins_in(&d, &rel_of(root, &d)) {
            if !out.iter().any(|o| o.tool == p.tool) {
                out.push(p);
            }
        }
    }
    out
}

/// `packageManager` of the nearest package.json that has one for yarn or pnpm: (name, version without `+sha`).
pub fn package_manager(root: &Path, dir: &Path) -> Option<(String, String)> {
    for d in chain(root, dir) {
        let Some(t) = read(&d.join("package.json")) else { continue };
        let Ok(j) = serde_json::from_str::<serde_json::Value>(&t) else { continue };
        if let Some(pm) = j["packageManager"].as_str() {
            let (n, v) = pm.split_once('@').unwrap_or((pm, ""));
            let v = v.split('+').next().unwrap_or("");
            if matches!(n, "yarn" | "pnpm") && v.starts_with(|c: char| c.is_ascii_digit()) {
                return Some((n.into(), v.into()));
            }
            return None;
        }
    }
    None
}

/// Does the version found (`24.22.1`) already satisfy a pin (`24.22.1`, `24`, `24.22`)? `lts` etc. never do.
pub fn satisfied(want: &str, have: &str) -> bool {
    let w: Vec<&str> = want.split('.').collect();
    if !w.iter().all(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit())) {
        return false;
    }
    let h: Vec<&str> = have.trim().trim_start_matches('v').split('.').collect();
    w.len() <= h.len() && w.iter().zip(&h).all(|(a, b)| a == b)
}

/// mise, as far as this module needs it.
pub trait Mise {
    /// Bin folders of an installed `tool@version`; empty when it isn't installed (never installs).
    fn bin_paths(&self, spec: &str) -> Result<Vec<PathBuf>, String>;
    /// `mise install tool@version`; the error is the last line of mise's output.
    fn install(&self, spec: &str) -> Result<(), String>;
}

pub struct RealMise(pub PathBuf);

fn last_line(out: &str) -> String {
    out.lines().rev().map(str::trim).find(|l| !l.is_empty() && !l.contains(" WARN ")).unwrap_or("mise failed").to_string()
}

impl Mise for RealMise {
    fn bin_paths(&self, spec: &str) -> Result<Vec<PathBuf>, String> {
        let mut c = std::process::Command::new(&self.0);
        c.args(["bin-paths", spec]).env("MISE_YES", "1");
        let (code, out) = crate::supervisor::run_capture(&mut c, Duration::from_secs(30))?;
        if code != 0 {
            // Not installed is an error line ("node@99 not installed"), not a failure of mise.
            return Ok(vec![]);
        }
        Ok(out.lines().map(str::trim).filter(|l| !l.is_empty() && !l.contains(" WARN ") && Path::new(l).is_dir()).map(PathBuf::from).collect())
    }
    fn install(&self, spec: &str) -> Result<(), String> {
        let mut c = std::process::Command::new(&self.0);
        c.args(["install", spec]).env("MISE_YES", "1");
        let (code, out) = crate::supervisor::run_capture(&mut c, Duration::from_secs(600)).map_err(|x| if x == "timed out" { format!("mise install {spec} took longer than 10 minutes and was stopped") } else { x })?;
        if code == 0 { Ok(()) } else { Err(last_line(&out)) }
    }
}

/// What to put in front of a service's PATH.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Resolved {
    pub prepend: Vec<PathBuf>,
    /// Log lines, in order.
    pub log: Vec<String>,
    /// Pins that are used: (spec, file).
    pub used: Vec<(String, String)>,
}

/// The PATH additions for `pins`. `have(tool)` is the version found on PATH now (None: not found). With no mise, a
/// mismatch is a log line naming the fix and the service starts as it would have.
pub fn resolve(service: &str, pins: &[Pin], have: &dyn Fn(&str) -> Option<String>, mise: Option<&dyn Mise>) -> Result<Resolved, String> {
    let mut r = Resolved::default();
    for p in pins {
        let found = have(&p.tool);
        if found.as_deref().is_some_and(|h| satisfied(&p.version, h)) {
            continue;
        }
        let Some(m) = mise else {
            r.log.push(format!(
                "[forge] {} needs {} {} ({}) but {}: install mise (Forge > Setup) and Forge runs each service with its own version",
                service,
                p.tool,
                p.version,
                p.file,
                found.map(|h| format!("{} {h} is what runs", p.tool)).unwrap_or_else(|| format!("{} was not found", p.tool))
            ));
            continue;
        };
        let spec = p.spec();
        let mut dirs = m.bin_paths(&spec)?;
        if dirs.is_empty() {
            r.log.push(format!("[forge] installing {} {} for {service} (first time)", p.tool, p.version));
            m.install(&spec).map_err(|x| format!("could not install {} {} ({}): {x}", p.tool, p.version, p.file))?;
            dirs = m.bin_paths(&spec)?;
            if dirs.is_empty() {
                return Err(format!("mise installed {spec} but has no folder for it ({})", p.file));
            }
        }
        r.log.push(format!("[forge] {service} runs with {} {} ({}, through mise)", p.tool, p.version, p.file));
        r.prepend.extend(dirs);
        r.used.push((spec, p.file.clone()));
    }
    Ok(r)
}

/// `PATH` with `prepend` in front; None when nothing changes or the folders can't be joined.
pub fn path_with(prepend: &[PathBuf], base: &OsString) -> Option<OsString> {
    if prepend.is_empty() {
        return None;
    }
    let all = prepend.iter().cloned().chain(std::env::split_paths(base));
    std::env::join_paths(all).ok()
}

// engine side ------------------------------------------------------------------------------------------------------

type Probes = std::sync::Mutex<std::collections::HashMap<String, (std::time::Instant, Option<String>)>>;

fn probe_cache() -> &'static Probes {
    static C: std::sync::OnceLock<Probes> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// The version of `tool` a service in `cwd` would get from PATH now (kept 30 s).
fn version_on_path(tool: &str, path: &OsString, cwd: &Path) -> Option<String> {
    let key = format!("{tool}|{}|{}", path.to_string_lossy(), cwd.display());
    if let Some((at, v)) = probe_cache().lock().unwrap().get(&key)
        && at.elapsed() < Duration::from_secs(30)
    {
        return v.clone();
    }
    let t = crate::ext::setup::tools::get(tool);
    let (bins, args): (Vec<&str>, Vec<&str>) = match t {
        Some(t) => (t.bins.to_vec(), t.version_args.to_vec()),
        None => (vec![tool], vec!["--version"]),
    };
    let found = bins.iter().find_map(|b| find_in(b, path));
    let v = found.and_then(|bin| {
        let mut c = std::process::Command::new(bin);
        c.args(&args).current_dir(cwd);
        crate::supervisor::run_capture(&mut c, Duration::from_secs(10)).ok().and_then(|(_, out)| crate::ext::setup::tools::parse_version(&out))
    });
    probe_cache().lock().unwrap().insert(key, (std::time::Instant::now(), v.clone()));
    v
}

fn find_in(bin: &str, path: &OsString) -> Option<PathBuf> {
    let exts: Vec<&str> = if cfg!(windows) { vec![".exe", ".cmd", ".bat", ""] } else { vec![""] };
    std::env::split_paths(path).find_map(|d| exts.iter().map(|e| d.join(format!("{bin}{e}"))).find(|p| p.is_file()))
}

fn path_of(env: &std::collections::BTreeMap<String, String>) -> (Option<String>, OsString) {
    match env.iter().find(|(k, _)| k.eq_ignore_ascii_case("PATH")) {
        Some((k, v)) => (Some(k.clone()), OsString::from(v)),
        None => (None, std::env::var_os("PATH").unwrap_or_default()),
    }
}

/// Where corepack's yarn / pnpm shims for one corepack live (ours, never a global folder).
fn corepack_dir(data: &Path, corepack: &Path) -> PathBuf {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in corepack.to_string_lossy().bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    data.join("runtimes").join(format!("corepack-{h:016x}"))
}

fn major(v: &str) -> &str {
    v.trim().trim_start_matches('v').split('.').next().unwrap_or("")
}

/// `packageManager: yarn@4…` / `pnpm@…`: with corepack around, its shims for these two names go first on PATH when
/// the plain `yarn` / `pnpm` is another major. Returns the shim folder to prepend.
fn package_manager_shims(data: &Path, pm: &(String, String), path: &OsString, env: &mut std::collections::BTreeMap<String, String>, log: &mut Vec<String>, service: &str) -> Option<PathBuf> {
    let corepack = find_in("corepack", path)?;
    env.entry("COREPACK_ENABLE_DOWNLOAD_PROMPT".into()).or_insert_with(|| "0".into());
    let cwd = std::env::temp_dir();
    let plain = find_in(&pm.0, path).and_then(|bin| {
        let mut c = std::process::Command::new(bin);
        c.arg("--version").current_dir(&cwd).env("PATH", path).env("COREPACK_ENABLE_DOWNLOAD_PROMPT", "0");
        crate::supervisor::run_capture(&mut c, Duration::from_secs(30)).ok().and_then(|(code, out)| (code == 0).then(|| crate::ext::setup::tools::parse_version(&out)).flatten())
    });
    if plain.as_deref().is_some_and(|v| major(v) == major(&pm.1)) {
        return None;
    }
    let dir = corepack_dir(data, &corepack);
    let have = |n: &str| dir.join(n).exists() || dir.join(format!("{n}.cmd")).exists();
    if !have(&pm.0) {
        let _ = std::fs::create_dir_all(&dir);
        let mut c = std::process::Command::new(&corepack);
        c.args(["enable", "--install-directory"]).arg(&dir).args(["yarn", "pnpm"]).env("PATH", path);
        match crate::supervisor::run_capture(&mut c, Duration::from_secs(30)) {
            Ok((0, _)) => {}
            Ok((_, out)) => {
                log.push(format!("[forge] corepack could not provide {} for {service}: {}", pm.0, last_line(&out)));
                return None;
            }
            Err(x) => {
                log.push(format!("[forge] corepack could not provide {} for {service}: {x}", pm.0));
                return None;
            }
        }
    }
    log.push(format!("[forge] {service} asks for {}@{} (package.json): running it through corepack{}", pm.0, pm.1, plain.map(|v| format!(" ({} {v} is first on PATH otherwise)", pm.0)).unwrap_or_default()));
    Some(dir)
}

/// The spec with its service's pinned runtimes first on PATH. A service without pins comes back unchanged.
pub fn apply(e: &crate::engine::Engine, project: &crate::store::Project, service: &crate::store::Service, mut spec: crate::supervisor::Spec) -> Result<crate::supervisor::Spec, String> {
    let root = PathBuf::from(&project.path);
    let pins = nearest(&root, &spec.cwd);
    let pm = package_manager(&root, &spec.cwd);
    if pins.is_empty() && pm.is_none() {
        return Ok(spec);
    }
    let (key, base) = path_of(&spec.env);
    let cwd = spec.cwd.clone();
    let have = |t: &str| version_on_path(t, &base, &cwd);
    let mise = crate::ext::setup::tools::find("mise").map(RealMise);
    let mut r = resolve(&service.name, &pins, &have, mise.as_ref().map(|m| m as &dyn Mise))?;
    let mut prepend = r.prepend.clone();
    let mut path = path_with(&prepend, &base).unwrap_or_else(|| base.clone());
    if let Some(pm) = &pm
        && let Some(dir) = package_manager_shims(&e.data, pm, &path, &mut spec.env, &mut r.log, &service.name)
    {
        prepend.insert(0, dir);
        path = path_with(&prepend, &base).unwrap_or(path);
    }
    for l in &r.log {
        e.logs.push(&project.id, &service.name, l, l.contains("could not"));
    }
    if !prepend.is_empty() {
        spec.env.insert(key.unwrap_or_else(|| "PATH".into()), path.to_string_lossy().into_owned());
    }
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-rt-{name}-{}", crate::logs::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }
    fn put(root: &Path, f: &str, text: &str) {
        let p = root.join(f);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    fn pin(tool: &str, v: &str, f: &str) -> Pin {
        Pin { tool: tool.into(), version: v.into(), file: f.into() }
    }

    #[test]
    fn version_forms() {
        for (raw, want) in [("v24.11.0", Some("24.11.0")), ("24", Some("24")), ("20.x", Some("20")), ("lts/*", Some("lts")), ("lts/iron", Some("lts-iron")), ("node", None), ("latest", None), ("system", None), (">=20", None), ("^20.1.0", None), ("", None), ("24.11.0\n", Some("24.11.0"))] {
            assert_eq!(mise_version("node", raw).as_deref(), want, "{raw}");
        }
        assert_eq!(mise_version("python", "3.12.4").as_deref(), Some("3.12.4"));
        assert_eq!(mise_version("python", "myenv"), None);
        assert_eq!(mise_version("ruby", "ruby-3.3.0").as_deref(), Some("3.3.0"));
        assert_eq!(engines_version("24.11.0").as_deref(), Some("24.11.0"));
        assert_eq!(engines_version("~20.5.1").as_deref(), Some("20.5"));
        assert_eq!(engines_version("20.x").as_deref(), Some("20"));
        assert_eq!(engines_version(">=20"), None);
        assert_eq!(engines_version("^20"), None);
        assert_eq!(engines_version("18 || 20"), None);
    }

    #[test]
    fn pins_are_read_from_each_file() {
        let d = tmp("files");
        put(&d, "a/.tool-versions", "nodejs 22.1.0 20.0.0\npython 3.11.2\nterraform 1.5.0\n# go 1\n");
        put(&d, "b/mise.toml", "[env]\nX = \"1\"\n[tools]\nnode = \"24\"\n\"core:go\" = { version = \"1.22.3\" }\npython = [\"3.12\", \"3.11\"]\n");
        put(&d, "c/.nvmrc", "v18.19.0\n");
        put(&d, "c/package.json", "{\"engines\": {\"node\": \"20.1.0\"}}");
        put(&d, "e/package.json", "{\"engines\": {\"node\": \"~20.5.1\"}}");
        put(&d, "f/.python-version", "3.10.4\n");
        let got = |f: &str| pins_in(&d.join(f), f);
        assert_eq!(got("a"), vec![pin("node", "22.1.0", "a/.tool-versions"), pin("python", "3.11.2", "a/.tool-versions")]);
        assert_eq!(got("b"), vec![pin("node", "24", "b/mise.toml"), pin("go", "1.22.3", "b/mise.toml"), pin("python", "3.12", "b/mise.toml")]);
        assert_eq!(got("c"), vec![pin("node", "18.19.0", "c/.nvmrc")], "the version file beats engines");
        assert_eq!(got("e"), vec![pin("node", "20.5", "e/package.json")]);
        assert_eq!(got("f"), vec![pin("python", "3.10.4", "f/.python-version")]);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn nearest_pin_walks_up_to_the_project_root_only() {
        let d = tmp("walk");
        let root = d.join("storefront");
        put(&root, ".nvmrc", "20.0.0");
        put(&root, "shop-api/.nvmrc", "24.11.0");
        put(&root, "shop-web/.nvmrc", "24.22.1");
        put(&root, "shop-web/apps/site/src/x", "");
        put(&root, "tools/script/.python-version", "3.12.1");
        put(&root, "plain/readme", "");
        // above the root: must never be read
        put(&d, ".nvmrc", "16.0.0");
        let n = |sub: &str, tool: &str| nearest(&root, &root.join(sub)).into_iter().find(|p| p.tool == tool).map(|p| (p.version, p.file));
        assert_eq!(n("shop-api", "node"), Some(("24.11.0".into(), "shop-api/.nvmrc".into())));
        assert_eq!(n("shop-web", "node"), Some(("24.22.1".into(), "shop-web/.nvmrc".into())));
        assert_eq!(n("shop-web/apps/site/src", "node"), Some(("24.22.1".into(), "shop-web/.nvmrc".into())));
        assert_eq!(n("plain", "node"), Some(("20.0.0".into(), ".nvmrc".into())), "falls back to the root's");
        assert_eq!(n("tools/script", "python"), Some(("3.12.1".into(), "tools/script/.python-version".into())));
        assert_eq!(n("tools/script", "node"), Some(("20.0.0".into(), ".nvmrc".into())), "each tool on its own");
        let bare = d.join("bare");
        put(&bare, "svc/index.js", "");
        assert!(nearest(&bare, &bare.join("svc")).is_empty(), "the pin above the project is not read");
        // a folder outside the project: only itself
        assert!(nearest(&root, &d.join("bare/svc")).is_empty());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn package_manager_is_the_nearest_yarn_or_pnpm() {
        let d = tmp("pm");
        put(&d, "package.json", "{\"packageManager\": \"pnpm@9.1.0+sha512.abc\"}");
        put(&d, "web/package.json", "{\"packageManager\": \"yarn@4.17.1\"}");
        put(&d, "bun/package.json", "{\"packageManager\": \"bun@1.1.0\"}");
        put(&d, "none/package.json", "{}");
        let pm = |s: &str| package_manager(&d, &d.join(s));
        assert_eq!(pm("web"), Some(("yarn".into(), "4.17.1".into())));
        assert_eq!(pm("none"), Some(("pnpm".into(), "9.1.0".into())));
        assert_eq!(pm("bun"), None);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_version_already_here_is_enough() {
        assert!(satisfied("24.22.1", "24.22.1"));
        assert!(satisfied("24", "24.22.1"));
        assert!(satisfied("24.22", "v24.22.1"));
        assert!(!satisfied("24.11.0", "24.11.1"));
        assert!(!satisfied("24.22.1", "24"));
        assert!(!satisfied("lts", "24.22.1"));
    }

    struct Fake {
        installed: RefCell<Vec<String>>,
        calls: RefCell<Vec<String>>,
        fail: Option<&'static str>,
    }
    impl Fake {
        fn new(installed: &[&str]) -> Fake {
            Fake { installed: RefCell::new(installed.iter().map(|s| s.to_string()).collect()), calls: RefCell::new(vec![]), fail: None }
        }
    }
    impl Mise for Fake {
        fn bin_paths(&self, spec: &str) -> Result<Vec<PathBuf>, String> {
            Ok(if self.installed.borrow().iter().any(|s| s == spec) { vec![PathBuf::from(format!("/mise/{spec}/bin"))] } else { vec![] })
        }
        fn install(&self, spec: &str) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("install {spec}"));
            match self.fail {
                Some(x) => Err(x.into()),
                None => {
                    self.installed.borrow_mut().push(spec.into());
                    Ok(())
                }
            }
        }
    }

    #[test]
    fn two_services_get_two_runtimes_with_a_fake_mise() {
        let m = Fake::new(&["node@24.11.0"]);
        let have = |_: &str| Some("24.11.1".to_string());
        let api = resolve("shop-api", &[pin("node", "24.11.0", "shop-api/.nvmrc")], &have, Some(&m)).unwrap();
        assert_eq!(api.prepend, vec![PathBuf::from("/mise/node@24.11.0/bin")]);
        assert!(m.calls.borrow().is_empty(), "installed already: nothing to install");
        let web = resolve("shop-web", &[pin("node", "24.22.1", "shop-web/.nvmrc")], &have, Some(&m)).unwrap();
        assert_eq!(web.prepend, vec![PathBuf::from("/mise/node@24.22.1/bin")]);
        assert_eq!(*m.calls.borrow(), vec!["install node@24.22.1"], "installed once, first time");
        assert!(web.log[0].contains("installing node 24.22.1 for shop-web (first time)"), "{:?}", web.log);
        let again = resolve("shop-web", &[pin("node", "24.22.1", "shop-web/.nvmrc")], &have, Some(&m)).unwrap();
        assert_eq!(m.calls.borrow().len(), 1, "second start installs nothing");
        assert!(!again.log.iter().any(|l| l.contains("installing")));
        let p = path_with(&web.prepend, &OsString::from(if cfg!(windows) { "C:\\a;C:\\b" } else { "/a:/b" })).unwrap();
        assert!(p.to_string_lossy().starts_with("/mise/node@24.22.1/bin"), "{p:?}");
    }

    #[test]
    fn the_runtime_already_on_path_is_left_alone() {
        let m = Fake::new(&[]);
        let have = |_: &str| Some("24.22.1".to_string());
        let r = resolve("web", &[pin("node", "24.22.1", ".nvmrc"), pin("node", "24", "x")], &have, Some(&m)).unwrap();
        assert_eq!(r, Resolved::default());
        assert!(m.calls.borrow().is_empty());
        assert!(path_with(&r.prepend, &OsString::from("/a")).is_none());
    }

    #[test]
    fn install_failure_is_one_plain_error_with_mises_last_line() {
        let mut m = Fake::new(&[]);
        m.fail = Some("node@99.9.9 not found");
        let e = resolve("web", &[pin("node", "99.9.9", "web/.nvmrc")], &|_| None, Some(&m)).unwrap_err();
        assert_eq!(e, "could not install node 99.9.9 (web/.nvmrc): node@99.9.9 not found");
    }

    #[test]
    fn without_mise_it_starts_as_today_and_says_why() {
        let r = resolve("api", &[pin("node", "24.11.0", "api/.nvmrc")], &|_| Some("24.11.1".into()), None).unwrap();
        assert!(r.prepend.is_empty());
        assert_eq!(r.log.len(), 1);
        assert!(r.log[0].contains("needs node 24.11.0 (api/.nvmrc) but node 24.11.1 is what runs: install mise"), "{}", r.log[0]);
        let r = resolve("api", &[pin("node", "24.11.0", "api/.nvmrc")], &|_| None, None).unwrap();
        assert!(r.log[0].contains("node was not found"));
        assert!(resolve("api", &[], &|_| None, None).unwrap().log.is_empty(), "no pins, no lines");
    }
}
