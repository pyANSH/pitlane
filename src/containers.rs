//! On-demand dev services. Nothing runs until a project needs it: the first `connect` or the start of a project with
//! a database edge brings that one container up (`docker run`, or `podman`), and the engine stops it after it has
//! been unused for a while. Works with Docker Desktop (Windows, macOS), Docker Engine and Podman: only the CLI is
//! used, never a socket path. Each project gets its own role/database/ACL user inside the shared container.
//!
//! A kind may be pinned to a version, `kind@tag` (`postgres@16`, `opensearch@2.19.1`): its own container, volume and
//! port (`forge-<kind>-<tag>`), the port picked once and remembered in `containerPorts` under the full key.
//!
//! Containers carry `forge.managed=1`, `forge.kind=<key>` and `forge.spec=<n>`. One made by an older Forge (a lower
//! spec) is recreated on its next start: only `docker rm` of the stopped container, never its volume. A running one
//! is never touched: it keeps running as it is until it is stopped and started again.
//!
//! Every container's own log is capped (`--log-opt max-size=20m`, `max-file=3`; spec 2, postgres 3): Docker's
//! default json log grows without end and nothing else measures it.

use crate::platform;
use crate::store::Store;
use crate::supervisor::run_capture;
use crate::vault::{Sealer, password};
use serde::Serialize;
use std::collections::BTreeSet;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub kind: &'static str,
    pub image: &'static str,
    /// The image for a pinned tag: `{tag}` is replaced (`pgvector/pgvector:pg{tag}`).
    pub pin: &'static str,
    pub port: u16,      // host port (127.0.0.1)
    pub inner: u16,     // container port
    pub extra: &'static [(u16, u16)],
    pub volume: &'static str,
    pub env: &'static [&'static str], // KEY=VAL, `{pw}` is the container's admin password
    pub cmd: &'static [&'static str],
    pub ready: &'static str,          // shell probe run inside the container
    /// Extra `docker run` flags.
    pub run: &'static [&'static str],
    /// How a container of this kind is made; a stopped one with a lower `forge.spec` label (none = 1) is recreated.
    pub spec: u32,
}

const fn base(kind: &'static str, image: &'static str, pin: &'static str, port: u16, inner: u16, volume: &'static str) -> Kind {
    Kind { kind, image, pin, port, inner, extra: &[], volume, env: &[], cmd: &[], ready: "true", run: &[], spec: 2 }
}

pub const KINDS: &[Kind] = &[
    Kind {
        env: &["POSTGRES_PASSWORD={pw}"],
        ready: "pg_isready -U postgres",
        // Docker's default 64 MB /dev/shm breaks parallel queries on big tables.
        run: &["--shm-size=1g"],
        spec: 3,
        ..base("postgres", "pgvector/pgvector:pg17", "pgvector/pgvector:pg{tag}", 18032, 5432, "/var/lib/postgresql/data")
    },
    Kind {
        env: &["FORGE_ADMIN={pw}"],
        cmd: &["sh", "-c", "test -s /data/users.acl || echo \"user default on >$FORGE_ADMIN ~* &* +@all\" > /data/users.acl; exec valkey-server --appendonly yes --aclfile /data/users.acl"],
        ready: "REDISCLI_AUTH=\"$FORGE_ADMIN\" valkey-cli ping | grep -q PONG",
        ..base("valkey", "valkey/valkey:8.1-alpine", "valkey/valkey:{tag}", 18079, 6379, "/data")
    },
    Kind {
        env: &["MONGO_INITDB_ROOT_USERNAME=root", "MONGO_INITDB_ROOT_PASSWORD={pw}"],
        ready: "mongosh --quiet --eval 'db.runCommand({ping:1}).ok' | grep -q 1",
        ..base("mongo", "mongo:8", "mongo:{tag}", 18017, 27017, "/data/db")
    },
    Kind {
        env: &["MYSQL_ROOT_PASSWORD={pw}"],
        ready: "MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" mysqladmin ping -uroot --silent",
        ..base("mysql", "mysql:8.4", "mysql:{tag}", 18033, 3306, "/var/lib/mysql")
    },
    Kind {
        extra: &[(18026, 8025)],
        env: &["MP_DATABASE=/data/mailpit.db", "MP_SMTP_AUTH_ACCEPT_ANY=true", "MP_SMTP_AUTH_ALLOW_INSECURE=true"],
        ..base("mailpit", "axllent/mailpit:v1.31", "axllent/mailpit:{tag}", 18025, 1025, "/data")
    },
    Kind {
        env: &[
            "KAFKA_NODE_ID=1",
            "KAFKA_PROCESS_ROLES=broker,controller",
            "KAFKA_LISTENERS=INTERNAL://:19092,EXTERNAL://:9092,CONTROLLER://:9093",
            "KAFKA_ADVERTISED_LISTENERS=INTERNAL://localhost:19092,EXTERNAL://127.0.0.1:{port}",
            "KAFKA_LISTENER_SECURITY_PROTOCOL_MAP=INTERNAL:PLAINTEXT,EXTERNAL:PLAINTEXT,CONTROLLER:PLAINTEXT",
            "KAFKA_INTER_BROKER_LISTENER_NAME=INTERNAL",
            "KAFKA_CONTROLLER_LISTENER_NAMES=CONTROLLER",
            "KAFKA_CONTROLLER_QUORUM_VOTERS=1@localhost:9093",
            "KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR=1",
            "KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR=1",
            "KAFKA_TRANSACTION_STATE_LOG_MIN_ISR=1",
            "KAFKA_AUTO_CREATE_TOPICS_ENABLE=true",
            "KAFKA_LOG_DIRS=/var/lib/kafka/data",
            "KAFKA_HEAP_OPTS=-Xmx512m -Xms256m",
        ],
        ..base("kafka", "apache/kafka:4.1.0", "apache/kafka:{tag}", 18092, 9092, "/var/lib/kafka/data")
    },
    Kind {
        extra: &[(18073, 15672)],
        env: &["RABBITMQ_DEFAULT_USER=forge", "RABBITMQ_DEFAULT_PASS={pw}"],
        ready: "rabbitmq-diagnostics -q ping",
        ..base("rabbitmq", "rabbitmq:4-management-alpine", "rabbitmq:{tag}", 18072, 5672, "/var/lib/rabbitmq")
    },
    Kind { cmd: &["-js", "-sd", "/data"], ..base("nats", "nats:2-alpine", "nats:{tag}", 18042, 4222, "/data") },
    Kind {
        env: &["MEILI_MASTER_KEY={pw}", "MEILI_ENV=development", "MEILI_NO_ANALYTICS=true"],
        ..base("meilisearch", "getmeili/meilisearch:v1.15", "getmeili/meilisearch:{tag}", 18077, 7700, "/meili_data")
    },
    Kind {
        env: &["CLICKHOUSE_USER=forge", "CLICKHOUSE_PASSWORD={pw}", "CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1"],
        ..base("clickhouse", "clickhouse/clickhouse-server:25.8-alpine", "clickhouse/clickhouse-server:{tag}", 18023, 8123, "/var/lib/clickhouse")
    },
    // Single node, security plugin off (local only, bound to 127.0.0.1), 512 MB heap.
    Kind {
        env: &["discovery.type=single-node", "DISABLE_SECURITY_PLUGIN=true", "DISABLE_INSTALL_DEMO_CONFIG=true", "OPENSEARCH_JAVA_OPTS=-Xms512m -Xmx512m"],
        ready: "curl -sf http://127.0.0.1:9200/_cluster/health >/dev/null",
        run: &["--ulimit", "nofile=65536:65536"],
        ..base("opensearch", "opensearchproject/opensearch:2", "opensearchproject/opensearch:{tag}", 18020, 9200, "/usr/share/opensearch/data")
    },
    // LocalStack with S3 only: it accepts any credentials, so a real AWS login keeps working for everything else.
    Kind {
        env: &["SERVICES=s3", "EAGER_SERVICE_LOADING=1"],
        ready: "curl -sf http://127.0.0.1:4566/_localstack/health | grep -Eq '\"s3\": \"(available|running)\"'",
        ..base("s3", "localstack/localstack:4.9", "localstack/localstack:{tag}", 18045, 4566, "/var/lib/localstack")
    },
];

/// The built-in kind of `k` (`redis` is valkey; a `@tag` is ignored here: see [`key`] for the full key).
pub fn kind(k: &str) -> Option<&'static Kind> {
    let (k, _) = split_kind(k);
    let k = if k == "redis" { "valkey" } else { k };
    KINDS.iter().find(|x| x.kind == k)
}

/// `"postgres@16"` -> `("postgres", Some("16"))`; no `@` -> `(k, None)`. The tag is not validated here.
pub fn split_kind(k: &str) -> (&str, Option<&str>) {
    match k.split_once('@') {
        Some((a, b)) => (a, Some(b)),
        None => (k, None),
    }
}

/// A version tag Forge accepts in `kind@tag`: `[a-z0-9.-]{1,24}`.
pub fn valid_tag(t: &str) -> bool {
    (1..=24).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

/// The kind and its full key (`redis@7` -> valkey, `valkey@7`). Unknown kinds and bad tags are refused.
pub fn key(k: &str) -> Result<(&'static Kind, String), String> {
    let spec = kind(k).ok_or(format!("unknown service kind {k}"))?;
    match split_kind(k).1 {
        None => Ok((spec, spec.kind.to_string())),
        Some(t) if valid_tag(t) => Ok((spec, format!("{}@{t}", spec.kind))),
        Some(t) => Err(format!("`{t}` isn't a version Forge can pin (letters, digits, dots and dashes, up to 24)")),
    }
}

/// The image a key runs.
pub fn image_of(spec: &Kind, key: &str) -> String {
    match split_kind(key).1 {
        Some(t) => spec.pin.replace("{tag}", t),
        None => spec.image.to_string(),
    }
}

/// The pieces of a connection URL Forge hands out (every shape `provision` returns). Missing parts are empty / 0.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UrlParts {
    pub scheme: String,
    pub user: String,
    pub password: String,
    pub host: String,
    pub port: u16,
    pub database: String,
}

pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits `scheme://user:password@host:port/database?query` (scheme and every part optional; `host:port` alone is
/// what kafka gets). None when there is no host at all or the port isn't a number.
pub fn url_parts(url: &str) -> Option<UrlParts> {
    let url = url.trim();
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (s.to_string(), r),
        None => (String::new(), url),
    };
    let rest = rest.split('#').next().unwrap_or("");
    let (rest, _query) = rest.split_once('?').unwrap_or((rest, ""));
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let (userinfo, hostport) = match authority.rfind('@') {
        Some(i) => (&authority[..i], &authority[i + 1..]),
        None => ("", authority),
    };
    let (user, password) = match userinfo.split_once(':') {
        Some((u, p)) => (percent_decode(u), percent_decode(p)),
        None => (percent_decode(userinfo), String::new()),
    };
    let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
        // [::1]:5432
        let (h, after) = h.split_once(']')?;
        (h.to_string(), after.strip_prefix(':').unwrap_or(""))
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p),
            None => (hostport.to_string(), ""),
        }
    };
    if host.is_empty() {
        return None;
    }
    let port = if port.is_empty() { 0 } else { port.parse().ok()? };
    Some(UrlParts { scheme, user, password, host, port, database: percent_decode(path.trim_end_matches('/')) })
}

/// Passwords Forge embeds in SQL / scripts it builds: only what `vault::password` makes (letters and digits).
fn safe_password(p: &str) -> Result<(), String> {
    if p.is_empty() || p.len() > 128 || !p.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("that password can't be reused: Forge only keeps passwords made of letters and digits (connect again to get a new one)".into());
    }
    Ok(())
}

/// Error text safe to show: each secret (4+ characters) replaced, and any URL (`scheme://…`, which could carry
/// credentials) replaced whole.
pub fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut s = text.to_string();
    for x in secrets.iter().filter(|x| x.len() >= 4) {
        s = s.replace(*x, "[hidden]");
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find("://") {
        let start = rest[..i].rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))).map(|p| p + 1).unwrap_or(0);
        let end = rest[i..].find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | ')' | ']')).map(|p| i + p).unwrap_or(rest.len());
        out.push_str(&rest[..start]);
        out.push_str("[connection URL hidden]");
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// postgres' `temp_file_limit` (kB). It holds per process, and a query's parallel workers each get it, so the
/// budget, `min(tempFileGb, a quarter of the free space)`, is split over `1 + max_parallel_workers_per_gather`;
/// never under 1 GB.
pub fn temp_limit_kb(temp_gb: u64, free: Option<u64>, workers: u64) -> u64 {
    let mut budget = temp_gb.min(2047) << 30;
    if let Some(f) = free {
        budget = budget.min(f / 4);
    }
    ((budget / (1 + workers)).max(1 << 30)) >> 10
}

/// First line of `out` that is a whole number (tools print warnings around their answer).
fn first_number(out: &str) -> Option<i64> {
    out.lines().find_map(|l| l.trim().parse::<i64>().ok())
}

// the docker CLI, behind a seam tests can replace ----------------------------------------------------------------------------

/// What Forge asks of the container engine and the host's ports. `Real` runs the CLI; tests script it.
pub trait Cli: Send + Sync {
    fn docker(&self, args: &[&str], timeout: Duration) -> Result<String, String>;
    /// `docker` with `env` in the CLI process's own environment, for `-e NAME` flags (a value never on the command
    /// line). A fake that ignores the environment just runs `docker`.
    fn docker_env(&self, args: &[&str], env: &[(String, String)], timeout: Duration) -> Result<String, String> {
        let _ = env;
        self.docker(args, timeout)
    }
    /// A script inside a container on stdin (credentials never on the host's command line): 60 s at most, output
    /// cut at 16 MB.
    fn exec_stdin(&self, container: &str, shell: &str, input: &str) -> Result<String, String> {
        self.exec_stdin_with(container, shell, input, EXEC_TIMEOUT, EXEC_MAX)
    }
    /// The same with its own deadline (killed after it, an error) and output limit (past it the program is ended
    /// and the output ends with [`CUT`]). Implement this one (or, in a test fake, `exec_stdin`: each defaults to the
    /// other).
    fn exec_stdin_with(&self, container: &str, shell: &str, input: &str, timeout: Duration, max_bytes: usize) -> Result<String, String> {
        let _ = (timeout, max_bytes);
        self.exec_stdin(container, shell, input)
    }
    fn port_open(&self, port: u16) -> bool {
        platform::port_open(port)
    }
    fn port_free(&self, port: u16) -> bool {
        platform::port_free(port)
    }
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d)
    }
}

pub struct Real;

impl Cli for Real {
    fn docker(&self, args: &[&str], timeout: Duration) -> Result<String, String> {
        docker(args, timeout)
    }
    fn docker_env(&self, args: &[&str], env: &[(String, String)], timeout: Duration) -> Result<String, String> {
        docker_with_env(args, env, timeout)
    }
    fn exec_stdin_with(&self, container: &str, shell: &str, input: &str, timeout: Duration, max_bytes: usize) -> Result<String, String> {
        exec_stdin_with(container, shell, input, timeout, max_bytes)
    }
}

/// A check run before a container (its key) is started: the storage guard refuses while the disk is nearly full, or
/// while it stopped that container for a database that kept growing.
pub type Gate = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
/// Free bytes where the databases write (the storage guard's probe), for sizing temp files.
pub type FreeProbe = Arc<dyn Fn() -> Option<u64> + Send + Sync>;

#[derive(Clone)]
pub struct Containers {
    store: Store,
    sealer: Sealer,
    cli: Arc<dyn Cli>,
    gate: Arc<RwLock<Option<Gate>>>,
    free_probe: Arc<RwLock<Option<FreeProbe>>>,
    /// Keys this engine started (or found running) and hasn't stopped: lets the guard stay quiet otherwise.
    live: Arc<Mutex<BTreeSet<String>>>,
    /// Keys whose settings (postgres `temp_file_limit`) were applied since this engine started.
    tuned: Arc<Mutex<BTreeSet<String>>>,
}

#[derive(Serialize, Debug, Clone)]
pub struct ContainerStatus {
    pub kind: String,
    pub running: bool,
    pub port: u16,
    pub image: String,
}

/// docker, or podman when only podman is installed. Looks where [`crate::ext::setup::tools::find`] looks (PATH, then the
/// usual tool folders), then where the container apps put their command: a window opened from Finder or a desktop
/// launcher has a bare PATH (`/usr/bin:/bin:...`), so Homebrew's, Docker Desktop's, OrbStack's, Rancher Desktop's or
/// Podman's folder would otherwise never be seen. The answer is kept for a few seconds (it is asked for on every page
/// refresh and every docker call).
pub fn engine() -> Option<String> {
    static CACHE: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);
    const KEEP: Duration = Duration::from_secs(10);
    let mut c = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, found)) = c.as_ref()
        && at.elapsed() < KEEP
    {
        return found.clone();
    }
    let dirs = engine_dirs(platform::OS, &platform::home(), &|k| std::env::var(k).ok());
    let found = pick_engine(&|n| crate::ext::setup::tools::find(n), &dirs, if cfg!(windows) { ".exe" } else { "" }, &|p| p.is_file()).map(|p| p.to_string_lossy().into_owned());
    *c = Some((Instant::now(), found.clone()));
    found
}

/// Folders (beyond PATH) where Docker, OrbStack, Rancher Desktop or Podman put their `docker` / `podman` command, best
/// first (pure; `os` as [`platform::OS`], `var` reads a setting of the computer). Colima has none of its own: its users
/// have `docker` from Homebrew, which is in `/opt/homebrew/bin` or `/usr/local/bin`.
pub fn engine_dirs(os: &str, home: &std::path::Path, var: &dyn Fn(&str) -> Option<String>) -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;
    let h = |rest: &str| home.join(rest);
    if os == "windows" {
        let v = |k: &str| var(k).filter(|x| !x.trim().is_empty());
        let join = |a: &str, b: &str| PathBuf::from(format!("{}\\{b}", a.trim_end_matches(['\\', '/'])));
        let mut out = vec![];
        for k in ["ProgramFiles", "ProgramW6432"] {
            if let Some(pf) = v(k) {
                for d in [join(&pf, "Docker\\Docker\\resources\\bin"), join(&pf, "RedHat\\Podman")] {
                    if !out.contains(&d) {
                        out.push(d);
                    }
                }
            }
        }
        out.push(h(".rd/bin"));
        return out;
    }
    let mut out = vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/opt/homebrew/bin")];
    if os == "macos" {
        out.push(PathBuf::from("/Applications/Docker.app/Contents/Resources/bin"));
    }
    out.extend([h(".docker/bin"), h(".orbstack/bin"), PathBuf::from("/opt/podman/bin"), h(".rd/bin")]);
    out
}

/// docker first, podman only when there is no docker: what `find` knows, then each folder of `dirs` (pure).
pub fn pick_engine(
    find: &dyn Fn(&str) -> Option<std::path::PathBuf>,
    dirs: &[std::path::PathBuf],
    suffix: &str,
    is_file: &dyn Fn(&std::path::Path) -> bool,
) -> Option<std::path::PathBuf> {
    ["docker", "podman"].into_iter().find_map(|n| find(n).or_else(|| dirs.iter().map(|d| d.join(format!("{n}{suffix}"))).find(|p| is_file(p))))
}

/// What to do when the engine is installed but not answering, in plain words for this computer (pure: `os` as
/// [`platform::OS`], `wsl` inside a WSL distro, `engine` the path [`engine`] found).
pub fn start_hint_for(os: &str, wsl: bool, engine: Option<&str>) -> String {
    let path = engine.unwrap_or("").replace('\\', "/");
    let has = |s: &str| path.contains(s);
    let podman = path.rsplit('/').next().is_some_and(|f| f.starts_with("podman"));
    if podman && os != "linux" {
        return "Run `podman machine start` in a terminal, then try again.".into();
    }
    if has("/.orbstack/") {
        return "Open OrbStack (or run `orbctl start` in a terminal), then try again.".into();
    }
    if has("/.rd/") || has("Rancher Desktop") {
        return "Open Rancher Desktop and wait until it says it is running, then try again.".into();
    }
    match os {
        "windows" => "Open Docker Desktop and wait until it says it is running, then try again.".into(),
        "macos" if has("Docker.app") => "Open Docker Desktop from Applications and wait until it says it is running, then try again.".into(),
        "macos" => "Open Docker Desktop or OrbStack, or run `colima start` in a terminal (Colima), then try again.".into(),
        _ if wsl => "Start Docker Desktop on Windows (with WSL integration on), or run `sudo systemctl start docker` here, then try again.".into(),
        _ if podman => "Run `systemctl --user start podman.socket` in a terminal (Podman usually needs nothing), then try again.".into(),
        _ => "Run `systemctl --user start docker` (Docker without root) or `sudo systemctl start docker` in a terminal, then try again.".into(),
    }
}

/// What the window's "Start Docker" button does on this computer.
#[derive(Clone, Debug, PartialEq)]
pub enum StartDocker {
    /// Open this app (its name, then the program and its arguments). Nothing privileged.
    App(&'static str, Vec<String>),
    /// Open a terminal running this line, so the person sees it (and types their password for `sudo`). Never silent.
    Terminal(String),
}

/// Where Docker Desktop's program is on Windows (the default install), as this side of WSL sees it.
const DESKTOP_EXE: &str = "C:\\Program Files\\Docker\\Docker\\Docker Desktop.exe";
const DESKTOP_EXE_WSL: &str = "/mnt/c/Program Files/Docker/Docker/Docker Desktop.exe";

/// The "Start Docker" plan for an OS, WSL or not, the engine found (`start_hint_for`'s cases) and whether Docker
/// Desktop is installed (its Windows program; on macOS its app in /Applications). None: nothing to press (Rancher Desktop); the hint says what to do.
pub fn start_docker_for(os: &str, wsl: bool, engine: Option<&str>, desktop_exe: bool) -> Option<StartDocker> {
    let path = engine.unwrap_or("").replace('\\', "/");
    let has = |s: &str| path.contains(s);
    let podman = path.rsplit('/').next().is_some_and(|f| f.starts_with("podman"));
    let app = |name: &'static str, argv: &[&str]| Some(StartDocker::App(name, argv.iter().map(|s| s.to_string()).collect()));
    if podman && os != "linux" {
        return if os == "windows" { None } else { Some(StartDocker::Terminal("podman machine start".into())) };
    }
    if has("/.orbstack/") {
        return if os == "macos" { app("OrbStack", &["open", "-a", "OrbStack"]) } else { Some(StartDocker::Terminal("orbctl start".into())) };
    }
    if has("/.rd/") || has("Rancher Desktop") {
        return None;
    }
    match os {
        "windows" if desktop_exe => app("Docker Desktop", &[DESKTOP_EXE]),
        "windows" => None,
        "macos" if has("Docker.app") || desktop_exe => app("Docker Desktop", &["open", "-a", "Docker"]),
        "macos" => None,
        _ if wsl && desktop_exe => app("Docker Desktop", &[DESKTOP_EXE_WSL]),
        _ if wsl => Some(StartDocker::Terminal("sudo systemctl start docker".into())),
        _ if podman => Some(StartDocker::Terminal("systemctl --user start podman.socket".into())),
        _ => Some(StartDocker::Terminal("systemctl --user start docker 2>/dev/null || sudo systemctl start docker".into())),
    }
}

/// [`start_docker_for`] for this computer.
pub fn start_docker_plan() -> Option<StartDocker> {
    let exe = if cfg!(windows) {
        DESKTOP_EXE
    } else if cfg!(target_os = "macos") {
        "/Applications/Docker.app"
    } else {
        DESKTOP_EXE_WSL
    };
    let desktop = (cfg!(windows) || cfg!(target_os = "macos") || platform::in_wsl()) && std::path::Path::new(exe).exists();
    start_docker_for(platform::OS, platform::in_wsl(), engine().as_deref(), desktop)
}

/// POST /api/docker/start (the person's only): opens Docker Desktop, or a terminal with the start command in view.
/// Answers what it did, in words, so the window can say "then press Try again".
pub fn start_docker(data: &std::path::Path) -> Result<serde_json::Value, String> {
    if engine().is_none() {
        return Err("Docker isn't installed on this computer.".into());
    }
    if daemon_up(Duration::from_secs(4)) == Some(true) {
        return Ok(serde_json::json!({"started": false, "message": "Docker is already running."}));
    }
    match start_docker_plan() {
        Some(StartDocker::App(name, argv)) => {
            std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| format!("Couldn't open {name}: {e}. {}", start_hint()))?;
            Ok(serde_json::json!({"started": true, "message": format!("Opening {name}. When it says it is running, press Try again.")}))
        }
        Some(StartDocker::Terminal(line)) => {
            crate::ext::setup::tools::open_terminal_with(&data.join("agent"), &line).map_err(|e| format!("Couldn't open a terminal ({e}). {}", start_hint()))?;
            Ok(serde_json::json!({"started": true, "message": format!("A terminal runs `{line}`. When it's done, press Try again.")}))
        }
        None => Err(start_hint()),
    }
}

/// [`start_hint_for`] for this computer and the engine found on it.
pub fn start_hint() -> String {
    start_hint_for(platform::OS, platform::in_wsl(), engine().as_deref())
}

/// Is the Docker daemon answering? None: Docker isn't installed at all.
pub fn daemon_up(timeout: Duration) -> Option<bool> {
    engine()?;
    Some(docker(&["info"], timeout).is_ok())
}

/// `forge-postgres`; a pinned key `postgres@16` is `forge-postgres-16`. Also the volume's name.
/// Debug builds only: `FORGE_CONTAINER_NS=p4` makes them `forge-p4-postgres`, so a sandbox engine on a computer that
/// already runs Forge never touches (or recreates) the real containers and volumes.
pub fn name_of(k: &str) -> String {
    let (b, tag) = split_kind(k);
    let b = kind(b).map(|s| s.kind).unwrap_or(b);
    let ns = test_namespace();
    match tag {
        Some(t) => format!("forge-{ns}{b}-{t}"),
        None => format!("forge-{ns}{b}"),
    }
}

/// `p4-` from a debug build's `FORGE_CONTAINER_NS=p4` (letters and digits only), else empty.
fn test_namespace() -> String {
    if !cfg!(debug_assertions) || cfg!(test) {
        return String::new();
    }
    namespace_from(std::env::var("FORGE_CONTAINER_NS").ok().as_deref())
}

fn namespace_from(v: Option<&str>) -> String {
    match v.map(str::trim) {
        Some(ns) if !ns.is_empty() && ns.len() <= 16 && ns.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()) => format!("{ns}-"),
        _ => String::new(),
    }
}

fn docker(args: &[&str], timeout: Duration) -> Result<String, String> {
    docker_with_env(args, &[], timeout)
}

fn docker_with_env(args: &[&str], env: &[(String, String)], timeout: Duration) -> Result<String, String> {
    let bin = engine().ok_or("Docker is not installed (Docker Desktop on Windows/macOS, Docker Engine or Podman on Linux)")?;
    let (code, out) = run_capture(Command::new(bin).args(args).envs(env.iter().map(|(k, v)| (k, v))), timeout)?;
    if code != 0 {
        return Err(out.trim().lines().last().unwrap_or("docker failed").to_string());
    }
    Ok(out)
}

/// MySQL as root, the password through the environment (never on a process list).
pub const MYSQL_ROOT: &str = "MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" mysql -uroot";
/// mongosh without a connection: [`mongo_root_js`] connects and logs in from inside the script, so the root password
/// never is a program argument.
pub const MONGO_ROOT: &str = "mongosh --quiet --nodb";

/// `js` run as MongoDB's root user (see [`MONGO_ROOT`]): the login reads the password from the container's
/// environment. The prefix prints nothing.
pub fn mongo_root_js(js: &str) -> String {
    format!(
        "var __forge = (function () {{ db = connect('mongodb://127.0.0.1:27017/admin'); db.auth('root', process.env.MONGO_INITDB_ROOT_PASSWORD); return 1; }})();\n{js}"
    )
}

/// `exec_stdin`'s defaults.
pub const EXEC_TIMEOUT: Duration = Duration::from_secs(60);
pub const EXEC_MAX: usize = 16 << 20;
/// Ends output that was cut at its limit.
pub const CUT: &str = "\n[forge: output cut]";

/// Run a script inside a container with stdin: killed after `timeout` (an error), output read as it comes (no
/// deadlock on big output) and cut at `max_bytes` (the program is ended, the text ends with [`CUT`]).
pub fn exec_stdin_with(container: &str, shell: &str, input: &str, timeout: Duration, max_bytes: usize) -> Result<String, String> {
    let bin = engine().ok_or("Docker is not installed")?;
    let mut c = Command::new(bin);
    c.args(["exec", "-i", container, "sh", "-c", shell]);
    capture(c, input, timeout, max_bytes)
}

/// Runs `c` with `input` on stdin, like `run_capture`: stdin written and stdout/stderr read on their own threads,
/// a deadline, and at most `max_bytes` kept. Non-zero exit: the last line as the error.
pub fn capture(mut c: Command, input: &str, timeout: Duration, max_bytes: usize) -> Result<String, String> {
    use std::io::Read;
    use std::sync::mpsc;
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let mut stdin = child.stdin.take();
    let input = input.as_bytes().to_vec();
    std::thread::spawn(move || {
        if let Some(w) = stdin.as_mut() {
            let _ = w.write_all(&input);
        }
        drop(stdin);
    });
    // Both streams into one buffer; a reader that pushes it past the limit says so.
    let buf = Arc::new(Mutex::new((Vec::<u8>::new(), false)));
    let (tx, rx) = mpsc::channel::<()>();
    let mut readers = vec![];
    let streams: Vec<Box<dyn Read + Send>> = [child.stdout.take().map(|x| Box::new(x) as Box<dyn Read + Send>), child.stderr.take().map(|x| Box::new(x) as Box<dyn Read + Send>)].into_iter().flatten().collect();
    for mut r in streams {
        let (buf, tx) = (buf.clone(), tx.clone());
        readers.push(std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut b = lk(&buf);
                        let room = max_bytes.saturating_sub(b.0.len());
                        b.0.extend_from_slice(&chunk[..n.min(room)]);
                        if n > room {
                            b.1 = true;
                            let _ = tx.send(());
                            break;
                        }
                    }
                }
            }
        }));
    }
    drop(tx);
    let end = Instant::now() + timeout;
    let mut cut = false;
    let status = loop {
        if rx.try_recv().is_ok() {
            cut = true;
            let _ = child.kill();
            break child.wait().ok();
        }
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() >= end => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {} s", timeout.as_secs_f32().round()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    };
    // The pipes close with the program (a grandchild holding them open is bounded by the deadline, not waited for).
    let left = end.saturating_duration_since(Instant::now()).min(Duration::from_secs(2));
    let until = Instant::now() + left;
    for r in readers {
        while !r.is_finished() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    let (bytes, over) = std::mem::take(&mut *lk(&buf));
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if cut || over {
        text.push_str(CUT);
        return Ok(text);
    }
    if !status.is_some_and(|s| s.success()) {
        return Err(text.trim().lines().last().unwrap_or("failed").to_string());
    }
    Ok(text)
}

/// Postgres/MySQL identifiers: project id with non-alphanumerics as `_`, never longer than 48 bytes.
pub fn tenant(project: &str) -> String {
    let mut s: String = project.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert(0, 'p');
    }
    s.truncate(48);
    s
}

/// A lock that a panic elsewhere never poisons for good (the data under it is plain sets and settings).
fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Setting `dbTenants`: tenant name -> the project it belongs to.
pub const TENANTS: &str = "dbTenants";

/// The recorded owners, for [`tenant_owner`] (loaded from every store a `Containers` opens, kept by `tenant_name`).
fn owners() -> &'static RwLock<std::collections::BTreeMap<String, String>> {
    static O: std::sync::OnceLock<RwLock<std::collections::BTreeMap<String, String>>> = std::sync::OnceLock::new();
    O.get_or_init(Default::default)
}

/// The project a tenant name was recorded for (`dbTenants`), if any: with two projects whose ids give the same
/// [`tenant`] (`My-App`, `my_app`), the second gets its own name, and this says whose each one is.
pub fn tenant_owner(name: &str) -> Option<String> {
    owners().read().unwrap_or_else(|e| e.into_inner()).get(name).cloned()
}

/// [`tenant`] with a short stable hash of the whole project id (FNV-1a): for a project whose plain tenant name
/// another project already holds. Still at most 48 bytes.
pub fn tenant_hashed(project: &str) -> String {
    let h = project.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    let mut t = tenant(project);
    t.truncate(41);
    format!("{t}_{:06x}", h & 0xff_ffff)
}

/// What `docker inspect` says about an existing container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub running: bool,
    /// Carries `forge.managed=1`.
    pub managed: bool,
    /// Its `forge.spec` label (1 when it has none: made before labels).
    pub spec: u32,
}

/// What starting a stopped (or missing) container takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    AlreadyRunning,
    /// Never made: `docker run`.
    Create,
    /// Made and current (or not Forge's to remake): `docker start`.
    Start,
    /// Made by an older Forge and stopped: `docker rm` (never the volume), then `docker run`.
    Recreate,
}

/// `docker port` output (`127.0.0.1:18100`, maybe an IPv6 line too): the host port.
pub fn mapped_port(out: &str) -> Option<u16> {
    out.lines().find_map(|l| l.trim().rsplit_once(':').and_then(|(_, p)| p.trim().parse().ok()))
}

/// Recreate only a stopped container that carries `forge.managed=1` and an older spec.
pub fn plan(found: Option<&Found>, want_spec: u32) -> Step {
    match found {
        None => Step::Create,
        Some(f) if f.running => Step::AlreadyRunning,
        Some(f) if f.managed && f.spec < want_spec => Step::Recreate,
        Some(_) => Step::Start,
    }
}

/// `true|1|2` (running, forge.managed, forge.spec; a missing label prints `<no value>`).
fn parse_found(s: &str) -> Option<Found> {
    let mut it = s.trim().split('|');
    let running = it.next()? == "true";
    let managed = it.next().map(str::trim) == Some("1");
    let spec = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(1);
    Some(Found { running, managed, spec })
}

const INSPECT: &str = "{{.State.Running}}|{{index .Config.Labels \"forge.managed\"}}|{{index .Config.Labels \"forge.spec\"}}";
/// Ports for pinned versions: outside the built-in kinds' 18000..18100.
const PIN_PORTS: std::ops::Range<u16> = 18100..18600;

impl Containers {
    pub fn new(store: Store, sealer: Sealer) -> Self {
        Self::with_cli(store, sealer, Arc::new(Real))
    }

    pub fn with_cli(store: Store, sealer: Sealer, cli: Arc<dyn Cli>) -> Self {
        let c = Containers { store, sealer, cli, gate: Default::default(), free_probe: Default::default(), live: Default::default(), tuned: Default::default() };
        let _ = c.tenants();
        c
    }

    /// `dbTenants` as saved (and made known to [`tenant_owner`]).
    fn tenants(&self) -> serde_json::Map<String, serde_json::Value> {
        let m = self.store.setting(TENANTS).and_then(|v| v.as_object().cloned()).unwrap_or_default();
        let mut o = owners().write().unwrap_or_else(|e| e.into_inner());
        for (k, v) in &m {
            if let Some(p) = v.as_str() {
                o.insert(k.clone(), p.to_string());
            }
        }
        m
    }

    /// The tenant name (role, user, database stem) of `project`: [`tenant`], unless another project already holds
    /// that name (`My-App` and `my_app` both give `my_app`): then [`tenant_hashed`]. `claim` (provisioning) records
    /// it in `dbTenants`; without it nothing is written. A name one project already uses never changes.
    pub fn tenant_name(&self, project: &str, claim: bool) -> String {
        static ONE: Mutex<()> = Mutex::new(());
        let _one = lk(&ONE);
        let mut m = self.tenants();
        let plain = tenant(project);
        let name = match m.get(&plain).and_then(|v| v.as_str()) {
            Some(p) if p != project => tenant_hashed(project),
            _ => plain,
        };
        if claim && m.get(&name).and_then(|v| v.as_str()) != Some(project) {
            m.insert(name.clone(), serde_json::json!(project));
            if self.store.set_setting(TENANTS, &serde_json::Value::Object(m)).is_ok() {
                owners().write().unwrap_or_else(|e| e.into_inner()).insert(name.clone(), project.to_string());
            }
        }
        name
    }

    /// The docker CLI (the storage guard measures through it).
    pub fn cli(&self) -> &dyn Cli {
        &*self.cli
    }

    /// Installs the check `ensure` runs before it starts a container.
    pub fn set_gate(&self, g: Gate) {
        *self.gate.write().unwrap_or_else(|e| e.into_inner()) = Some(g);
    }

    /// How `tune` learns the free space (the storage guard installs it).
    pub fn set_free_probe(&self, f: FreeProbe) {
        *self.free_probe.write().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// Keys started (or found running) by this engine and not stopped since.
    pub fn live(&self) -> Vec<String> {
        lk(&self.live).iter().cloned().collect()
    }

    /// Forget which settings were applied (limits changed): the next `ensure` applies them again.
    pub fn retune(&self) {
        lk(&self.tuned).clear();
    }

    /// Host port for a kind: the `containerPorts` setting wins (lets v2's stack and v3 run side by side).
    pub fn port(&self, k: &Kind) -> u16 {
        self.port_of(k.kind)
    }

    /// Host port for a key; a pinned key not started yet has none (0).
    pub fn port_of(&self, k: &str) -> u16 {
        let Ok((spec, key)) = key(k) else { return 0 };
        let set = self.store.setting("containerPorts").and_then(|v| v[&key].as_u64()).and_then(|p| u16::try_from(p).ok());
        set.unwrap_or(if key.contains('@') { 0 } else { spec.port })
    }

    fn remember_port(&self, key: &str, port: u16) -> Result<(), String> {
        let mut ports = self.store.setting("containerPorts").filter(|v| v.is_object()).unwrap_or(serde_json::json!({}));
        ports[key] = serde_json::json!(port);
        self.store.set_setting("containerPorts", &ports)
    }

    /// A free host port for a key that has none (or whose port is taken and was never used).
    fn pick_port(&self, key: &str, from: u16) -> Result<u16, String> {
        let taken: Vec<u16> = self
            .store
            .setting("containerPorts")
            .and_then(|v| v.as_object().map(|o| o.values().filter_map(|p| p.as_u64()).map(|p| p as u16).collect()))
            .unwrap_or_default();
        let range = if key.contains('@') { PIN_PORTS } else { from.saturating_add(100)..from.saturating_add(500) };
        range
            .into_iter()
            .find(|p| !taken.contains(p) && !KINDS.iter().any(|k| k.port == *p || k.extra.iter().any(|e| e.0 == *p)) && self.cli.port_free(*p))
            .ok_or(format!("no free port for {key}"))
    }

    fn admin_password(&self, k: &str) -> String {
        let key = format!("container.{k}.password");
        if let Some(p) = self.store.secret_setting(&key).and_then(|s| self.sealer.open(&s)) {
            return p;
        }
        let p = password(24);
        let _ = self.store.set_secret_setting(&key, Some(&self.sealer.seal(&p)));
        p
    }

    /// Every built-in kind, plus pinned versions whose container exists.
    pub fn status(&self) -> Vec<ContainerStatus> {
        self.status_with(&*self.cli)
    }

    /// `status` through another CLI (the storage guard's tests script it). A `docker ps` that failed or timed out
    /// reads as nothing running here: callers that must tell the two apart use [`Containers::status_checked`].
    pub fn status_with(&self, cli: &dyn Cli) -> Vec<ContainerStatus> {
        self.status_checked(cli).unwrap_or_else(|_| self.listed(vec![]))
    }

    /// `status`, but a `docker ps` that failed or timed out is an error, never "nothing running".
    pub fn status_checked(&self, cli: &dyn Cli) -> Result<Vec<ContainerStatus>, String> {
        let rows: Vec<(String, bool, String)> = cli
            .docker(&["ps", "-a", "--filter", "label=forge.managed=1", "--format", "{{.Names}}|{{.State}}|{{.Label \"forge.kind\"}}"], Duration::from_secs(8))?
            .lines()
            .filter_map(|l| {
                let mut it = l.split('|');
                Some((it.next()?.to_string(), it.next()? == "running", it.next().unwrap_or("").trim().to_string()))
            })
            .collect();
        Ok(self.listed(rows))
    }

    /// Every built-in kind plus the pinned ones in `rows` (name, running, `forge.kind` label).
    fn listed(&self, rows: Vec<(String, bool, String)>) -> Vec<ContainerStatus> {
        let mut out: Vec<ContainerStatus> = KINDS
            .iter()
            .map(|k| ContainerStatus {
                kind: k.kind.into(),
                running: rows.iter().any(|(n, r, _)| *r && *n == name_of(k.kind)),
                port: self.port(k),
                image: k.image.into(),
            })
            .collect();
        for (name, running, label) in &rows {
            let Ok((spec, key)) = key(label) else { continue };
            if !key.contains('@') || name_of(&key) != *name {
                continue;
            }
            out.push(ContainerStatus { kind: key.clone(), running: *running, port: self.port_of(&key), image: image_of(spec, &key) });
        }
        out
    }

    /// What the container is: `Ok(None)` only when Docker says there is no such container. A timeout or any other
    /// failure is an error (never "not made yet": that would pick a new port and `docker run` over the old name).
    fn inspect(&self, name: &str) -> Result<Option<Found>, String> {
        // `--type container`: the data volume shares the container's name, and a bare inspect finds the volume
        // (no .State) once the container is gone.
        match self.cli.docker(&["inspect", "--type", "container", "-f", INSPECT, name], Duration::from_secs(8)) {
            Ok(o) => parse_found(&o).map(Some).ok_or_else(|| format!("Docker gave an answer Forge can't read about {name}")),
            Err(x) if x.to_ascii_lowercase().contains("no such") => Ok(None),
            Err(x) => Err(format!("Docker didn't say whether {name} exists ({x}); try again in a moment")),
        }
    }

    pub fn is_running(&self, k: &str) -> bool {
        self.inspect(&name_of(k)).ok().flatten().is_some_and(|f| f.running)
    }

    /// Start the container for `k` if it isn't running (creating it the first time, recreating one an older Forge
    /// made) and wait until it answers. Refused while the storage guard says the disk is nearly full.
    pub fn ensure(&self, k: &str) -> Result<(), String> {
        let (spec, key) = key(k)?;
        let name = name_of(&key);
        let found = self.inspect(&name)?;
        let step = plan(found.as_ref(), spec.spec);
        if step == Step::AlreadyRunning {
            lk(&self.live).insert(key.clone());
            self.tune(spec, &key);
            return Ok(());
        }
        let gate = self.gate.read().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(g) = gate {
            g(&key)?;
        }
        let mut port = self.port_of(&key);
        // A pinned container that exists but whose port was forgotten (settings reset): the port it is mapped to.
        if port == 0
            && found.is_some()
            && let Some(p) = self.cli.docker(&["port", &name, &format!("{}/tcp", spec.inner)], Duration::from_secs(10)).ok().and_then(|o| mapped_port(&o))
        {
            self.remember_port(&key, p)?;
            port = p;
        }
        // A port saved for this key: URLs in the vault may name it even when the container was removed since.
        let remembered = self.store.setting("containerPorts").is_some_and(|v| v[&key].as_u64().is_some());
        if port == 0 || self.cli.port_open(port) {
            if port != 0 && (found.is_some() || remembered) {
                return Err(format!("port {port} for {key} is taken by another program (an older Forge stack?): stop it, or set another port in Settings > Databases"));
            }
            // No port was ever remembered, so nothing points at this one: take a free one and remember it.
            port = self.pick_port(&key, if port == 0 { spec.port } else { port })?;
            self.remember_port(&key, port)?;
        } else if !remembered {
            // The default port, used from now on: remembered, so it never moves silently later.
            self.remember_port(&key, port)?;
        }
        if step == Step::Recreate {
            // Stopped and Forge's own: only the container goes, the volume (the data) stays.
            self.cli.docker(&["rm", &name], Duration::from_secs(30))?;
        }
        if step == Step::Start {
            self.cli.docker(&["start", &name], Duration::from_secs(60))?;
        } else {
            let (args, env) = self.run_args(spec, &key, port);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            // First run pulls the image. The admin password travels in the CLI's environment (`-e NAME`), never in
            // its arguments; it stays out of an error all the same.
            self.cli.docker_env(&refs, &env, Duration::from_secs(600)).map_err(|x| scrub(&x, &[&self.admin_password(&key)]))?;
        }
        let end = Instant::now() + Duration::from_secs(180);
        while Instant::now() < end {
            if self.cli.port_open(port) && self.cli.docker(&["exec", &name, "sh", "-c", spec.ready], Duration::from_secs(10)).is_ok() {
                lk(&self.live).insert(key.clone());
                self.tune(spec, &key);
                return Ok(());
            }
            self.cli.sleep(Duration::from_millis(500));
        }
        Err(format!("{key} did not become ready in 3 minutes"))
    }

    /// The `docker run` arguments, and the environment the CLI is started with: a `-e NAME` flag takes its value from
    /// there, so the admin password is on no command line.
    fn run_args(&self, spec: &Kind, key: &str, port: u16) -> (Vec<String>, Vec<(String, String)>) {
        let name = name_of(key);
        let pw = self.admin_password(key);
        let mut args: Vec<String> = vec!["run".into(), "-d".into(), "--name".into(), name.clone()];
        for l in ["forge.managed=1".to_string(), format!("forge.kind={key}"), format!("forge.spec={}", spec.spec)] {
            args.push("--label".into());
            args.push(l);
        }
        args.extend(["--restart".into(), "no".into(), "-p".into(), format!("127.0.0.1:{port}:{}", spec.inner), "-v".into(), format!("{name}:{}", spec.volume)]);
        // A pinned version's extra ports would clash with the built-in one's: only the main port for those.
        if !key.contains('@') {
            for (h, c) in spec.extra {
                args.push("-p".into());
                args.push(format!("127.0.0.1:{h}:{c}"));
            }
        }
        args.extend(spec.run.iter().map(|s| s.to_string()));
        // The container's own log, capped (Podman takes `max-size` only).
        args.extend(["--log-opt".into(), "max-size=20m".into()]);
        if !engine().is_some_and(|e| e.rsplit(['/', '\\']).next().is_some_and(|f| f.starts_with("podman"))) {
            args.extend(["--log-opt".into(), "max-file=3".into()]);
        }
        let mut env = vec![];
        for e in spec.env {
            args.push("-e".into());
            let line = e.replace("{pw}", &pw).replace("{port}", &port.to_string());
            match line.split_once('=') {
                Some((name, value)) if e.contains("{pw}") => {
                    args.push(name.to_string());
                    env.push((name.to_string(), value.to_string()));
                }
                _ => args.push(line),
            }
        }
        args.push(image_of(spec, key));
        args.extend(spec.cmd.iter().map(|s| s.to_string()));
        (args, env)
    }

    /// Settings applied to a running container once per engine (and again after `retune`): postgres'
    /// `temp_file_limit` from `dbLimits.tempFileGb` (one runaway query once wrote 58 GB of temp files).
    fn tune(&self, spec: &Kind, key: &str) {
        if spec.kind != "postgres" || !lk(&self.tuned).insert(key.to_string()) {
            return;
        }
        let probe = self.free_probe.read().unwrap_or_else(|e| e.into_inner()).clone();
        let free = probe.and_then(|f| f());
        if self.tune_with(&*self.cli, key, free).is_err() {
            lk(&self.tuned).remove(key);
        }
    }

    /// Applies postgres' `temp_file_limit` now (see [`temp_limit_kb`]); returns it in kB. 15 s per call at most.
    pub fn tune_with(&self, cli: &dyn Cli, key: &str, free: Option<u64>) -> Result<u64, String> {
        let gb = self.store.setting("dbLimits").and_then(|v| v["tempFileGb"].as_f64()).filter(|g| *g >= 1.0).unwrap_or(20.0).min(2047.0) as u64;
        let name = name_of(key);
        let t = Duration::from_secs(15);
        let workers = cli.docker(&["exec", &name, "psql", "-tA", "-U", "postgres", "-c", "SHOW max_parallel_workers_per_gather"], t).ok().and_then(|o| first_number(&o)).unwrap_or(2).max(0) as u64;
        let kb = temp_limit_kb(gb, free, workers);
        let sql = format!("ALTER SYSTEM SET temp_file_limit = '{kb}kB';\nSELECT pg_reload_conf();\n");
        cli.exec_stdin_with(&name, "psql -q -U postgres -v ON_ERROR_STOP=1", &sql, t, 64 << 10)?;
        Ok(kb)
    }

    pub fn stop(&self, k: &str) -> Result<(), String> {
        self.stop_with(&*self.cli, k)
    }

    /// `stop` through another CLI (the storage guard's tests script it).
    pub fn stop_with(&self, cli: &dyn Cli, k: &str) -> Result<(), String> {
        let r = cli.docker(&["stop", "-t", "10", &name_of(k)], Duration::from_secs(30)).map(|_| ());
        if r.is_ok()
            && let Ok((_, key)) = key(k)
        {
            lk(&self.live).remove(&key);
        }
        r
    }

    /// Creates (or re-keys) the project's tenant in the shared container and returns its connection URL.
    pub fn provision(&self, k: &str, project: &str) -> Result<String, String> {
        self.provision_with(k, project, None)
    }

    /// Is the project's tenant there? Container running and its role/user and database exist. Kinds without
    /// tenants: always true. Never starts a container (a stopped one answers false).
    pub fn tenant_ok(&self, k: &str, project: &str) -> Result<bool, String> {
        let (spec, key) = key(k)?;
        if !matches!(spec.kind, "postgres" | "mysql" | "mongo" | "valkey") {
            return Ok(true);
        }
        let name = name_of(&key);
        match self.inspect(&name)? {
            Some(f) if f.running => {}
            _ => return Ok(false),
        }
        let t = self.tenant_name(project, false);
        let out = match spec.kind {
            "postgres" => self.cli.docker(
                &["exec", &name, "psql", "-tA", "-U", "postgres", "-c", &format!("SELECT (SELECT count(*) FROM pg_roles WHERE rolname='{t}') + (SELECT count(*) FROM pg_database WHERE datname='{t}_dev')")],
                Duration::from_secs(15),
            )?,
            "mysql" => self.cli.exec_stdin(
                &name,
                &format!("{MYSQL_ROOT} -N"),
                &format!("SELECT (SELECT COUNT(*) FROM mysql.user WHERE user='{t}') + (SELECT COUNT(*) FROM information_schema.schemata WHERE schema_name='{t}');\n"),
            )?,
            // A mongo database only "exists" once it holds data: the user (kept in the tenant's database) is what counts.
            "mongo" => self.cli.exec_stdin(&name, MONGO_ROOT, &mongo_root_js(&format!("print(db.getSiblingDB('{t}').getUser('{t}') ? 2 : 0);\n")))?,
            _ => {
                let o = self.cli.exec_stdin(&name, "REDISCLI_AUTH=\"$FORGE_ADMIN\" valkey-cli", "ACL USERS\n")?;
                if o.lines().any(|l| l.trim() == t) { "2".into() } else { "0".into() }
            }
        };
        Ok(first_number(&out) == Some(2))
    }

    /// `provision`, but `Some(pw)` keeps that password (URLs already in a vault stay valid). Only letters and digits
    /// are accepted (what Forge makes): anything else is refused rather than escaped.
    pub fn provision_with(&self, k: &str, project: &str, keep: Option<&str>) -> Result<String, String> {
        if let Some(p) = keep {
            safe_password(p)?;
        }
        let (spec, key) = key(k)?;
        self.ensure(&key)?;
        let t = self.tenant_name(project, true);
        let pw = keep.map(str::to_string).unwrap_or_else(|| password(24));
        // psql and friends echo a failing statement, which holds the password: errors leave scrubbed.
        self.provision_as(spec, &key, &t, project, &pw).map_err(|x| scrub(&x, &[&pw, &self.admin_password(&key)]))
    }

    fn provision_as(&self, spec: &Kind, key: &str, t: &str, project: &str, pw: &str) -> Result<String, String> {
        let name = name_of(key);
        let port = self.port_of(key);
        match spec.kind {
            "postgres" => {
                let db = format!("{t}_dev");
                let sql = format!(
                    "SELECT 'CREATE ROLE \"{t}\" LOGIN' WHERE NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname='{t}')\\gexec\n\
                     ALTER ROLE \"{t}\" LOGIN PASSWORD '{pw}';\n\
                     SELECT 'CREATE DATABASE \"{db}\" OWNER \"{t}\"' WHERE NOT EXISTS (SELECT 1 FROM pg_database WHERE datname='{db}')\\gexec\n\
                     REVOKE ALL ON DATABASE \"{db}\" FROM PUBLIC;\n\
                     \\c \"{db}\"\n\
                     GRANT ALL ON SCHEMA public TO \"{t}\";\n\
                     CREATE EXTENSION IF NOT EXISTS vector;\n"
                );
                self.cli.exec_stdin(&name, "psql -q -U postgres -v ON_ERROR_STOP=1", &sql)?;
                Ok(format!("postgres://{t}:{pw}@127.0.0.1:{port}/{db}"))
            }
            "valkey" => {
                let script = format!("ACL SETUSER {t} reset on >{pw} ~{project}:* &{project}:* +@all -@admin -@dangerous\nACL SAVE\n");
                self.cli.exec_stdin(&name, "REDISCLI_AUTH=\"$FORGE_ADMIN\" valkey-cli", &script)?;
                Ok(format!("redis://{t}:{pw}@127.0.0.1:{port}"))
            }
            "mongo" => {
                let js = format!(
                    "const d = db.getSiblingDB('{t}'); if (d.getUser('{t}')) d.updateUser('{t}', {{pwd: '{pw}'}}); else d.createUser({{user: '{t}', pwd: '{pw}', roles: [{{role: 'readWrite', db: '{t}'}}]}});\n"
                );
                self.cli.exec_stdin(&name, MONGO_ROOT, &mongo_root_js(&js))?;
                Ok(format!("mongodb://{t}:{pw}@127.0.0.1:{port}/{t}?authSource={t}"))
            }
            "mysql" => {
                let sql = format!(
                    "CREATE DATABASE IF NOT EXISTS `{t}`;\nCREATE USER IF NOT EXISTS '{t}'@'%' IDENTIFIED BY '{pw}';\nALTER USER '{t}'@'%' IDENTIFIED BY '{pw}';\nGRANT ALL ON `{t}`.* TO '{t}'@'%';\n"
                );
                self.cli.exec_stdin(&name, MYSQL_ROOT, &sql)?;
                Ok(format!("mysql://{t}:{pw}@127.0.0.1:{port}/{t}"))
            }
            "mailpit" => Ok(format!("smtp://127.0.0.1:{port}")),
            "kafka" => Ok(format!("127.0.0.1:{port}")),
            "nats" => Ok(format!("nats://127.0.0.1:{port}")),
            "opensearch" | "s3" => Ok(format!("http://127.0.0.1:{port}")),
            // Shared admin credentials for these: per-project tenants for them are milestone 2.
            "rabbitmq" => Ok(format!("amqp://forge:{}@127.0.0.1:{port}", self.admin_password(key))),
            "meilisearch" => Ok(format!("http://127.0.0.1:{port}?key={}", self.admin_password(key))),
            "clickhouse" => Ok(format!("http://forge:{}@127.0.0.1:{port}", self.admin_password(key))),
            other => Err(format!("{other}: no provisioning")),
        }
    }

    /// Drops the project's tenant (database and role/user) from the shared container.
    pub fn deprovision(&self, k: &str, project: &str) -> Result<(), String> {
        let t = self.tenant_name(project, false);
        let (spec, key) = key(k)?;
        if !self.is_running(&key) {
            self.ensure(&key)?;
        }
        let name = name_of(&key);
        let c = &self.cli;
        match spec.kind {
            "postgres" => c.exec_stdin(&name, "psql -q -U postgres", &format!("DROP DATABASE IF EXISTS \"{t}_dev\" WITH (FORCE);\nDROP ROLE IF EXISTS \"{t}\";\n")).map(|_| ()),
            "valkey" => c.exec_stdin(&name, "REDISCLI_AUTH=\"$FORGE_ADMIN\" valkey-cli", &format!("ACL DELUSER {t}\nACL SAVE\n")).map(|_| ()),
            "mongo" => c.exec_stdin(&name, MONGO_ROOT, &mongo_root_js(&format!("db.getSiblingDB('{t}').dropDatabase(); db.getSiblingDB('{t}').dropUser('{t}');\n"))).map(|_| ()),
            "mysql" => c.exec_stdin(&name, MYSQL_ROOT, &format!("DROP DATABASE IF EXISTS `{t}`;\nDROP USER IF EXISTS '{t}'@'%';\n")).map(|_| ()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn docker_is_found_where_a_finder_launched_app_cannot_see() {
        use std::path::{Path, PathBuf};
        let home = Path::new("/Users/me");
        let var = |_: &str| None;
        let d = engine_dirs("macos", home, &var);
        let want = ["/usr/local/bin", "/opt/homebrew/bin", "/Applications/Docker.app/Contents/Resources/bin", "/Users/me/.docker/bin", "/Users/me/.orbstack/bin", "/opt/podman/bin", "/Users/me/.rd/bin"];
        assert_eq!(d.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(), want);
        assert!(!engine_dirs("linux", home, &var).iter().any(|p| p.to_string_lossy().contains("Docker.app")));
        let none = |_: &str| None;
        // Only files that exist count, in the folder order; what `find` knows comes first.
        let on_disk = |files: &'static [&'static str]| move |p: &Path| files.contains(&p.to_string_lossy().as_ref());
        assert_eq!(pick_engine(&none, &d, "", &on_disk(&["/Users/me/.orbstack/bin/docker", "/opt/homebrew/bin/docker"])), Some(PathBuf::from("/opt/homebrew/bin/docker")));
        assert_eq!(pick_engine(&|n| (n == "docker").then(|| PathBuf::from("/found/docker")), &d, "", &on_disk(&["/opt/homebrew/bin/docker"])), Some(PathBuf::from("/found/docker")));
        // docker anywhere beats podman anywhere.
        assert_eq!(pick_engine(&none, &d, "", &on_disk(&["/usr/local/bin/podman", "/Users/me/.rd/bin/docker"])), Some(PathBuf::from("/Users/me/.rd/bin/docker")));
        assert_eq!(pick_engine(&none, &d, "", &on_disk(&["/opt/podman/bin/podman"])), Some(PathBuf::from("/opt/podman/bin/podman")));
        assert_eq!(pick_engine(&none, &d, "", &on_disk(&[])), None);
        // Windows: Program Files, once even when both variables name it; the .exe suffix.
        let env = |k: &str| match k {
            "ProgramFiles" | "ProgramW6432" => Some("C:\\Program Files".to_string()),
            _ => None,
        };
        let w = engine_dirs("windows", Path::new("C:\\Users\\me"), &env);
        assert_eq!(w[0], PathBuf::from("C:\\Program Files\\Docker\\Docker\\resources\\bin"));
        assert_eq!(w[1], PathBuf::from("C:\\Program Files\\RedHat\\Podman"));
        assert_eq!(w.iter().filter(|p| p.to_string_lossy().contains("Podman")).count(), 1);
        // (the separator `join` adds is the host's: compare through the same join)
        let podman = w[1].join("podman.exe");
        let there = |p: &Path| p == podman;
        assert_eq!(pick_engine(&none, &w, ".exe", &there), Some(podman.clone()));
    }

    #[test]
    fn the_daemon_hint_follows_what_was_found() {
        let h = |os, wsl, e| start_hint_for(os, wsl, e);
        assert!(h("macos", false, Some("/Applications/Docker.app/Contents/Resources/bin/docker")).starts_with("Open Docker Desktop from Applications"));
        assert!(h("macos", false, Some("/Users/me/.orbstack/bin/docker")).contains("OrbStack"));
        assert!(h("macos", false, Some("/opt/homebrew/bin/docker")).contains("colima start"));
        assert!(h("macos", false, Some("/opt/podman/bin/podman")).contains("podman machine start"));
        assert!(h("macos", false, Some("/Users/me/.rd/bin/docker")).contains("Rancher Desktop"));
        assert!(h("windows", false, Some("C:\\Program Files\\Docker\\Docker\\resources\\bin\\docker.exe")).contains("Docker Desktop"));
        assert!(h("windows", false, Some("C:\\Program Files\\RedHat\\Podman\\podman.exe")).contains("podman machine start"));
        let l = h("linux", false, Some("/usr/bin/docker"));
        assert!(l.contains("systemctl --user start docker") && l.contains("sudo systemctl start docker"));
        assert!(h("linux", true, Some("/usr/bin/docker")).contains("Docker Desktop on Windows"));
        assert!(h("linux", false, Some("/usr/bin/podman")).contains("podman.socket"));
    }

    #[test]
    fn start_docker_opens_an_app_or_a_terminal_in_view() {
        use StartDocker::*;
        let p = |os, wsl, e, d| start_docker_for(os, wsl, Some(e), d);
        let dd = |argv: &[&str]| Some(App("Docker Desktop", argv.iter().map(|s| s.to_string()).collect()));
        assert_eq!(p("windows", false, "C:\\Program Files\\Docker\\Docker\\resources\\bin\\docker.exe", true), dd(&[DESKTOP_EXE]));
        assert_eq!(p("windows", false, "C:\\x\\docker.exe", false), None, "no Docker Desktop: the hint only");
        assert_eq!(p("windows", false, "C:\\Program Files\\RedHat\\Podman\\podman.exe", true), None);
        assert_eq!(p("macos", false, "/Applications/Docker.app/Contents/Resources/bin/docker", false), dd(&["open", "-a", "Docker"]));
        assert_eq!(p("macos", false, "/opt/homebrew/bin/docker", false), None);
        assert_eq!(p("macos", false, "/Users/me/.orbstack/bin/docker", false), Some(App("OrbStack", vec!["open".into(), "-a".into(), "OrbStack".into()])));
        assert_eq!(p("macos", false, "/opt/podman/bin/podman", false), Some(Terminal("podman machine start".into())));
        assert_eq!(p("macos", false, "/Users/me/.rd/bin/docker", true), None);
        // WSL: Windows' Docker Desktop when it is there, else the service, in a terminal (sudo asks in view).
        assert_eq!(p("linux", true, "/usr/bin/docker", true), dd(&[DESKTOP_EXE_WSL]));
        assert_eq!(p("linux", true, "/usr/bin/docker", false), Some(Terminal("sudo systemctl start docker".into())));
        let Some(Terminal(l)) = p("linux", false, "/usr/bin/docker", false) else { panic!() };
        assert!(l.contains("systemctl --user start docker") && l.contains("sudo systemctl start docker"));
        assert_eq!(p("linux", false, "/usr/bin/podman", false), Some(Terminal("systemctl --user start podman.socket".into())));
        // Privileged lines only ever go to a terminal the person sees.
        for (os, wsl, e, d) in [("linux", true, "/usr/bin/docker", false), ("linux", false, "/usr/bin/docker", false)] {
            assert!(matches!(p(os, wsl, e, d), Some(Terminal(_))));
        }
    }

    #[test]
    fn tenants_and_kinds() {
        assert_eq!(tenant("my-app.2"), "my_app_2");
        assert_eq!(tenant("9lives"), "p9lives");
        assert_eq!(kind("redis").unwrap().kind, "valkey");
        assert_eq!(kind("redis@7.2").unwrap().kind, "valkey");
        let mut ports: Vec<u16> = KINDS.iter().flat_map(|k| std::iter::once(k.port).chain(k.extra.iter().map(|e| e.0))).collect();
        let n = ports.len();
        ports.sort();
        ports.dedup();
        assert_eq!(ports.len(), n, "host ports must be unique");
        assert!(ports.iter().all(|p| (18000..18100).contains(p)));
        let mut names: Vec<&str> = KINDS.iter().map(|k| k.kind).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), KINDS.len());
        assert!(KINDS.iter().all(|k| k.pin.contains("{tag}")));
        assert!(kind("opensearch").is_some() && kind("s3").is_some());
    }

    #[test]
    fn pinned_versions() {
        assert_eq!(split_kind("postgres@16"), ("postgres", Some("16")));
        assert_eq!(split_kind("postgres"), ("postgres", None));
        assert_eq!(split_kind("opensearch@2.19.1"), ("opensearch", Some("2.19.1")));
        assert_eq!(key("redis@7.2").unwrap().1, "valkey@7.2");
        assert_eq!(key("postgres").unwrap().1, "postgres");
        assert!(key("postgres@16;rm").is_err());
        assert!(key("postgres@").is_err());
        assert!(key("postgres@UPPER").is_err());
        assert!(key("postgres@1234567890123456789012345").is_err());
        assert!(key("nope@1").is_err());
        assert_eq!(name_of("postgres"), "forge-postgres");
        assert_eq!(namespace_from(Some("p4")), "p4-");
        assert_eq!(namespace_from(Some("")), "");
        assert_eq!(namespace_from(Some("../x")), "", "only lowercase letters and digits");
        assert_eq!(namespace_from(None), "");
        assert_eq!(name_of("postgres@16"), "forge-postgres-16");
        assert_eq!(name_of("redis@7"), "forge-valkey-7");
        assert_eq!(name_of("opensearch@2.19.1"), "forge-opensearch-2.19.1");
        let (pg, _) = key("postgres@16").unwrap();
        assert_eq!(image_of(pg, "postgres@16"), "pgvector/pgvector:pg16");
        assert_eq!(image_of(pg, "postgres"), "pgvector/pgvector:pg17");
        let (os, _) = key("opensearch@2.19.1").unwrap();
        assert_eq!(image_of(os, "opensearch@2.19.1"), "opensearchproject/opensearch:2.19.1");
    }

    #[test]
    fn urls_split_into_parts() {
        let p = url_parts("postgres://shop:Ab3dE@127.0.0.1:18032/shop_dev").unwrap();
        assert_eq!(p, UrlParts { scheme: "postgres".into(), user: "shop".into(), password: "Ab3dE".into(), host: "127.0.0.1".into(), port: 18032, database: "shop_dev".into() });
        let r = url_parts("redis://shop:pw@127.0.0.1:18079").unwrap();
        assert_eq!((r.user.as_str(), r.port, r.database.as_str()), ("shop", 18079, ""));
        let m = url_parts("mongodb://shop:pw@127.0.0.1:18017/shop?authSource=shop").unwrap();
        assert_eq!((m.database.as_str(), m.password.as_str()), ("shop", "pw"));
        let my = url_parts("mysql://shop:pw@127.0.0.1:18033/shop").unwrap();
        assert_eq!((my.scheme.as_str(), my.database.as_str()), ("mysql", "shop"));
        let k = url_parts("127.0.0.1:18092").unwrap();
        assert_eq!((k.scheme.as_str(), k.host.as_str(), k.port, k.user.as_str()), ("", "127.0.0.1", 18092, ""));
        let s = url_parts("smtp://127.0.0.1:18025").unwrap();
        assert_eq!((s.scheme.as_str(), s.port), ("smtp", 18025));
        let mei = url_parts("http://127.0.0.1:18077?key=abc").unwrap();
        assert_eq!((mei.port, mei.database.as_str(), mei.password.as_str()), (18077, "", ""));
        let ch = url_parts("http://forge:pw@127.0.0.1:18023").unwrap();
        assert_eq!((ch.user.as_str(), ch.password.as_str()), ("forge", "pw"));
        let amqp = url_parts("amqp://forge:p%40ss%3Aw@localhost:18072/").unwrap();
        assert_eq!((amqp.password.as_str(), amqp.host.as_str(), amqp.database.as_str()), ("p@ss:w", "localhost", ""));
        let v6 = url_parts("postgres://u:p@[::1]:5432/db").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("::1", 5432));
        let noport = url_parts("postgres://u@db.example.com/x").unwrap();
        assert_eq!((noport.port, noport.password.as_str()), (0, ""));
        assert!(url_parts("").is_none());
        assert!(url_parts("postgres://u:p@/db").is_none());
        assert!(url_parts("postgres://u:p@h:notaport/db").is_none());
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("%zz%41"), "%zzA");
    }

    #[test]
    fn kept_passwords_must_be_plain() {
        assert!(safe_password("Ab3dEfGh").is_ok());
        for bad in ["", "a'b", "a b", "a\"b", "a\\b", "a;b", "ä", &"x".repeat(200)] {
            assert!(safe_password(bad).is_err(), "{bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn capture_has_a_deadline_and_a_size_limit() {
        let sh = |script: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", script]);
            c
        };
        // Hangs: ended at the deadline.
        let t0 = Instant::now();
        let e = capture(sh("sleep 30"), "", Duration::from_millis(400), 1 << 20).unwrap_err();
        assert!(e.starts_with("timed out") && t0.elapsed() < Duration::from_secs(5), "{e}");
        // Floods: cut at the limit, ended, marked.
        let t0 = Instant::now();
        let out = capture(sh("yes flood"), "", Duration::from_secs(20), 100_000).unwrap();
        assert!(out.ends_with(CUT) && out.len() <= 100_000 + CUT.len() && t0.elapsed() < Duration::from_secs(10));
        // Big stdin and big output at once: no deadlock (stdin is written on its own thread).
        let input = "x".repeat(1 << 20);
        let out = capture(sh("cat; cat /dev/null"), &input, Duration::from_secs(20), 4 << 20).unwrap();
        assert_eq!(out.len(), 1 << 20);
        // Errors: the last line; stderr counted too.
        assert_eq!(capture(sh("echo boom >&2; exit 3"), "", Duration::from_secs(5), 1000).unwrap_err(), "boom");
    }

    #[test]
    fn provisioning_errors_never_carry_a_password() {
        let (c, f, dir) = fake_containers("scrub");
        f.answer("inspect", Ok("true|1|2"));
        *f.echo_errors.lock().unwrap() = true;
        for kind in ["postgres", "valkey", "mongo", "mysql"] {
            let e = c.provision_with(kind, "shop", Some("Keep1234secret")).unwrap_err();
            assert!(!e.contains("Keep1234secret") && !e.contains("postgres://") && e.contains("[hidden]") && e.contains("[connection URL hidden]"), "{kind}: {e}");
            // A fresh password too (never seen by the test): no URL, and the statement's password is gone.
            let e = c.provision(kind, "shop").unwrap_err();
            assert!(e.contains("[hidden]") && !e.contains("://"), "{kind}: {e}");
        }
        assert_eq!(scrub("see mysql://a:b@h:1/x then ('redis://u:p@h')", &[]), "see [connection URL hidden] then ('[connection URL hidden]')");
        assert_eq!(scrub("pw abcd here", &["abcd", "ab"]), "pw [hidden] here");
        assert_eq!(scrub("no secrets", &[""]), "no secrets");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recreate_only_stopped_managed_older_ones() {
        let f = |running, managed, spec| Found { running, managed, spec };
        assert_eq!(plan(None, 2), Step::Create);
        assert_eq!(plan(Some(&f(true, true, 1)), 2), Step::AlreadyRunning);
        assert_eq!(plan(Some(&f(false, true, 1)), 2), Step::Recreate);
        assert_eq!(plan(Some(&f(false, true, 2)), 2), Step::Start);
        assert_eq!(plan(Some(&f(false, true, 3)), 2), Step::Start);
        // Not Forge's: never removed.
        assert_eq!(plan(Some(&f(false, false, 1)), 2), Step::Start);
        assert_eq!(parse_found("true|1|2\n"), Some(Found { running: true, managed: true, spec: 2 }));
        assert_eq!(parse_found("false|1|<no value>"), Some(Found { running: false, managed: true, spec: 1 }));
        assert_eq!(parse_found("false|<no value>|<no value>"), Some(Found { running: false, managed: false, spec: 1 }));
    }

    /// A scripted docker: answers by the first words of a command, records every call.
    #[derive(Default)]
    pub struct Fake {
        pub calls: Mutex<Vec<String>>,
        /// (prefix of the joined args, answer)
        pub answers: Mutex<Vec<(String, Result<String, String>)>>,
        pub open_ports: Mutex<Vec<u16>>,
        /// `exec_stdin` fails echoing its whole input (as psql does with a failing statement).
        pub echo_errors: Mutex<bool>,
        /// Every call hangs until its deadline (a stuck Docker).
        pub hang: Mutex<bool>,
        /// The deadline of every call, as asked.
        pub timeouts: Mutex<Vec<Duration>>,
    }

    impl Fake {
        pub fn answer(&self, prefix: &str, r: Result<&str, &str>) {
            self.answers.lock().unwrap().push((prefix.to_string(), r.map(String::from).map_err(String::from)));
        }
        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn reply(&self, line: String) -> Result<String, String> {
            self.calls.lock().unwrap().push(line.clone());
            let a = self.answers.lock().unwrap();
            a.iter().rev().find(|(p, _)| line.starts_with(p.as_str())).map(|x| x.1.clone()).unwrap_or(Ok(String::new()))
        }
    }

    impl Cli for Fake {
        fn docker(&self, args: &[&str], timeout: Duration) -> Result<String, String> {
            self.timeouts.lock().unwrap().push(timeout);
            if *self.hang.lock().unwrap() {
                std::thread::sleep(timeout.min(Duration::from_millis(300)));
                return Err(format!("timed out after {} s", timeout.as_secs()));
            }
            self.reply(args.join(" "))
        }
        fn exec_stdin_with(&self, container: &str, _shell: &str, input: &str, timeout: Duration, _max: usize) -> Result<String, String> {
            self.timeouts.lock().unwrap().push(timeout);
            if *self.hang.lock().unwrap() {
                // A docker that never answers: the caller's deadline is all that ends it.
                std::thread::sleep(timeout.min(Duration::from_millis(300)));
                return Err(format!("timed out after {} s", timeout.as_secs()));
            }
            let r = self.reply(format!("stdin {container} {}", input.trim()));
            if *self.echo_errors.lock().unwrap() {
                return Err(format!("ERROR:  syntax error at or near \"x\"\nSTATEMENT:  {input} -- postgres://u:{}@h:1/d", input.len()));
            }
            r
        }
        fn port_open(&self, port: u16) -> bool {
            self.open_ports.lock().unwrap().contains(&port)
        }
        fn port_free(&self, port: u16) -> bool {
            !self.open_ports.lock().unwrap().contains(&port)
        }
        fn sleep(&self, _: Duration) {}
    }

    pub fn fake_containers(tag: &str) -> (Containers, Arc<Fake>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("forge-containers-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = Arc::new(Fake::default());
        let c = Containers::with_cli(Store::memory(), Sealer::load(&dir).unwrap(), fake.clone());
        (c, fake, dir)
    }

    #[test]
    fn an_older_postgres_is_recreated_keeping_its_volume() {
        let (c, f, dir) = fake_containers("recreate");
        // Stopped, Forge's, made before spec labels: removed (container only) and run again with shm and the label.
        f.answer("inspect", Ok("false|1|<no value>"));
        f.answer("exec forge-postgres sh -c pg_isready", Ok(""));
        // The port answers once it runs (a taken port with an existing container would be refused).
        let calls = std::thread::scope(|s| {
            let h = s.spawn(|| c.ensure("postgres"));
            // Let the ready loop see the port.
            std::thread::sleep(Duration::from_millis(50));
            f.open_ports.lock().unwrap().push(18032);
            h.join().unwrap()
        });
        assert!(calls.is_ok(), "{calls:?}");
        let calls = f.calls();
        assert!(calls.iter().any(|x| x == "rm forge-postgres"), "{calls:?}");
        assert!(!calls.iter().any(|x| x.contains("volume") || x.contains("rm -v") || x.contains("rm -f")), "{calls:?}");
        let run = calls.iter().find(|x| x.starts_with("run -d")).expect("run");
        assert!(run.contains("--shm-size=1g") && run.contains("forge.spec=3") && run.contains("forge.kind=postgres") && run.contains("-v forge-postgres:/var/lib/postgresql/data"), "{run}");
        // The container's own log is capped (item 12 of the storage guard review).
        assert!(run.contains("--log-opt max-size=20m"), "{run}");
        // temp_file_limit applied once it answered.
        assert!(calls.iter().any(|x| x.contains(&format!("ALTER SYSTEM SET temp_file_limit = '{}kB'", temp_limit_kb(20, None, 2))) && x.contains("pg_reload_conf")), "{calls:?}");
        assert_eq!(c.live(), vec!["postgres".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn running_current_and_foreign_containers_are_left_alone() {
        let (c, f, dir) = fake_containers("leave");
        f.answer("inspect", Ok("true|1|1"));
        c.ensure("postgres").unwrap();
        c.ensure("postgres").unwrap();
        let calls = f.calls();
        assert!(!calls.iter().any(|x| x.starts_with("rm") || x.starts_with("run") || x.starts_with("start") || x.starts_with("stop")), "{calls:?}");
        // Tuned once per engine, again after a limits change.
        assert_eq!(calls.iter().filter(|x| x.contains("temp_file_limit")).count(), 1);
        c.retune();
        c.ensure("postgres").unwrap();
        assert_eq!(f.calls().iter().filter(|x| x.contains("temp_file_limit")).count(), 2);
        // Someone else's stopped container with Forge's name: started, never removed.
        let (c, f, dir2) = fake_containers("foreign");
        f.answer("inspect", Ok("false|<no value>|<no value>"));
        f.open_ports.lock().unwrap().push(18079);
        // Port taken while the container exists: refused, nothing touched.
        let e = c.ensure("valkey").unwrap_err();
        assert!(e.contains("port 18079"), "{e}");
        f.open_ports.lock().unwrap().clear();
        f.answer("start", Ok(""));
        f.answer("exec", Ok("PONG"));
        let h = std::thread::scope(|s| {
            let h = s.spawn(|| c.ensure("valkey"));
            std::thread::sleep(Duration::from_millis(30));
            f.open_ports.lock().unwrap().push(18079);
            h.join().unwrap()
        });
        assert!(h.is_ok());
        assert!(f.calls().iter().any(|x| x == "start forge-valkey") && !f.calls().iter().any(|x| x.starts_with("rm")));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn the_gate_refuses_before_any_start() {
        let (c, f, dir) = fake_containers("gate");
        f.answer("inspect", Err("No such object"));
        c.set_gate(Arc::new(|k: &str| if k == "postgres" { Err("Only 4 GB free: databases stay stopped.".into()) } else { Ok(()) }));
        assert_eq!(c.ensure("postgres").unwrap_err(), "Only 4 GB free: databases stay stopped.");
        assert!(f.calls().iter().all(|x| x.starts_with("inspect")), "{:?}", f.calls());
        // A running one isn't refused (the guard stops those itself).
        f.answer("inspect", Ok("true|1|2"));
        assert!(c.ensure("postgres").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A container removed (Docker cleanup) whose remembered port another program took since: refused, never moved to
    /// a new port (URLs in the vault keep the old one, and credentials would go to whatever listens there).
    #[test]
    fn a_removed_container_never_moves_off_its_remembered_port() {
        let (c, f, dir) = fake_containers("port-kept");
        f.answer("inspect", Err("Error: No such object: forge-valkey"));
        c.store.set_setting("containerPorts", &serde_json::json!({"valkey": 18079})).unwrap();
        f.open_ports.lock().unwrap().push(18079);
        let e = c.ensure("valkey").unwrap_err();
        assert!(e.contains("port 18079 for valkey is taken"), "{e}");
        assert_eq!(c.port_of("valkey"), 18079);
        assert!(!f.calls().iter().any(|x| x.starts_with("run") || x.starts_with("start")), "{:?}", f.calls());
        // Never remembered (first time) and the default port taken: a new one is picked and remembered.
        let (c, f, dir2) = fake_containers("port-first");
        f.answer("inspect", Err("Error: No such object: forge-valkey"));
        f.answer("exec", Ok("PONG"));
        f.open_ports.lock().unwrap().push(18079);
        let r = std::thread::scope(|s| {
            let h = s.spawn(|| c.ensure("valkey"));
            std::thread::sleep(Duration::from_millis(30));
            f.open_ports.lock().unwrap().push(18179);
            h.join().unwrap()
        });
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(c.port_of("valkey"), 18179);
        // First time on a free default port: that port is remembered, so a later removal can't move it.
        let (c, f, dir3) = fake_containers("port-default");
        f.answer("inspect", Err("Error: No such object: forge-valkey"));
        f.answer("exec", Ok("PONG"));
        let r = std::thread::scope(|s| {
            let h = s.spawn(|| c.ensure("valkey"));
            std::thread::sleep(Duration::from_millis(30));
            f.open_ports.lock().unwrap().push(18079);
            h.join().unwrap()
        });
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(c.store.setting("containerPorts").unwrap()["valkey"], 18079);
        for d in [dir, dir2, dir3] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn pinned_versions_get_their_own_port_and_volume() {
        let (c, f, dir) = fake_containers("pin");
        f.answer("inspect", Err("No such object"));
        f.answer("exec", Ok(""));
        assert_eq!(c.port_of("postgres@16"), 0);
        let r = std::thread::scope(|s| {
            let h = s.spawn(|| c.ensure("postgres@16"));
            std::thread::sleep(Duration::from_millis(30));
            f.open_ports.lock().unwrap().push(18100);
            h.join().unwrap()
        });
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(c.port_of("postgres@16"), 18100);
        assert_eq!(c.port_of("postgres"), 18032);
        let run = f.calls().into_iter().find(|x| x.starts_with("run")).unwrap();
        assert!(run.contains("--name forge-postgres-16") && run.contains("-v forge-postgres-16:") && run.contains("127.0.0.1:18100:5432") && run.contains("pgvector/pgvector:pg16") && run.contains("forge.kind=postgres@16"), "{run}");
        // A second pin skips the first's port.
        f.open_ports.lock().unwrap().clear();
        assert_eq!(c.pick_port("opensearch@2.19.1", 18020).unwrap(), 18101);
        // status lists pinned ones that exist.
        f.answer("ps", Ok("forge-postgres|exited|postgres\nforge-postgres-16|running|postgres@16\nforge-x|running|\n"));
        let st = c.status();
        assert!(st.iter().any(|s| s.kind == "postgres" && !s.running));
        let pinned = st.iter().find(|s| s.kind == "postgres@16").expect("pinned listed");
        assert!(pinned.running && pinned.port == 18100 && pinned.image == "pgvector/pgvector:pg16");
        assert_eq!(st.len(), KINDS.len() + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live, by hand only (`FORGE_LIVE_KIND=opensearch cargo test live_new_kind -- --ignored --nocapture`): pulls and
    /// starts one kind under its Forge name, waits for its readiness probe, prints the URL, stops it (volume kept).
    #[test]
    #[ignore]
    fn live_new_kind() {
        let k = std::env::var("FORGE_LIVE_KIND").unwrap_or_else(|_| "opensearch".into());
        let dir = std::env::temp_dir().join(format!("forge-containers-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let c = Containers::new(Store::memory(), Sealer::load(&dir).unwrap());
        let t0 = Instant::now();
        let r = c.ensure(&k);
        println!("ensure {k}: {r:?} in {:?}", t0.elapsed());
        let url = c.provision(&k, "probe");
        println!("url: {url:?}");
        println!("labels: {:?}", docker(&["inspect", "-f", "{{json .Config.Labels}}", &name_of(&k)], Duration::from_secs(10)));
        println!("stop: {:?}", c.stop(&k));
        let _ = std::fs::remove_dir_all(&dir);
        r.unwrap();
    }

    #[test]
    fn temp_files_are_split_over_parallel_workers() {
        const G: u64 = 1 << 30;
        // 20 GB, 2 workers per gather: 3 processes, 6.67 GB each.
        assert_eq!(temp_limit_kb(20, None, 2), (20 * G / 3) >> 10);
        // A quarter of 40 GB free = 10 GB, over 3 processes.
        assert_eq!(temp_limit_kb(20, Some(40 * G), 2), (10 * G / 3) >> 10);
        // Never under 1 GB; tempFileGb over 2047 is held at 2047.
        assert_eq!(temp_limit_kb(20, Some(2 * G), 8), G >> 10);
        assert_eq!(temp_limit_kb(5000, None, 0), (2047 * G) >> 10);
        assert_eq!(mapped_port("127.0.0.1:18100\n"), Some(18100));
        assert_eq!(mapped_port("[::1]:18101"), Some(18101));
        assert_eq!(mapped_port(""), None);
    }

    #[test]
    fn a_pinned_container_keeps_its_mapped_port() {
        let (c, f, dir) = fake_containers("pin-port");
        // It exists (stopped, current), but containerPorts lost its entry: the mapped port is read back.
        f.answer("inspect", Ok("false|1|3"));
        f.answer("port forge-postgres-16", Ok("127.0.0.1:18123\n"));
        f.answer("exec", Ok(""));
        f.open_ports.lock().unwrap().push(18123);
        // Port open while the container exists is normally "taken": here the container itself answers once started,
        // so open it only after `start`.
        f.open_ports.lock().unwrap().clear();
        let r = std::thread::scope(|s| {
            let h = s.spawn(|| c.ensure("postgres@16"));
            std::thread::sleep(Duration::from_millis(30));
            f.open_ports.lock().unwrap().push(18123);
            h.join().unwrap()
        });
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(c.port_of("postgres@16"), 18123);
        assert!(f.calls().iter().any(|x| x == "start forge-postgres-16") && !f.calls().iter().any(|x| x.starts_with("run")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn root_passwords_stay_off_process_lists() {
        // Every root shell takes the password from the container's environment inside the program, not as -p.
        for sh in [MYSQL_ROOT, MONGO_ROOT] {
            assert!(!sh.contains(" -p"), "{sh}");
        }
        assert!(!KINDS.iter().any(|k| k.ready.contains("-p\"$")));
        assert!(mongo_root_js("print(1)").contains("process.env.MONGO_INITDB_ROOT_PASSWORD"));
    }

    /// An `inspect` that times out is an error, never "not made yet": no new port saved, no `docker run` over the
    /// old name (item 14). A running container of an older spec is left running as it is.
    #[test]
    fn an_inspect_that_fails_is_an_error() {
        let (c, f, dir) = fake_containers("inspect-timeout");
        f.answer("inspect", Err("timed out"));
        let e = c.ensure("postgres@16").unwrap_err();
        assert!(e.contains("didn't say whether forge-postgres-16 exists"), "{e}");
        assert!(f.calls().iter().all(|x| x.starts_with("inspect")), "{:?}", f.calls());
        assert_eq!(c.port_of("postgres@16"), 0, "no port remembered");
        assert!(c.tenant_ok("postgres", "shop").is_err());
        assert!(!c.is_running("postgres"));
        // Docker's own "no such object": made for the first time.
        f.answer("inspect", Err("Error: No such object: forge-postgres-16"));
        f.answer("exec", Ok(""));
        let r = std::thread::scope(|s| {
            let h = s.spawn(|| c.ensure("postgres@16"));
            std::thread::sleep(Duration::from_millis(30));
            f.open_ports.lock().unwrap().push(18100);
            h.join().unwrap()
        });
        assert!(r.is_ok() && f.calls().iter().any(|x| x.starts_with("run -d")), "{r:?}");
        // Running with an old spec (and no log limit): left alone until its next start.
        let (c, f, dir2) = fake_containers("old-running");
        f.answer("inspect", Ok("true|1|1"));
        c.ensure("mysql").unwrap();
        assert!(!f.calls().iter().any(|x| x.starts_with("rm") || x.starts_with("run") || x.starts_with("stop")), "{:?}", f.calls());
        assert_eq!(plan(Some(&Found { running: true, managed: true, spec: 1 }), KINDS[0].spec), Step::AlreadyRunning);
        assert!(KINDS.iter().all(|k| k.spec >= 2), "every kind's spec moved for the log limit");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// `My-App` and `my_app` give the same `tenant`: the second project to provision gets its own name; the first
    /// keeps the plain one, and `tenant_owner` says whose each is (item 16).
    #[test]
    fn colliding_project_ids_get_their_own_tenant() {
        let (c, f, dir) = fake_containers("tenant-collide");
        f.answer("inspect", Ok("true|1|3"));
        let a = c.provision_with("postgres", "My-App", Some("Keep1234")).unwrap();
        assert_eq!(a, "postgres://my_app:Keep1234@127.0.0.1:18032/my_app_dev");
        let b = c.provision_with("postgres", "my_app", Some("Keep5678")).unwrap();
        let h = tenant_hashed("my_app");
        assert!(h.starts_with("my_app_") && h.len() == "my_app_".len() + 6 && h != "my_app", "{h}");
        assert_eq!(b, format!("postgres://{h}:Keep5678@127.0.0.1:18032/{h}_dev"));
        // Stable: the same names again, in any order; the first project's never changes.
        assert_eq!(c.provision_with("postgres", "My-App", Some("Keep1234")).unwrap(), a);
        assert_eq!(c.tenant_name("my_app", false), h);
        assert_eq!(tenant_owner("my_app").as_deref(), Some("My-App"));
        assert_eq!(tenant_owner(&h).as_deref(), Some("my_app"));
        assert_eq!(c.store.setting(TENANTS).unwrap()["my_app"], "My-App");
        // A long id: still at most 48 bytes, and the database name under 63.
        let long = "x".repeat(80);
        assert!(tenant_hashed(&long).len() <= 48);
        // A check never claims a name.
        assert_eq!(c.tenant_name("Other", false), "other");
        assert!(c.store.setting(TENANTS).unwrap().get("other").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real `run_capture` (every docker call goes through it) with a process that hangs: ended at the deadline
    /// and reaped; a grandchild that keeps the output open doesn't hold the caller either (item 14).
    #[cfg(unix)]
    #[test]
    fn run_capture_ends_what_hangs() {
        let sh = |script: &str| {
            let mut c = Command::new("sh");
            c.args(["-c", script]);
            c
        };
        let t0 = Instant::now();
        assert_eq!(run_capture(&mut sh("exec sleep 30"), Duration::from_millis(500)), Err("timed out".into()));
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        // The child was reaped: no zombie of ours left behind (other tests' children may be one for a moment).
        let me = std::process::id().to_string();
        let zombies = || {
            std::fs::read_dir("/proc")
                .map(|d| {
                    d.flatten()
                        .filter(|p| {
                            let st = std::fs::read_to_string(p.path().join("stat")).unwrap_or_default();
                            let after = st.rsplit_once(") ").map(|x| x.1).unwrap_or("");
                            let mut it = after.split_whitespace();
                            st.contains("(sleep)") && it.next() == Some("Z") && it.next() == Some(me.as_str())
                        })
                        .count()
                })
                .unwrap_or(0)
        };
        let until = Instant::now() + Duration::from_secs(1);
        while zombies() > 0 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(zombies(), 0);
        // Exits at once, but a background grandchild holds stdout for 20 s: back within seconds, with the output.
        let t0 = Instant::now();
        let (code, out) = run_capture(&mut sh("sleep 20 & echo started"), Duration::from_secs(60)).unwrap();
        assert_eq!((code, out.trim()), (0, "started"));
        assert!(t0.elapsed() < Duration::from_secs(8), "{:?}", t0.elapsed());
        // The same through `capture` (stdin scripts): a hang ends at its deadline.
        let t0 = Instant::now();
        assert!(capture(sh("sleep 30"), "", Duration::from_secs(1), 1 << 20).unwrap_err().starts_with("timed out"));
        assert!(t0.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn tenant_checks_never_start_anything() {
        let (c, f, dir) = fake_containers("tenant");
        f.answer("inspect", Ok("false|1|2"));
        assert_eq!(c.tenant_ok("postgres", "shop"), Ok(false));
        assert_eq!(c.tenant_ok("mailpit", "shop"), Ok(true));
        assert!(f.calls().iter().all(|x| x.starts_with("inspect")));
        f.answer("inspect", Ok("true|1|2"));
        f.answer("exec forge-postgres psql", Ok("2\n"));
        assert_eq!(c.tenant_ok("postgres", "shop"), Ok(true));
        f.answer("exec forge-postgres psql", Ok("1\n"));
        assert_eq!(c.tenant_ok("postgres", "shop"), Ok(false));
        f.answer("stdin forge-valkey", Ok("default\nshop\n"));
        assert_eq!(c.tenant_ok("redis", "shop"), Ok(true));
        assert_eq!(c.tenant_ok("redis", "other"), Ok(false));
        f.answer("stdin forge-mysql", Ok("mysql: [Warning] Using a password\n2\n"));
        assert_eq!(c.tenant_ok("mysql", "shop"), Ok(true));
        assert!(!f.calls().iter().any(|x| x.starts_with("start") || x.starts_with("run")));
        // Kept passwords: used as they are; anything not plain is refused before docker is asked.
        assert!(c.provision_with("postgres", "shop", Some("bad'pw")).is_err());
        let url = c.provision_with("postgres", "shop", Some("Keep1234")).unwrap();
        assert_eq!(url, "postgres://shop:Keep1234@127.0.0.1:18032/shop_dev");
        assert!(f.calls().iter().any(|x| x.contains("PASSWORD 'Keep1234'")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_admin_password_is_in_the_clis_environment_never_its_arguments() {
        let (c, _f, dir) = fake_containers("pwenv");
        for k in ["postgres", "mysql", "mongo", "valkey"] {
            let (spec, key) = key(k).unwrap();
            let pw = c.admin_password(&key);
            let (args, env) = c.run_args(spec, &key, 18999);
            let line = args.join(" ");
            assert!(!line.contains(&pw), "{k}: {line}");
            assert!(!env.is_empty() && env.iter().all(|(n, v)| v == &pw && !n.is_empty()), "{k}: {env:?}");
            for (n, _) in &env {
                assert!(args.windows(2).any(|w| w[0] == "-e" && &w[1] == n), "{k}: -e {n}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
