//! Setup: the tools this computer needs, whether each is here (and which version), and how to install it on this OS.
//! Windows: winget. macOS: Homebrew (casks for apps). Linux: `mise use -g` when mise is here, else the distro's
//! package manager in a terminal window (it asks for the sudo password there), or the tool's official script.
//! Installs run as Forge's own process trees with their output in the log store (project `_setup`, service = tool),
//! so the Setup page streams them. Nothing here installs during tests: the catalogue, the command construction and
//! the version parsing are pure.

use crate::engine::Engine;
use crate::platform;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Log owner of install output (not a real project).
pub const LOG_PROJECT: &str = "_setup";

#[derive(Debug)]
pub struct Tool {
    pub id: &'static str,
    pub name: &'static str,
    pub why: &'static str,
    /// Executables that mean it's installed (first found wins).
    pub bins: &'static [&'static str],
    pub version_args: &'static [&'static str],
    pub winget: Option<&'static str>,
    pub brew: Option<&'static str>,
    pub cask: bool,
    /// `mise use -g <this>`.
    pub mise: Option<&'static str>,
    pub apt: Option<&'static str>,
    pub dnf: Option<&'static str>,
    pub pacman: Option<&'static str>,
    /// The official install script (Linux / macOS), run in a terminal window.
    pub script: Option<&'static str>,
    pub script_sudo: bool,
    /// `uv tool install <this>` (Python CLIs: no admin, every OS).
    pub uv_tool: Option<&'static str>,
    pub link: &'static str,
    /// On the Setup page (the rest serve project requirements only).
    pub listed: bool,
}

const fn tool(id: &'static str, name: &'static str, why: &'static str, bins: &'static [&'static str]) -> Tool {
    Tool {
        id,
        name,
        why,
        bins,
        version_args: &["--version"],
        winget: None,
        brew: None,
        cask: false,
        mise: None,
        apt: None,
        dnf: None,
        pacman: None,
        script: None,
        script_sudo: false,
        uv_tool: None,
        link: "",
        listed: true,
    }
}

pub const TOOLS: &[Tool] = &[
    Tool { winget: Some("Git.Git"), brew: Some("git"), apt: Some("git"), dnf: Some("git"), pacman: Some("git"), link: "https://git-scm.com/downloads", ..tool("git", "Git", "every project; first commits of new repos", &["git"]) },
    Tool { winget: Some("GitHub.cli"), brew: Some("gh"), mise: Some("gh"), apt: Some("gh"), dnf: Some("gh"), pacman: Some("github-cli"), link: "https://cli.github.com", ..tool("gh", "GitHub CLI", "GitHub from the terminal (keys, repos)", &["gh"]) },
    Tool { winget: Some("Docker.DockerDesktop"), brew: Some("docker"), cask: true, apt: Some("docker.io"), dnf: Some("moby-engine"), pacman: Some("docker"), link: "https://docs.docker.com/get-started/get-docker/", ..tool("docker", "Docker", "databases and queues (Postgres, Valkey, ...), started on demand", &["docker", "podman"]) },
    Tool { winget: Some("OpenJS.NodeJS.LTS"), brew: Some("node"), mise: Some("node@lts"), apt: Some("nodejs npm"), dnf: Some("nodejs npm"), pacman: Some("nodejs npm"), link: "https://nodejs.org/en/download", ..tool("node", "Node.js", "JavaScript and TypeScript projects", &["node"]) },
    Tool { winget: Some("Python.Python.3.13"), brew: Some("python"), mise: Some("python@3.13"), apt: Some("python3 python3-pip python3-venv"), dnf: Some("python3 python3-pip"), pacman: Some("python python-pip"), link: "https://www.python.org/downloads/", ..tool("python", "Python", "Python projects", &["python3", "python", "py"]) },
    Tool { winget: Some("astral-sh.uv"), brew: Some("uv"), mise: Some("uv"), dnf: Some("uv"), pacman: Some("uv"), script: Some("curl -LsSf https://astral.sh/uv/install.sh | sh"), link: "https://docs.astral.sh/uv/getting-started/installation/", ..tool("uv", "uv", "runs Python projects and Python CLIs (Copier)", &["uv"]) },
    Tool { version_args: &["version"], winget: Some("GoLang.Go"), brew: Some("go"), mise: Some("go"), apt: Some("golang-go"), dnf: Some("golang"), pacman: Some("go"), link: "https://go.dev/dl/", ..tool("go", "Go", "Go projects", &["go"]) },
    Tool { winget: Some("Rustlang.Rustup"), brew: Some("rust"), mise: Some("rust"), apt: Some("rustc cargo"), dnf: Some("rust cargo"), pacman: Some("rustup"), script: Some("curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y"), link: "https://rustup.rs", ..tool("rust", "Rust", "Rust projects (cargo)", &["cargo", "rustc"]) },
    Tool { winget: Some("jdx.mise"), brew: Some("mise"), pacman: Some("mise"), script: Some("curl https://mise.run | sh"), link: "https://mise.jdx.dev/installing-mise.html", ..tool("mise", "mise", "installs runtimes per project without admin rights", &["mise"]) },
    Tool { winget: Some("ZedIndustries.Zed"), brew: Some("zed"), cask: true, pacman: Some("zed"), script: Some("curl -f https://zed.dev/install.sh | sh"), link: "https://zed.dev/download", ..tool("zed", "Zed", "Open in editor", &["zed", "zeditor"]) },
    Tool { version_args: &["version"], brew: Some("syft"), mise: Some("syft"), script: Some("curl -sSfL https://raw.githubusercontent.com/anchore/syft/main/install.sh | sh -s -- -b /usr/local/bin"), script_sudo: true, link: "https://github.com/anchore/syft#installation", ..tool("syft", "Syft", "a project's libraries and their licences", &["syft"]) },
    Tool { brew: Some("osv-scanner"), mise: Some("osv-scanner"), link: "https://google.github.io/osv-scanner/installation/", ..tool("osv-scanner", "osv-scanner", "known vulnerabilities in dependencies", &["osv-scanner"]) },
    Tool { version_args: &["-v"], brew: Some("nginx"), apt: Some("nginx"), dnf: Some("nginx"), pacman: Some("nginx"), link: "https://nginx.org/en/download.html", ..tool("nginx", "nginx", "a gateway in front of several services", &["nginx"]) },
    Tool { winget: Some("Amazon.AWSCLI"), brew: Some("awscli"), mise: Some("aws-cli"), apt: Some("awscli"), dnf: Some("awscli2"), pacman: Some("aws-cli-v2"), link: "https://aws.amazon.com/cli/", ..tool("aws", "AWS CLI", "AWS logins and Session Manager tunnels", &["aws"]) },
    Tool { winget: Some("Amazon.SessionManagerPlugin"), brew: Some("session-manager-plugin"), cask: true, link: "https://docs.aws.amazon.com/systems-manager/latest/userguide/session-manager-working-with-install-plugin.html", ..tool("session-manager-plugin", "AWS Session Manager plugin", "tunnels to databases behind a bastion", &["session-manager-plugin"]) },
    Tool { version_args: &["version"], winget: Some("tailscale.tailscale"), brew: Some("tailscale"), cask: true, pacman: Some("tailscale"), script: Some("curl -fsSL https://tailscale.com/install.sh | sh"), script_sudo: true, link: "https://tailscale.com/download", ..tool("tailscale", "Tailscale", "sharing on your tailnet, other machines", &["tailscale"]) },
    Tool { version_args: &["version"], winget: Some("Google.PlatformTools"), brew: Some("android-platform-tools"), cask: true, apt: Some("adb"), dnf: Some("android-tools"), pacman: Some("android-tools"), link: "https://developer.android.com/tools/releases/platform-tools", ..tool("adb", "Android platform tools (adb)", "Android devices and emulators", &["adb"]) },
    Tool { brew: Some("copier"), uv_tool: Some("copier"), link: "https://copier.readthedocs.io/en/stable/#installation", ..tool("copier", "Copier", "new projects from templates that can take template updates later", &["copier"]) },
    // Runtimes and tools projects ask for (requirements); not on the Setup page.
    Tool { listed: false, winget: Some("pnpm.pnpm"), brew: Some("pnpm"), mise: Some("pnpm"), link: "https://pnpm.io/installation", ..tool("pnpm", "pnpm", "Node package manager", &["pnpm"]) },
    Tool { listed: false, brew: Some("yarn"), mise: Some("yarn"), apt: Some("yarnpkg"), pacman: Some("yarn"), link: "https://yarnpkg.com/getting-started/install", ..tool("yarn", "Yarn", "Node package manager", &["yarn"]) },
    Tool { listed: false, winget: Some("Oven-sh.Bun"), brew: Some("oven-sh/bun/bun"), mise: Some("bun"), script: Some("curl -fsSL https://bun.sh/install | bash"), link: "https://bun.sh", ..tool("bun", "Bun", "JavaScript runtime", &["bun"]) },
    Tool { listed: false, winget: Some("DenoLand.Deno"), brew: Some("deno"), mise: Some("deno"), link: "https://deno.com", ..tool("deno", "Deno", "JavaScript runtime", &["deno"]) },
    Tool { listed: false, winget: Some("RubyInstallerTeam.RubyWithDevKit.3.3"), brew: Some("ruby"), mise: Some("ruby"), apt: Some("ruby-full"), dnf: Some("ruby ruby-devel"), pacman: Some("ruby"), link: "https://www.ruby-lang.org/en/downloads/", ..tool("ruby", "Ruby", "Ruby projects", &["ruby"]) },
    Tool { listed: false, version_args: &["-version"], winget: Some("EclipseAdoptium.Temurin.21.JDK"), brew: Some("openjdk@21"), mise: Some("java@21"), apt: Some("openjdk-21-jdk"), dnf: Some("java-21-openjdk-devel"), pacman: Some("jdk21-openjdk"), link: "https://adoptium.net", ..tool("java", "Java (JDK)", "Java and Kotlin projects", &["java"]) },
    Tool { listed: false, brew: Some("maven"), mise: Some("maven"), apt: Some("maven"), dnf: Some("maven"), pacman: Some("maven"), link: "https://maven.apache.org/download.cgi", ..tool("maven", "Maven", "Java builds", &["mvn"]) },
    Tool { listed: false, brew: Some("php"), apt: Some("php-cli"), dnf: Some("php-cli"), pacman: Some("php"), link: "https://www.php.net/downloads", ..tool("php", "PHP", "PHP projects", &["php"]) },
    Tool { listed: false, brew: Some("composer"), apt: Some("composer"), dnf: Some("composer"), pacman: Some("composer"), link: "https://getcomposer.org/download/", ..tool("composer", "Composer", "PHP dependencies", &["composer"]) },
    Tool { listed: false, brew: Some("elixir"), mise: Some("elixir"), apt: Some("elixir"), dnf: Some("elixir"), pacman: Some("elixir"), link: "https://elixir-lang.org/install.html", ..tool("elixir", "Elixir", "Elixir projects", &["elixir"]) },
    Tool { listed: false, version_args: &["-noshell", "-eval", "io:fwrite(\"~s~n\", [erlang:system_info(otp_release)]), halt()."], brew: Some("erlang"), mise: Some("erlang"), apt: Some("erlang"), dnf: Some("erlang"), pacman: Some("erlang"), link: "https://www.erlang.org/downloads", ..tool("erlang", "Erlang/OTP", "Elixir and Erlang projects", &["erl"]) },
    Tool { listed: false, winget: Some("Microsoft.DotNet.SDK.9"), brew: Some("dotnet"), cask: true, mise: Some("dotnet"), apt: Some("dotnet-sdk-9.0"), dnf: Some("dotnet-sdk-9.0"), pacman: Some("dotnet-sdk"), link: "https://dotnet.microsoft.com/download", ..tool("dotnet", ".NET SDK", ".NET projects", &["dotnet"]) },
    Tool { listed: false, brew: Some("flutter"), cask: true, mise: Some("flutter"), link: "https://docs.flutter.dev/get-started/install", ..tool("flutter", "Flutter", "Flutter apps", &["flutter"]) },
    Tool { listed: false, brew: Some("poetry"), uv_tool: Some("poetry"), link: "https://python-poetry.org/docs/#installation", ..tool("poetry", "Poetry", "Python dependencies", &["poetry"]) },
];

pub fn get(id: &str) -> Option<&'static Tool> {
    let id = match id {
        "nodejs" => "node",
        "python3" => "python",
        "golang" => "go",
        "cargo" | "rustc" => "rust",
        "mvn" => "maven",
        "jdk" => "java",
        "podman" => "docker",
        "aws-cli" | "awscli" => "aws",
        "zeditor" => "zed",
        "erl" => "erlang",
        x => x,
    };
    TOOLS.iter().find(|t| t.id == id)
}

// what this computer is ------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Windows,
    Macos,
    Linux,
}

pub fn os() -> Os {
    if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Macos
    } else {
        Os::Linux
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Pm {
    Apt,
    Dnf,
    Pacman,
    Zypper,
    Apk,
}

impl Pm {
    /// The command that installs packages (without them), as typed in a terminal.
    pub fn install_prefix(self) -> &'static str {
        match self {
            Pm::Apt => "sudo apt-get install -y",
            Pm::Dnf => "sudo dnf install -y",
            Pm::Pacman => "sudo pacman -S --needed --noconfirm",
            Pm::Zypper => "sudo zypper install -y",
            Pm::Apk => "sudo apk add",
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Pm::Apt => "apt",
            Pm::Dnf => "dnf",
            Pm::Pacman => "pacman",
            Pm::Zypper => "zypper",
            Pm::Apk => "apk",
        }
    }
}

/// The Linux distro's package manager (by what's on PATH; Debian/Ubuntu first).
pub fn package_manager() -> Option<Pm> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    [("apt-get", Pm::Apt), ("dnf", Pm::Dnf), ("pacman", Pm::Pacman), ("zypper", Pm::Zypper), ("apk", Pm::Apk)].into_iter().find(|(b, _)| platform::which(b).is_some()).map(|x| x.1)
}

/// `PRETTY_NAME` of /etc/os-release (Linux only), or the OS name.
pub fn distro() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(t) = std::fs::read_to_string("/etc/os-release")
            && let Some(l) = t.lines().find(|l| l.starts_with("PRETTY_NAME="))
        {
            return l["PRETTY_NAME=".len()..].trim_matches('"').to_string();
        }
        "Linux".into()
    }
    #[cfg(not(target_os = "linux"))]
    {
        if cfg!(windows) { "Windows".into() } else { "macOS".into() }
    }
}

// install options --------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Plan {
    /// Runs here without a window; output streams into the log.
    Run { label: String, argv: Vec<String> },
    /// Typed into a terminal window Forge opens (sudo asks for the password there).
    Terminal { label: String, line: String, sudo: bool },
    /// A download page.
    Link { label: String, url: String },
}

impl Plan {
    pub fn label(&self) -> &str {
        match self {
            Plan::Run { label, .. } | Plan::Terminal { label, .. } | Plan::Link { label, .. } => label,
        }
    }
    /// What it does, as one line (shown before you press it).
    pub fn text(&self) -> String {
        match self {
            Plan::Run { argv, .. } => argv.join(" "),
            Plan::Terminal { line, .. } => line.clone(),
            Plan::Link { url, .. } => url.clone(),
        }
    }
}

pub fn winget_argv(id: &str) -> Vec<String> {
    ["winget", "install", "--id", id, "-e", "--silent", "--accept-package-agreements", "--accept-source-agreements"].iter().map(|s| s.to_string()).collect()
}

pub fn brew_argv(name: &str, cask: bool) -> Vec<String> {
    let mut v = vec!["brew".to_string(), "install".into()];
    if cask {
        v.push("--cask".into());
    }
    v.push(name.into());
    v
}

pub fn mise_argv(spec: &str) -> Vec<String> {
    vec!["mise".into(), "use".into(), "-g".into(), spec.into()]
}

fn pm_package(t: &Tool, pm: Pm) -> Option<&'static str> {
    match pm {
        Pm::Apt => t.apt,
        Pm::Dnf => t.dnf,
        Pm::Pacman => t.pacman,
        Pm::Zypper | Pm::Apk => None,
    }
}

/// How to get `t` here, best first. `have` says whether a program is on PATH (winget, brew, mise, uv).
/// `spec` overrides the mise spec (a project's version: `node@20`).
pub fn plans(t: &Tool, os: Os, pm: Option<Pm>, have: &dyn Fn(&str) -> bool, spec: Option<&str>) -> Vec<Plan> {
    let mut out = vec![];
    let mise_spec = spec.map(String::from).or(t.mise.map(String::from));
    let mise = |out: &mut Vec<Plan>| {
        if let Some(s) = &mise_spec
            && have("mise")
        {
            out.push(Plan::Run { label: format!("mise ({s}, no admin)"), argv: mise_argv(s) });
        }
    };
    let uv = |out: &mut Vec<Plan>| {
        if let Some(u) = t.uv_tool
            && have("uv")
        {
            out.push(Plan::Run { label: "uv tool (no admin)".into(), argv: vec!["uv".into(), "tool".into(), "install".into(), u.into()] });
        }
    };
    match os {
        Os::Windows => {
            if let Some(id) = t.winget
                && have("winget")
            {
                out.push(Plan::Run { label: format!("winget ({id})"), argv: winget_argv(id) });
            }
            uv(&mut out);
            mise(&mut out);
        }
        Os::Macos => {
            if let Some(b) = t.brew
                && have("brew")
            {
                out.push(Plan::Run { label: format!("Homebrew ({b}{})", if t.cask { ", app" } else { "" }), argv: brew_argv(b, t.cask) });
            }
            uv(&mut out);
            mise(&mut out);
            if let Some(s) = t.script {
                out.push(Plan::Terminal { label: "Official script (in a terminal)".into(), line: s.into(), sudo: t.script_sudo });
            }
            if !have("brew") && t.brew.is_some() {
                out.push(Plan::Link { label: "Install Homebrew first".into(), url: "https://brew.sh".into() });
            }
        }
        Os::Linux => {
            mise(&mut out);
            uv(&mut out);
            if let Some(pm) = pm
                && let Some(pkg) = pm_package(t, pm)
            {
                out.push(Plan::Terminal { label: format!("{} (asks for your password)", pm.name()), line: format!("{} {pkg}", pm.install_prefix()), sudo: true });
            }
            if let Some(s) = t.script {
                out.push(Plan::Terminal { label: "Official script (in a terminal)".into(), line: s.into(), sudo: t.script_sudo });
            }
        }
    }
    if !t.link.is_empty() {
        out.push(Plan::Link { label: "Download page".into(), url: t.link.into() });
    }
    out
}

/// One terminal line for several packages of the same manager (`sudo apt-get install -y a b c`).
pub fn combined_line(pm: Pm, pkgs: &[&str]) -> Option<String> {
    let mut all: Vec<&str> = pkgs.iter().flat_map(|p| p.split_whitespace()).collect();
    all.sort();
    all.dedup();
    (!all.is_empty()).then(|| format!("{} {}", pm.install_prefix(), all.join(" ")))
}

// detection --------------------------------------------------------------------------------------------------------------

/// The first version-looking token: `v22.11.0` -> 22.11.0, `go version go1.23.2` -> 1.23.2, `nginx/1.24.0` -> 1.24.0.
pub fn parse_version(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i].is_ascii_digit() && (i == 0 || !b[i - 1].is_ascii_digit()) {
            let mut j = i;
            let mut dots = 0;
            while j < b.len() && (b[j].is_ascii_digit() || (b[j] == b'.' && j + 1 < b.len() && b[j + 1].is_ascii_digit() && dots < 3)) {
                if b[j] == b'.' {
                    dots += 1;
                }
                j += 1;
            }
            if dots >= 1 {
                return Some(text[i..j].to_string());
            }
            i = j;
        } else {
            i += 1;
        }
    }
    // `26` (Erlang's OTP release): a lone number on its own line.
    text.lines().map(str::trim).find(|l| !l.is_empty() && l.len() <= 4 && l.bytes().all(|c| c.is_ascii_digit())).map(String::from)
}

fn learned() -> &'static Mutex<Vec<PathBuf>> {
    static L: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
    L.get_or_init(Default::default)
}

/// A folder a login shell found a tool in (an agent's install): Forge looks there too from now on.
pub fn learn_dir(d: &std::path::Path) {
    let mut g = learned().lock().unwrap();
    if !g.iter().any(|x| x == d) {
        g.push(d.to_path_buf());
    }
}

/// Folders tools land in that a desktop-started Forge may not have on PATH yet.
pub(crate) fn extra_dirs() -> Vec<PathBuf> {
    let h = platform::home();
    // ~/.local/bin: uv, pipx, Claude Code's installer; Homebrew and /usr/local/bin: where agents' installs land.
    let mut v = vec![h.join(".cargo").join("bin"), h.join(".local").join("bin")];
    if cfg!(target_os = "macos") {
        v.push(PathBuf::from("/opt/homebrew/bin"));
    }
    if cfg!(unix) {
        v.push(PathBuf::from("/usr/local/bin"));
    }
    if let Some(d) = std::env::var_os("MISE_DATA_DIR") {
        v.push(PathBuf::from(d).join("shims"));
    } else if cfg!(windows) {
        if let Some(d) = dirs::data_local_dir() {
            v.push(d.join("mise").join("shims"));
        }
    } else {
        v.push(h.join(".local").join("share").join("mise").join("shims"));
    }
    v.extend(learned().lock().unwrap().iter().cloned());
    v
}

/// Where a program is: PATH first, then the tool folders above.
pub fn find(bin: &str) -> Option<PathBuf> {
    platform::which(bin).or_else(|| {
        let exts: &[&str] = if cfg!(windows) { &[".exe", ".cmd", ".bat", ""] } else { &[""] };
        extra_dirs().into_iter().flat_map(|d| exts.iter().map(move |e| d.join(format!("{bin}{e}")))).find(|p| p.is_file())
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct Found {
    pub installed: bool,
    pub version: Option<String>,
    pub path: Option<String>,
}

pub fn detect(t: &Tool) -> Found {
    let Some(path) = t.bins.iter().find_map(|b| find(b)) else {
        return Found { installed: false, version: None, path: None };
    };
    let mut c = Command::new(&path);
    c.args(t.version_args);
    let version = crate::supervisor::run_capture(&mut c, Duration::from_secs(10)).ok().and_then(|(_, out)| parse_version(&out));
    Found { installed: true, version, path: Some(path.to_string_lossy().into_owned()) }
}

type Cache = Mutex<Option<(Instant, HashMap<&'static str, Found>)>>;

fn cache() -> &'static Cache {
    static C: OnceLock<Cache> = OnceLock::new();
    C.get_or_init(Default::default)
}

pub fn forget() {
    *cache().lock().unwrap() = None;
}

/// Every tool's state, probed in parallel and kept a minute.
pub fn detect_all(fresh: bool) -> HashMap<&'static str, Found> {
    if !fresh && let Some((at, m)) = cache().lock().unwrap().as_ref()
        && at.elapsed() < Duration::from_secs(60)
    {
        return m.clone();
    }
    let handles: Vec<_> = TOOLS.iter().map(|t| (t.id, std::thread::spawn(move || detect(t)))).collect();
    let m: HashMap<&'static str, Found> = handles.into_iter().map(|(id, h)| (id, h.join().unwrap_or(Found { installed: false, version: None, path: None }))).collect();
    *cache().lock().unwrap() = Some((Instant::now(), m.clone()));
    m
}

fn have(bin: &str) -> bool {
    find(bin).is_some()
}

pub fn plans_here(t: &Tool, spec: Option<&str>) -> Vec<Plan> {
    plans(t, os(), package_manager(), &have, spec)
}

// the Setup page's data --------------------------------------------------------------------------------------------------

fn skipped(e: &Engine) -> Vec<String> {
    e.store.setting("setup").and_then(|v| serde_json::from_value(v["skipped"].clone()).ok()).unwrap_or_default()
}

/// What Forge itself always uses (counted as needed even before any project asks).
pub const CORE: &[&str] = &["git"];

/// Which tools the projects need (from their last requirement checks), with what a project wants that isn't here
/// ("shop-api needs >=3.11", with the project and requirement id an agent gets). Tools nothing needs are optional:
/// no warning badge for them.
pub fn needed(e: &Engine) -> BTreeMap<&'static str, Vec<Value>> {
    let mut out: BTreeMap<&'static str, Vec<Value>> = CORE.iter().map(|id| (*id, vec![])).collect();
    for p in e.store.projects() {
        let Some((reqs, _)) = super::preflight::cached(e, &p.id) else { continue };
        for r in reqs {
            let t = match r.kind.as_str() {
                "service" => get("docker"),
                "runtime" | "tool" => get(&r.name),
                _ => None,
            };
            let Some(t) = t else { continue };
            let notes = out.entry(t.id).or_default();
            if r.status == "wrong-version"
                && let Some(v) = &r.version
            {
                notes.push(json!({"text": format!("{} needs {v}", p.name), "project": p.id, "id": r.id}));
            }
        }
    }
    out
}

pub fn view(e: &Engine, fresh: bool) -> Value {
    let found = detect_all(fresh);
    let skip = skipped(e);
    let jobs = jobs_json();
    let need = needed(e);
    let pieces: Vec<Value> = TOOLS
        .iter()
        .filter(|t| t.listed)
        .map(|t| {
            let f = found.get(t.id).cloned().unwrap_or(Found { installed: false, version: None, path: None });
            json!({
                "id": t.id, "name": t.name, "why": t.why, "installed": f.installed, "version": f.version, "path": f.path,
                "skipped": skip.iter().any(|s| s == t.id), "options": plans_here(t, None), "job": jobs.get(t.id),
                "agent": super::agent::job(t.id),
                // Nothing here needs it (or it's never Forge's to install, like Tailscale): grey "optional", no badge.
                "optional": !need.contains_key(t.id) || super::agent::NEVER.contains(&t.id),
                "never": super::agent::NEVER.contains(&t.id),
                "link": t.link,
                "wants": need.get(t.id).cloned().unwrap_or_default(),
            })
        })
        .collect();
    let missing = pieces.iter().filter(|p| p["installed"] == false && p["skipped"] == false && p["optional"] == false).count();
    json!({
        "os": os(), "distro": distro(), "arch": std::env::consts::ARCH, "packageManager": package_manager(),
        "pieces": pieces, "missing": missing, "jobs": jobs, "agents": super::agent::summary(e), "completedAt": e.store.setting("setup").and_then(|v| v.get("completedAt").cloned()),
    })
}

pub fn set_skipped(e: &Engine, id: &str, skip: bool) -> Result<Value, String> {
    get(id).ok_or_else(|| format!("no tool {id}"))?;
    let mut st = e.store.setting("setup").unwrap_or(json!({}));
    let mut list = skipped(e);
    list.retain(|x| x != id);
    if skip {
        list.push(id.into());
    }
    st["skipped"] = json!(list);
    e.store.set_setting("setup", &st)?;
    e.store.add_event("setup.skip", None, Some(id), &format!("{} {id} in Setup", if skip { "Switched off" } else { "Switched on" }));
    e.bump();
    Ok(st)
}

// install jobs -----------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct Job {
    pub tool: String,
    pub label: String,
    pub command: String,
    /// running | done | failed | terminal (finish it in the window) | opened (a download page) | cancelled
    pub state: String,
    pub code: Option<i32>,
    pub started: u64,
    pub ended: Option<u64>,
}

type Trees = HashMap<String, Arc<Mutex<Option<platform::Tree>>>>;

fn jobs() -> &'static Mutex<BTreeMap<String, Job>> {
    static J: OnceLock<Mutex<BTreeMap<String, Job>>> = OnceLock::new();
    J.get_or_init(Default::default)
}

fn trees() -> &'static Mutex<Trees> {
    static T: OnceLock<Mutex<Trees>> = OnceLock::new();
    T.get_or_init(Default::default)
}

pub fn jobs_json() -> BTreeMap<String, Job> {
    jobs().lock().unwrap().clone()
}

pub fn job(key: &str) -> Option<Job> {
    jobs().lock().unwrap().get(key).cloned()
}

fn set_job(e: &Engine, key: &str, j: Job) {
    jobs().lock().unwrap().insert(key.into(), j);
    e.bump();
}

fn finish_job(e: &Engine, key: &str, state: &str, code: Option<i32>) {
    if let Some(j) = jobs().lock().unwrap().get_mut(key) {
        j.state = state.into();
        j.code = code;
        j.ended = Some(crate::logs::now_ms());
    }
    e.bump();
}

pub fn put_job(e: &Engine, key: &str, j: Job) {
    set_job(e, key, j);
}

pub fn end_job(e: &Engine, key: &str, state: &str, code: Option<i32>) {
    finish_job(e, key, state, code);
}

pub fn is_running(key: &str) -> bool {
    jobs().lock().unwrap().get(key).is_some_and(|j| j.state == "running")
}

/// Runs `cmd` as a process tree, its lines into the log as (`log_project`, `log_service`); blocks until it ends.
/// Returns the exit code. `key` names the job (cancel stops it).
pub fn run_streamed(e: &Engine, key: &str, log_project: &str, log_service: &str, mut cmd: Command) -> Result<i32, String> {
    let mut tree = platform::spawn_tree({
        cmd.env("NO_COLOR", "1").env("FORCE_COLOR", "0").env("CI", "1");
        cmd
    })
    .map_err(|x| format!("could not start: {x}"))?;
    let out = tree.child.stdout.take();
    let err = tree.child.stderr.take();
    let pump = |r: Option<Box<dyn Read + Send>>, stderr: bool| {
        let (logs, p, s) = (e.logs.clone(), log_project.to_string(), log_service.to_string());
        r.map(|r| {
            std::thread::spawn(move || {
                for line in BufReader::new(r).split(b'\n').map_while(Result::ok) {
                    let t = String::from_utf8_lossy(&line);
                    // winget and brew draw progress with carriage returns: keep the last frame.
                    let t = t.rsplit('\r').find(|x| !x.trim().is_empty()).unwrap_or("");
                    if !t.trim().is_empty() {
                        logs.push(&p, &s, t, stderr);
                    }
                }
            })
        })
    };
    let h1 = pump(out.map(|x| Box::new(x) as Box<dyn Read + Send>), false);
    let h2 = pump(err.map(|x| Box::new(x) as Box<dyn Read + Send>), true);
    let slot = Arc::new(Mutex::new(Some(tree)));
    trees().lock().unwrap().insert(key.into(), slot.clone());
    let code = loop {
        {
            let mut g = slot.lock().unwrap();
            match g.as_mut() {
                None => break -2, // cancelled
                Some(t) => {
                    if let Ok(Some(st)) = t.child.try_wait() {
                        break st.code().unwrap_or(-1);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    trees().lock().unwrap().remove(key);
    for h in [h1, h2].into_iter().flatten() {
        let _ = h.join();
    }
    Ok(code)
}

pub fn cancel(e: &Engine, key: &str) -> bool {
    let slot = trees().lock().unwrap().get(key).cloned();
    if let Some(slot) = slot {
        if let Some(mut t) = slot.lock().unwrap().take() {
            t.stop(Duration::from_secs(3));
        }
        finish_job(e, key, "cancelled", None);
        return true;
    }
    false
}

fn program(argv0: &str) -> Result<PathBuf, String> {
    find(argv0).ok_or_else(|| format!("{argv0} is not on this computer"))
}

/// Can sudo run without a password right now (then a package install needs no window)?
fn sudo_ready() -> bool {
    !cfg!(windows)
        && platform::which("sudo").is_some()
        && crate::supervisor::run_capture(Command::new("sudo").args(["-n", "true"]), Duration::from_secs(5)).map(|(c, _)| c == 0).unwrap_or(false)
}

/// Starts one install (in the background). `key` is the job's name: the tool id for Setup installs.
pub fn start_plan(e: &Engine, key: &str, tool_name: &str, plan: Plan) -> Result<Job, String> {
    if is_running(key) {
        return Err(format!("{tool_name} is being installed already"));
    }
    let mut job = Job { tool: key.into(), label: plan.label().into(), command: plan.text(), state: "running".into(), code: None, started: crate::logs::now_ms(), ended: None };
    e.logs.push(LOG_PROJECT, key, &format!("[forge] {}: {}", plan.label(), plan.text()), false);
    match plan {
        Plan::Link { url, .. } => {
            platform::open(&url).map_err(|x| x.to_string())?;
            job.state = "opened".into();
            job.ended = Some(job.started);
            set_job(e, key, job.clone());
            Ok(job)
        }
        Plan::Terminal { line, sudo, .. } => {
            if sudo && sudo_ready() {
                let headless = line.replacen("sudo ", "sudo -n ", 1);
                return start_cmd(e, key, tool_name, job, platform::shell(&headless));
            }
            open_terminal_with(&e.data.join("agent"), &line).map_err(|x| format!("could not open a terminal: {x}. Run it yourself: {line}"))?;
            e.logs.push(LOG_PROJECT, key, "[forge] opened a terminal window: finish there (it may ask for your password), then press Check again", false);
            job.state = "terminal".into();
            set_job(e, key, job.clone());
            Ok(job)
        }
        Plan::Run { argv, .. } => {
            let mut c = Command::new(program(&argv[0])?);
            c.args(&argv[1..]);
            if argv[0] == "brew" {
                c.env("HOMEBREW_NO_AUTO_UPDATE", "1").env("NONINTERACTIVE", "1");
            }
            start_cmd(e, key, tool_name, job, c)
        }
    }
}

fn start_cmd(e: &Engine, key: &str, tool_name: &str, job: Job, mut c: Command) -> Result<Job, String> {
    c.current_dir(platform::home());
    set_job(e, key, job.clone());
    let (me, k, name) = (e.clone(), key.to_string(), tool_name.to_string());
    std::thread::spawn(move || {
        let r = run_streamed(&me, &k, LOG_PROJECT, &k, c);
        let cancelled = job_state(&k).as_deref() == Some("cancelled");
        forget();
        match r {
            _ if cancelled => {}
            Ok(0) => {
                me.logs.push(LOG_PROJECT, &k, "[forge] installed", false);
                me.store.add_event("setup.installed", None, Some(&k), &format!("Installed {name}"));
                finish_job(&me, &k, "done", Some(0));
            }
            Ok(code) => {
                me.logs.push(LOG_PROJECT, &k, &format!("[forge] the installer exited with code {code}"), true);
                me.store.add_event("setup.install-failed", None, Some(&k), &format!("Installing {name} failed (exit {code})"));
                finish_job(&me, &k, "failed", Some(code));
            }
            Err(x) => {
                me.logs.push(LOG_PROJECT, &k, &format!("[forge] {x}"), true);
                finish_job(&me, &k, "failed", None);
            }
        }
    });
    Ok(job)
}

fn job_state(key: &str) -> Option<String> {
    jobs().lock().unwrap().get(key).map(|j| j.state.clone())
}

/// Installs a Setup tool with its option `n` (default: the first).
pub fn install(e: &Engine, id: &str, n: usize, spec: Option<&str>) -> Result<Job, String> {
    let t = get(id).ok_or_else(|| format!("Forge doesn't know how to install {id}"))?;
    let ps = plans_here(t, spec);
    let p = ps.get(n).cloned().ok_or_else(|| format!("no way to install {} on this computer: see {}", t.name, t.link))?;
    start_plan(e, t.id, t.name, p)
}

/// Every missing, not switched-off tool: headless installs one after another (installers lock each other), the
/// package-manager ones as one terminal line.
pub fn install_missing(e: &Engine) -> Result<Value, String> {
    let found = detect_all(true);
    let skip = skipped(e);
    // Only what the projects need, and never Tailscale (the person's remote link: Forge doesn't touch it).
    let need = needed(e);
    let missing: Vec<&'static Tool> = TOOLS
        .iter()
        .filter(|t| t.listed && need.contains_key(t.id) && !super::agent::NEVER.contains(&t.id) && !found.get(t.id).is_some_and(|f| f.installed) && !skip.iter().any(|s| s == t.id))
        .collect();
    let mut queued = vec![];
    let mut pkgs: Vec<&str> = vec![];
    let mut manual = vec![];
    let mut runs: Vec<(&'static Tool, Plan)> = vec![];
    let pm = package_manager();
    for t in missing {
        match plans_here(t, None).into_iter().next() {
            Some(p @ Plan::Run { .. }) => runs.push((t, p)),
            Some(Plan::Terminal { sudo: true, .. }) if pm.and_then(|m| pm_package(t, m)).is_some() => pkgs.push(pm.and_then(|m| pm_package(t, m)).unwrap()),
            Some(p) => manual.push(json!({"id": t.id, "how": p})),
            None => manual.push(json!({"id": t.id, "how": t.link})),
        }
    }
    for (t, p) in &runs {
        queued.push(t.id);
        set_job(e, t.id, Job { tool: t.id.into(), label: p.label().into(), command: p.text(), state: "queued".into(), code: None, started: crate::logs::now_ms(), ended: None });
    }
    let me = e.clone();
    std::thread::spawn(move || {
        for (t, p) in runs {
            jobs().lock().unwrap().remove(t.id);
            if start_plan(&me, t.id, t.name, p).is_ok() {
                while is_running(t.id) {
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        }
    });
    let terminal = match (pm, combined_line_opt(pm, &pkgs)) {
        (Some(_), Some(line)) => {
            let key = "_packages";
            start_plan(e, key, "system packages", Plan::Terminal { label: "system packages".into(), line: line.clone(), sudo: true })?;
            Some(line)
        }
        _ => None,
    };
    Ok(json!({"queued": queued, "terminal": terminal, "manual": manual}))
}

fn combined_line_opt(pm: Option<Pm>, pkgs: &[&str]) -> Option<String> {
    pm.and_then(|m| combined_line(m, pkgs))
}

/// A terminal window that runs `line` and stays open. The line goes into a script in `dir` (Forge's agent folder), run
/// through `platform::open_terminal_script`, which also reaches the Windows desktop from inside WSL.
pub fn open_terminal_with(dir: &std::path::Path, line: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let stamp = crate::logs::now_ms();
    let script = if cfg!(windows) {
        let p = dir.join(format!("setup-{stamp}.cmd"));
        std::fs::write(&p, format!("@echo off\r\n{line}\r\necho.\r\necho Forge: done here. Close this window and press Check again.\r\npause\r\n"))?;
        p
    } else {
        let p = dir.join(format!("setup-{stamp}.sh"));
        std::fs::write(&p, format!("#!/bin/sh\n{line}\necho\necho 'Forge: done here. Close this window and press Check again.'\nread _forge_wait\n"))?;
        p
    };
    platform::open_terminal_script(&platform::home(), "Forge setup", &script)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue() {
        let mut ids: Vec<&str> = TOOLS.iter().map(|t| t.id).collect();
        let n = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), n, "duplicate tool ids");
        for id in ["git", "gh", "docker", "node", "python", "uv", "go", "rust", "mise", "zed", "syft", "osv-scanner", "nginx", "aws", "session-manager-plugin", "tailscale", "adb", "copier"] {
            let t = get(id).unwrap_or_else(|| panic!("{id} missing"));
            assert!(t.listed && !t.bins.is_empty() && !t.link.is_empty(), "{id}");
        }
        assert_eq!(get("cargo").unwrap().id, "rust");
        assert_eq!(get("podman").unwrap().id, "docker");
        // every listed tool has some way in on every OS (at worst its download page)
        for t in TOOLS {
            for os in [Os::Windows, Os::Macos, Os::Linux] {
                assert!(!plans(t, os, Some(Pm::Apt), &|_| true, None).is_empty(), "{} on {os:?}", t.id);
            }
        }
    }

    #[test]
    fn per_os_commands() {
        let all = |_: &str| true;
        let none = |_: &str| false;
        let node = get("node").unwrap();
        let w = plans(node, Os::Windows, None, &all, None);
        assert_eq!(w[0], Plan::Run { label: "winget (OpenJS.NodeJS.LTS)".into(), argv: winget_argv("OpenJS.NodeJS.LTS") });
        assert_eq!(w[0].text(), "winget install --id OpenJS.NodeJS.LTS -e --silent --accept-package-agreements --accept-source-agreements");
        let m = plans(get("docker").unwrap(), Os::Macos, None, &all, None);
        assert_eq!(m[0].text(), "brew install --cask docker");
        let m = plans(node, Os::Macos, None, &all, None);
        assert_eq!(m[0].text(), "brew install node");
        // Linux: mise first when it's here
        let l = plans(node, Os::Linux, Some(Pm::Apt), &all, None);
        assert_eq!(l[0].text(), "mise use -g node@lts");
        assert_eq!(plans(node, Os::Linux, Some(Pm::Apt), &all, Some("node@20"))[0].text(), "mise use -g node@20");
        // ... else the package manager, in a terminal, with sudo
        let l = plans(node, Os::Linux, Some(Pm::Apt), &none, None);
        assert_eq!(l[0], Plan::Terminal { label: "apt (asks for your password)".into(), line: "sudo apt-get install -y nodejs npm".into(), sudo: true });
        let l = plans(get("gh").unwrap(), Os::Linux, Some(Pm::Pacman), &none, None);
        assert_eq!(l[0].text(), "sudo pacman -S --needed --noconfirm github-cli");
        let l = plans(get("docker").unwrap(), Os::Linux, Some(Pm::Dnf), &none, None);
        assert_eq!(l[0].text(), "sudo dnf install -y moby-engine");
        // copier: uv tool everywhere uv is
        assert_eq!(plans(get("copier").unwrap(), Os::Windows, None, &all, None)[0].text(), "uv tool install copier");
        // no winget, no mise: the download page
        let w = plans(get("nginx").unwrap(), Os::Windows, None, &none, None);
        assert!(matches!(&w[0], Plan::Link { url, .. } if url.contains("nginx.org")));
        assert_eq!(combined_line(Pm::Apt, &["git", "nodejs npm", "git"]).unwrap(), "sudo apt-get install -y git nodejs npm");
        assert!(combined_line(Pm::Apt, &[]).is_none());
    }

    #[test]
    fn versions() {
        for (out, v) in [
            ("v22.11.0\n", "22.11.0"),
            ("git version 2.47.0.windows.1", "2.47.0"),
            ("go version go1.23.2 linux/amd64", "1.23.2"),
            ("Docker version 27.3.1, build ce12230", "27.3.1"),
            ("aws-cli/2.17.0 Python/3.11.9 Linux/6.1", "2.17.0"),
            ("nginx version: nginx/1.24.0 (Ubuntu)", "1.24.0"),
            ("gh version 2.62.0 (2024-11-14)\nhttps://github.com/cli/cli/releases/tag/v2.62.0", "2.62.0"),
            ("Application:   syft\nVersion:    1.14.0", "1.14.0"),
            ("2024.11.3 linux-x64 (2024-11-08)", "2024.11.3"),
            ("Python 3.12.3", "3.12.3"),
            ("openjdk version \"21.0.4\" 2024-07-16", "21.0.4"),
            ("26\n", "26"),
        ] {
            assert_eq!(parse_version(out).as_deref(), Some(v), "{out:?}");
        }
        assert_eq!(parse_version("no digits here"), None);
    }
}
