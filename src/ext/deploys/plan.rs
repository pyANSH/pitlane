//! Pure parts of deploys (v2 core `deploy.ts`): target validation, the step machine, image tags, how a service is
//! built, the Dockerfiles Forge writes, prod databases, URLs, artefact builds. Nothing here touches a process, a
//! file or the network, and nothing here holds a secret value.

use serde_json::Value;

/// v2's kinds. `kamal` keeps its v2 name (a machine reached over SSH with Docker), but Forge native does the steps
/// itself with the `ssh`, `scp` and `docker` CLIs: no Kamal. `coolify` is accepted in stored rows (carried over from
/// v2) and refused everywhere else.
pub const KINDS: &[&str] = &["kamal", "static", "artefact"];

pub fn kind_label(k: &str) -> &'static str {
    match k {
        "kamal" => "SSH machine with Docker",
        "static" => "Static site (Caddy)",
        "artefact" => "Files to download",
        "coolify" => "Coolify (not in Forge native)",
        _ => "unknown",
    }
}

// steps -----------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    Build,
    Push,
    Databases,
    Deploy,
    Health,
    Rollback,
    Artefacts,
    Done,
}

impl Step {
    pub fn as_str(self) -> &'static str {
        match self {
            Step::Build => "build",
            Step::Push => "push",
            Step::Databases => "databases",
            Step::Deploy => "deploy",
            Step::Health => "health",
            Step::Rollback => "rollback",
            Step::Artefacts => "artefacts",
            Step::Done => "done",
        }
    }
}

/// The steps a deploy goes through, in order (rollback only after a failed health check).
pub fn planned_steps(kind: &str) -> Vec<Step> {
    match kind {
        "artefact" => vec![Step::Build, Step::Artefacts],
        "static" => vec![Step::Build, Step::Push, Step::Deploy, Step::Health],
        _ => vec![Step::Build, Step::Push, Step::Databases, Step::Deploy, Step::Health],
    }
}

/// The rollback state machine (v2 `nextStep`). The new container only takes traffic once it answers, so a failure
/// up to and including `deploy` leaves the previous version serving: the deploy is just failed. A failed health check
/// from this computer after the switch goes back to the last healthy version when there is one.
pub fn next_step(kind: &str, step: Step, ok: bool, has_previous: bool) -> (Step, &'static str) {
    match step {
        Step::Done => (Step::Done, "failed"),
        Step::Rollback => (Step::Done, if ok { "rolled-back" } else { "failed" }),
        _ if !ok => {
            if step == Step::Health && has_previous {
                (Step::Rollback, "running")
            } else {
                (Step::Done, "failed")
            }
        }
        _ => {
            let steps = planned_steps(kind);
            match steps.iter().position(|s| *s == step).and_then(|i| steps.get(i + 1)) {
                Some(n) => (*n, "running"),
                None => (Step::Done, "healthy"),
            }
        }
    }
}

// targets ---------------------------------------------------------------------------------------------------------

/// A target as the user typed it, checked. Host, user and key are what reach `ssh`'s command line, so they are held
/// to strict shapes (never starting with `-`, no spaces, no paths).
#[derive(Clone, Debug, PartialEq)]
pub struct TargetInput {
    pub name: String,
    pub kind: String,
    pub host: Option<String>,
    pub ssh_user: String,
    pub ssh_port: u16,
    pub ssh_key: Option<String>,
    pub domain: Option<String>,
    pub http_port: u16,
    pub url: Option<String>,
    pub registry: Option<String>,
    pub arch: String,
}

pub fn is_host(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 253 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'.' || *c == b'-')
}

pub fn is_user(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 32 && (b[0].is_ascii_lowercase() || b[0] == b'_') && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// A key file name in the user's `.ssh` folder: never a path, never key material.
pub fn is_key_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 100 && s != "." && s != ".." && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// `registry.example.com[:5000][/team]`.
pub fn is_registry(s: &str) -> bool {
    let (hostport, path) = s.split_once('/').unwrap_or((s, ""));
    let (host, port) = hostport.split_once(':').unwrap_or((hostport, ""));
    is_host(host)
        && (port.is_empty() || port.parse::<u16>().is_ok_and(|p| p > 0))
        && path.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-' | b'/'))
        && !path.ends_with('/')
}

pub fn parse_target(b: &Value) -> Result<TargetInput, String> {
    let s = |k: &str| b.get(k).and_then(|v| v.as_str()).map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
    let port = |k: &str, d: u16| -> Result<u16, String> {
        match b.get(k) {
            None | Some(Value::Null) => Ok(d),
            Some(v) => v
                .as_u64()
                .or_else(|| v.as_str().and_then(|x| x.trim().parse().ok()))
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("{k}: a port between 1 and 65535")),
        }
    };
    let name = s("name").ok_or("name: give the target a name")?;
    if name.chars().count() > 60 {
        return Err("name: 60 characters at most".into());
    }
    let kind = s("kind").unwrap_or_else(|| "kamal".into());
    if kind == "coolify" {
        return Err("Coolify targets aren't in Forge native: add the machine itself (SSH with Docker) instead".into());
    }
    if !KINDS.contains(&kind.as_str()) {
        return Err(format!("kind: one of {}", KINDS.join(", ")));
    }
    let host = s("host");
    if let Some(h) = &host
        && !is_host(h)
    {
        return Err("host: a host name or IP".into());
    }
    if kind != "artefact" && host.is_none() {
        return Err("host: a host name or IP (tailnet name, LAN IP) is needed".into());
    }
    let ssh_user = s("sshUser").unwrap_or_else(|| "root".into());
    if !is_user(&ssh_user) {
        return Err("sshUser: a Unix user name".into());
    }
    let ssh_key = s("sshKey");
    if let Some(k) = &ssh_key
        && !is_key_name(k)
    {
        return Err("sshKey: a file name in your .ssh folder (like id_ed25519), not a path".into());
    }
    let domain = s("domain").map(|d| d.to_lowercase());
    if let Some(d) = &domain
        && !is_host(d)
    {
        return Err("domain: a domain like apps.example.com".into());
    }
    let url = s("url");
    if let Some(u) = &url
        && !((u.starts_with("http://") || u.starts_with("https://")) && !u.contains(char::is_whitespace) && u.len() > 8)
    {
        return Err("url: an http:// or https:// address".into());
    }
    let registry = s("registry");
    if let Some(r) = &registry
        && !is_registry(r)
    {
        return Err("registry: a registry host like registry.example.com:5000".into());
    }
    let arch = s("arch").unwrap_or_else(|| "amd64".into());
    if arch != "amd64" && arch != "arm64" {
        return Err("arch: amd64 or arm64".into());
    }
    Ok(TargetInput { name, kind, host, ssh_user, ssh_port: port("sshPort", 22)?, ssh_key, domain, http_port: port("httpPort", 80)?, url, registry, arch })
}

/// Health paths reach a remote shell (quoted) and an HTTP request line: a plain path only.
pub fn is_health_path(p: &str) -> bool {
    p.starts_with('/') && p.len() <= 200 && p.bytes().all(|c| c.is_ascii_alphanumeric() || b"/._~-?=&%+".contains(&c))
}

// images ----------------------------------------------------------------------------------------------------------

fn slug(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let mut o = out.trim_matches('-').to_string();
    while o.contains("--") {
        o = o.replace("--", "-");
    }
    o
}

/// The image repository (and container name stem): `<project>-<service>`, or `<project>` when they match.
pub fn image_repo(project: &str, service: &str) -> String {
    let p = Some(slug(project)).filter(|x| !x.is_empty()).unwrap_or_else(|| "app".into());
    let s = Some(slug(service)).filter(|x| !x.is_empty()).unwrap_or_else(|| "app".into());
    if s == p {
        return p;
    }
    let mut r = format!("{p}-{s}");
    r.truncate(120);
    r.trim_end_matches('-').to_string()
}

/// (year, month, day) of days since 1970-01-01 (Howard Hinnant's civil_from_days).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn parts(ms: u64) -> (i64, u32, u32, u64, u64, u64) {
    let secs = ms / 1000;
    let (y, mo, d) = civil((secs / 86_400) as i64);
    let t = secs % 86_400;
    (y, mo, d, t / 3600, t % 3600 / 60, t % 60)
}

/// UTC `yyyymmddhhmmss`.
pub fn stamp(ms: u64) -> String {
    let (y, mo, d, h, mi, s) = parts(ms);
    format!("{y:04}{mo:02}{d:02}{h:02}{mi:02}{s:02}")
}

/// UTC ISO time, for log lines.
pub fn iso(ms: u64) -> String {
    let (y, mo, d, h, mi, s) = parts(ms);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// The image tag: the commit (12 characters), plus `-dirty-<utc time>` with uncommitted changes (two dirty builds
/// of one commit never share a tag), or `nogit-<time>` outside git.
pub fn image_version(sha: Option<&str>, dirty: bool, at_ms: u64) -> String {
    let sha = sha.map(str::trim).filter(|s| (7..=40).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_hexdigit()));
    match sha {
        None => format!("nogit-{}", stamp(at_ms)),
        Some(s) => {
            let s = s[..12.min(s.len())].to_lowercase();
            if dirty { format!("{s}-dirty-{}", stamp(at_ms)) } else { s }
        }
    }
}

pub fn is_tag(v: &str) -> bool {
    let b = v.as_bytes();
    !b.is_empty() && b.len() <= 128 && (b[0].is_ascii_alphanumeric() || b[0] == b'_') && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// `<repo>:<version>`, or `<registry>/<repo>:<version>` when the target names a registry.
pub fn image_ref(registry: Option<&str>, repo: &str, version: &str) -> Result<String, String> {
    if !is_tag(version) {
        return Err(format!("not an image tag: {version}"));
    }
    Ok(match registry.map(|r| r.trim_end_matches('/')).filter(|r| !r.is_empty()) {
        Some(r) => format!("{r}/{repo}:{version}"),
        None => format!("{repo}:{version}"),
    })
}

// builds ----------------------------------------------------------------------------------------------------------

/// Frontend frameworks (as scout names them) whose production build is a folder of files: (output, build script).
pub fn static_out(framework: &str) -> Option<(&'static str, &'static str)> {
    Some(match framework {
        "vite" => ("dist", "build"),
        "react-scripts" => ("build", "build"),
        "astro" => ("dist", "build"),
        "next" => ("out", "build"),
        "@sveltejs/kit" => ("build", "build"),
        "@angular/cli" => ("dist", "build"),
        "@11ty/eleventy" => ("_site", "build"),
        "@docusaurus/core" => ("build", "build"),
        "hugo" => ("public", ""),
        "static" => (".", ""),
        _ => return None,
    })
}

#[derive(Clone, Debug, PartialEq)]
pub enum BuildHow {
    /// The repo's own Dockerfile.
    Dockerfile,
    /// A frontend built in Node (or Hugo) and served by Caddy, in an image Forge writes.
    StaticImage(String),
    /// A Dockerfile Forge writes for a node / python / go service.
    Generated(String),
    /// Files built on this computer and copied to a Caddy folder (static targets).
    StaticFiles(String),
    None(String),
}

/// How a service becomes something a target runs: its own Dockerfile first; a frontend as files (static target) or a
/// Caddy image; else a Dockerfile Forge writes for the stack. Railpack (v2) is left out.
pub fn build_how(kind: &str, has_dockerfile: bool, framework: Option<&str>, stack: &str) -> BuildHow {
    let fw = framework.unwrap_or("").to_lowercase();
    if kind == "static" {
        return match static_out(&fw) {
            Some(_) => BuildHow::StaticFiles(fw),
            None => BuildHow::None(format!(
                "a static target serves a frontend build (Vite, Astro, Next export, Hugo, plain HTML...); this is {}",
                framework.unwrap_or("not one")
            )),
        };
    }
    if has_dockerfile {
        return BuildHow::Dockerfile;
    }
    if static_out(&fw).is_some() && fw != "next" {
        return BuildHow::StaticImage(fw);
    }
    match stack {
        "node" | "python" | "go" => BuildHow::Generated(stack.into()),
        "static" | "hugo" => BuildHow::StaticImage(if fw.is_empty() { stack.into() } else { fw }),
        s => BuildHow::None(format!("no Dockerfile, and Forge can't write one for a {s} project: add a Dockerfile to the service's folder")),
    }
}

/// The package manager a folder's lockfile names.
pub fn package_manager(names: &[String]) -> &'static str {
    let has = |n: &str| names.iter().any(|x| x == n);
    if has("pnpm-lock.yaml") {
        "pnpm"
    } else if has("yarn.lock") {
        "yarn"
    } else if has("bun.lockb") || has("bun.lock") {
        "bun"
    } else {
        "npm"
    }
}

pub fn install_cmd(pm: &str) -> &'static str {
    match pm {
        "pnpm" => "corepack enable && pnpm install --frozen-lockfile",
        "yarn" => "corepack enable && yarn install --frozen-lockfile",
        "bun" => "npm install -g bun && bun install",
        _ => "if [ -f package-lock.json ]; then npm ci; else npm install; fi",
    }
}

/// The same install, run on this computer through its shell (any OS): no `if`, no `corepack enable`.
pub fn local_install_cmd(pm: &str, has_lock: bool) -> String {
    match pm {
        "pnpm" => "pnpm install --frozen-lockfile".into(),
        "yarn" => "yarn install --frozen-lockfile".into(),
        "bun" => "bun install".into(),
        _ if has_lock => "npm ci".into(),
        _ => "npm install".into(),
    }
}

pub fn run_cmd(pm: &str) -> &'static str {
    match pm {
        "pnpm" => "pnpm run",
        "yarn" => "yarn run",
        "bun" => "bun run",
        _ => "npm run",
    }
}

pub const NODE_IMAGE: &str = "node:22-slim";
pub const HUGO_IMAGE: &str = "hugomods/hugo:exts-0.147.0";
pub const CADDY_IMAGE: &str = "caddy:2.10-alpine";

fn version_digits(v: &str) -> Option<String> {
    let d: String = v.trim().trim_start_matches('v').chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let d = d.trim_end_matches('.').to_string();
    (!d.is_empty()).then_some(d)
}

const GENERATED: &str = "# Generated by Forge for a deploy, in a temporary folder: not part of the repo.";

/// A static frontend: built in Node (or Hugo), served by Caddy on :80 with SPA fallback to index.html.
pub fn static_dockerfile(framework: &str, pm: &str, node: Option<&str>) -> String {
    let (out, build) = static_out(framework).unwrap_or(("dist", "build"));
    let mut l = vec![GENERATED.to_string()];
    match framework {
        "hugo" => l.extend([format!("FROM {HUGO_IMAGE} AS build"), "WORKDIR /src".into(), "COPY . .".into(), "RUN hugo --minify".into()]),
        "static" => l.extend(["FROM busybox:1.37 AS build".into(), "WORKDIR /src".into(), "COPY . .".into()]),
        _ => l.extend([
            format!("FROM {} AS build", node.and_then(version_digits).map(|v| format!("node:{v}-slim")).unwrap_or_else(|| NODE_IMAGE.into())),
            "WORKDIR /src".into(),
            "COPY . .".into(),
            format!("RUN {}", install_cmd(pm)),
            format!("RUN {} {build}", run_cmd(pm)),
        ]),
    }
    l.extend([
        String::new(),
        format!("FROM {CADDY_IMAGE}"),
        format!("COPY --from=build /src/{} /srv", if out == "." { "" } else { out }),
        r#"RUN printf '%s\n' ':80 {' '  root * /srv' '  encode gzip' '  try_files {path} {path}/ /index.html' '  file_server' '}' > /etc/caddy/Caddyfile"#.into(),
        "EXPOSE 80".into(),
        String::new(),
    ]);
    l.join("\n")
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppImage<'a> {
    pub stack: &'a str,
    /// node / python / go version from the repo (.nvmrc, .python-version, go.mod), when pinned.
    pub version: Option<&'a str>,
    pub pm: &'a str,
    /// What runs in production (`npm start`, `uvicorn main:app --host 0.0.0.0 --port 8002`).
    pub start: &'a str,
    pub port: Option<u16>,
}

/// A Dockerfile for a node / python / go service with none of its own.
pub fn app_dockerfile(o: &AppImage) -> String {
    let v = o.version.and_then(version_digits);
    let mut l = vec![GENERATED.to_string()];
    match o.stack {
        "go" => {
            l.push(format!("FROM golang:{} AS build", v.as_deref().unwrap_or("1.24")));
            l.extend(["WORKDIR /src".into(), "COPY . .".into(), "RUN CGO_ENABLED=0 go build -o /out/app .".into(), String::new()]);
            l.extend(["FROM gcr.io/distroless/static-debian12".into(), "COPY --from=build /out/app /app".into()]);
            if let Some(p) = o.port {
                l.extend([format!("ENV PORT={p}"), format!("EXPOSE {p}")]);
            }
            l.extend([r#"CMD ["/app"]"#.into(), String::new()]);
            return l.join("\n");
        }
        "python" => {
            l.push(format!("FROM python:{}-slim", v.as_deref().unwrap_or("3.12")));
            l.extend(["WORKDIR /app".into(), "COPY . .".into()]);
            l.push("RUN if [ -f requirements.txt ]; then pip install --no-cache-dir -r requirements.txt; elif [ -f pyproject.toml ]; then pip install --no-cache-dir .; fi".into());
            l.push("ENV PYTHONUNBUFFERED=1".into());
        }
        _ => {
            l.push(format!("FROM {}", v.map(|v| format!("node:{v}-slim")).unwrap_or_else(|| NODE_IMAGE.into())));
            l.extend(["WORKDIR /app".into(), "COPY . .".into()]);
            l.push(format!("RUN {}", install_cmd(o.pm)));
            l.push(format!("RUN {} build --if-present", run_cmd(o.pm)));
            l.push("ENV NODE_ENV=production".into());
        }
    }
    if let Some(p) = o.port {
        l.extend([format!("ENV PORT={p}"), format!("EXPOSE {p}")]);
    }
    l.push(format!("CMD {}", serde_json::json!(["sh", "-c", format!("exec {}", o.start)])));
    l.push(String::new());
    l.join("\n")
}

/// Kept out of every image Forge builds from a Dockerfile it wrote (the repo's own `.dockerignore` is added to it).
pub fn dockerignore(repo_own: Option<&str>) -> String {
    let mut l: Vec<String> = [".git", "node_modules", ".venv", "venv", "__pycache__", ".env", ".env.*", "*.pem", "target"].iter().map(|s| s.to_string()).collect();
    if let Some(own) = repo_own {
        l.extend(own.lines().map(str::trim).filter(|x| !x.is_empty() && !x.starts_with('#')).map(String::from));
    }
    l.push(String::new());
    l.join("\n")
}

/// The port an image listens on: the Dockerfile's first `EXPOSE`.
pub fn dockerfile_port(text: &str) -> Option<u16> {
    text.lines().map(str::trim).find_map(|l| {
        l.get(..7).filter(|p| p.eq_ignore_ascii_case("EXPOSE "))?;
        l[7..].split_whitespace().next()?.split('/').next()?.parse().ok()
    })
}

/// A dev command made fit for a container: no reload/debug flags, listening on every interface, no `uv run`.
pub fn prod_command(stack: &str, framework: Option<&str>, dev: &str, has_start_script: bool, pm: &str) -> String {
    if stack == "node" && has_start_script {
        return format!("{} start", if pm == "npm" { "npm" } else { pm });
    }
    let mut words: Vec<String> = dev
        .split_whitespace()
        .filter(|w| !matches!(*w, "--reload" | "--debug"))
        .map(|w| w.replace("127.0.0.1", "0.0.0.0").replace("localhost", "0.0.0.0"))
        .collect();
    while words.len() > 2 && matches!((words[0].as_str(), words[1].as_str()), ("uv" | "poetry" | "pipenv" | "pdm", "run")) {
        words.drain(..2);
    }
    if framework == Some("flask") && !words.iter().any(|w| w == "--host") {
        words.push("--host".into());
        words.push("0.0.0.0".into());
    }
    words.join(" ")
}

// prod databases --------------------------------------------------------------------------------------------------

pub const PROD_DB_KINDS: &[&str] = &["postgres", "valkey", "mongo", "mysql"];

/// The vault name (prod) of the password Forge makes for one database.
pub fn prod_password_name(kind: &str) -> String {
    format!("FORGE_PROD_{}_PASSWORD", kind.to_uppercase())
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProdDb {
    pub kind: String,
    /// Container (and host name on the `forge` network): `<repo>-<kind>`.
    pub name: String,
    pub image: String,
    pub volume_path: &'static str,
    /// What its env file holds: (NAME, value) with `{pw}` for the password.
    pub env: Vec<(String, String)>,
    pub cmd: Vec<String>,
    /// Probe run inside the container (its own sh expands the env).
    pub ready: &'static str,
    db: String,
    port: u16,
}

impl ProdDb {
    /// The connection string the app gets, written straight into the vault's prod environment.
    pub fn url(&self, pw: &str) -> String {
        let (h, d, p) = (&self.name, &self.db, self.port);
        match self.kind.as_str() {
            "postgres" => format!("postgres://app:{pw}@{h}:{p}/{d}"),
            "mysql" => format!("mysql://app:{pw}@{h}:{p}/{d}"),
            "mongo" => format!("mongodb://app:{pw}@{h}:{p}/{d}?authSource=admin"),
            _ => format!("redis://:{pw}@{h}:{p}/0"),
        }
    }

    pub fn env_with(&self, pw: &str) -> Vec<(String, String)> {
        self.env.iter().map(|(k, v)| (k.clone(), v.replace("{pw}", pw))).collect()
    }
}

pub fn prod_db(kind: &str, repo: &str) -> Option<ProdDb> {
    if !PROD_DB_KINDS.contains(&kind) {
        return None;
    }
    let name = format!("{repo}-{kind}");
    let db = repo.replace('-', "_");
    let image = crate::containers::kind(kind).map(|k| k.image.to_string()).unwrap_or_default();
    let e = |k: &str, v: &str| (k.to_string(), v.to_string());
    type Spec = (&'static str, Vec<(String, String)>, Vec<String>, &'static str, u16);
    let (volume_path, env, cmd, ready, port): Spec = match kind {
        "postgres" => ("/var/lib/postgresql/data", vec![e("POSTGRES_USER", "app"), e("POSTGRES_DB", &db), e("POSTGRES_PASSWORD", "{pw}")], vec![], "pg_isready -U app", 5432),
        "mysql" => (
            "/var/lib/mysql",
            vec![e("MYSQL_USER", "app"), e("MYSQL_DATABASE", &db), e("MYSQL_PASSWORD", "{pw}"), e("MYSQL_ROOT_PASSWORD", "{pw}")],
            vec![],
            "mysqladmin ping -h 127.0.0.1 -uroot -p\"$MYSQL_ROOT_PASSWORD\" --silent",
            3306,
        ),
        "mongo" => ("/data/db", vec![e("MONGO_INITDB_ROOT_USERNAME", "app"), e("MONGO_INITDB_ROOT_PASSWORD", "{pw}")], vec![], "mongosh --quiet --eval \"db.runCommand({ping:1}).ok\" | grep -q 1", 27017),
        _ => (
            "/data",
            vec![e("VALKEY_PASSWORD", "{pw}")],
            vec!["sh".into(), "-c".into(), "exec valkey-server --appendonly yes --requirepass \"$VALKEY_PASSWORD\"".into()],
            "valkey-cli -a \"$VALKEY_PASSWORD\" --no-auth-warning ping | grep -q PONG",
            6379,
        ),
    };
    Some(ProdDb { kind: kind.into(), name, image, volume_path, env, cmd, ready, db, port })
}

/// Names the app gets from the vault (prod): every valid name except Forge's own database passwords and PORT.
pub fn app_env_names(values: &std::collections::BTreeMap<String, String>) -> Vec<String> {
    values
        .keys()
        .filter(|n| crate::vault::valid_name(n) && n.as_str() != "PORT" && !(n.starts_with("FORGE_PROD_") && n.ends_with("_PASSWORD")))
        .cloned()
        .collect()
}

/// A docker `--env-file` body. Values with a line break can't go in one: their names come back to be reported.
pub fn env_file(pairs: &[(String, String)]) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut skipped = vec![];
    for (k, v) in pairs {
        if v.contains('\n') || v.contains('\r') {
            skipped.push(k.clone());
            continue;
        }
        out.push_str(&format!("{k}={v}\n"));
    }
    (out, skipped)
}

/// Values a static build may bake into public files: only the frameworks' public prefixes.
pub fn is_public_name(n: &str) -> bool {
    ["VITE_", "NEXT_PUBLIC_", "PUBLIC_", "REACT_APP_", "NUXT_PUBLIC_", "GATSBY_"].iter().any(|p| n.starts_with(p))
}

// URLs --------------------------------------------------------------------------------------------------------------

/// The host name an app gets on a target with a domain: `<project>.<domain>` for the main service.
pub fn proxy_host_for(domain: Option<&str>, project: &str, service: &str, primary: bool) -> Option<String> {
    let d = domain?;
    Some(format!("{}.{d}", if primary { slug(project) } else { image_repo(project, service) }))
}

/// Where the app opens after a deploy.
pub fn deploy_url(url: Option<&str>, host: Option<&str>, http_port: u16, proxy_host: Option<&str>) -> Option<String> {
    if let Some(u) = url {
        return Some(u.trim_end_matches('/').to_string());
    }
    let h = proxy_host.or(host)?;
    Some(format!("http://{h}{}", if http_port == 80 { String::new() } else { format!(":{http_port}") }))
}

/// Caddy's site address: the app's host name, or every host when the target has no domain.
pub fn site_address(proxy_host: Option<&str>) -> String {
    match proxy_host {
        Some(h) => format!("http://{h}"),
        None => ":80".into(),
    }
}

/// `http://host[:port]/path` -> (host, port, path). None for anything else (https goes through ureq).
pub fn parse_http_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hp, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match hp.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => (h, p.parse().ok()?),
        _ => (hp, 80),
    };
    (!host.is_empty()).then(|| (host.trim_matches(['[', ']']).to_string(), port, path.to_string()))
}

/// The health URL: a target with a domain is asked on its own host and port with the app's name in `Host` (the name
/// needn't resolve from here); an explicit target URL is fetched as is. Returns (url, Host header).
pub fn health_request(url: &str, target_url: Option<&str>, target_host: Option<&str>, http_port: u16, path: &str) -> (String, Option<String>) {
    let host = parse_http_url(url).map(|x| x.0);
    match (target_url, target_host, host) {
        (None, Some(t), Some(h)) if h != t => (format!("http://{t}:{http_port}{path}"), Some(h)),
        _ => (format!("{}{path}", url.trim_end_matches('/')), None),
    }
}

// artefacts -------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct ArtefactPlan {
    pub tool: &'static str,
    pub command: String,
    /// Where outputs land, relative to the service folder (`*` globs within one folder).
    pub outputs: Vec<&'static str>,
    pub note: Option<&'static str>,
}

pub const PLATFORMS: &[&str] = &["android", "ios", "linux", "windows", "macos", "web"];

/// One-shot builds for apps that ship as files (v2 `artefactPlan`, without the v2 manifest). iOS and macOS need a
/// Mac; desktop builds run on their own OS (Electron's Windows target also from Linux, with wine).
pub fn artefact_plan(deps: &[String], files: &[&str], platform: &str, host_os: &str) -> Result<ArtefactPlan, String> {
    let has = |d: &str| deps.iter().any(|x| x == d);
    let file = |f: &str| files.contains(&f);
    if !PLATFORMS.contains(&platform) {
        return Err(format!("platform: one of {}", PLATFORMS.join(", ")));
    }
    if platform == "ios" && host_os != "macos" {
        return Err("iOS apps need Xcode, which only runs on a Mac: Forge here can't build them. Build on a Mac (eas build --local there), or with EAS's cloud builds.".into());
    }
    if platform == "macos" && host_os != "macos" {
        return Err("macOS apps are built on a Mac (signing and notarising need one).".into());
    }
    if has("expo") || file("eas.json") {
        if platform != "android" && platform != "ios" {
            return Err("an Expo app builds for android or ios".into());
        }
        let out = if platform == "android" { "forge-artefacts/app.apk" } else { "forge-artefacts/app.ipa" };
        return Ok(ArtefactPlan {
            tool: "eas",
            command: format!("npx --yes eas-cli build --local --non-interactive --platform {platform} --output {out}"),
            outputs: vec!["forge-artefacts/*"],
            note: Some("Needs an Expo login on this computer (npx eas-cli login) and the Android SDK for android."),
        });
    }
    if file("pubspec.yaml") {
        let (cmd, out, note) = match platform {
            "android" => ("flutter build apk --release", "build/app/outputs/flutter-apk/*.apk", Some("Needs the Android SDK.")),
            "web" => ("flutter build web --release", "build/web", None),
            "linux" if host_os == "linux" => ("flutter build linux --release", "build/linux/x64/release/bundle", None),
            "windows" if host_os == "windows" => ("flutter build windows --release", "build/windows/x64/runner/Release", None),
            "macos" => ("flutter build macos --release", "build/macos/Build/Products/Release/*.app", None),
            p => return Err(format!("Flutter builds {p} on that OS only")),
        };
        return Ok(ArtefactPlan { tool: "flutter", command: cmd.into(), outputs: vec![out], note });
    }
    if file("src-tauri/tauri.conf.json") || has("@tauri-apps/cli") {
        if platform != host_os {
            return Err(format!("Tauri builds {platform} on that OS only"));
        }
        return Ok(ArtefactPlan {
            tool: "tauri",
            command: "npx --yes @tauri-apps/cli build".into(),
            outputs: match platform {
                "windows" => vec!["src-tauri/target/release/bundle/msi/*", "src-tauri/target/release/bundle/nsis/*"],
                "macos" => vec!["src-tauri/target/release/bundle/dmg/*"],
                _ => vec!["src-tauri/target/release/bundle/deb/*", "src-tauri/target/release/bundle/appimage/*", "src-tauri/target/release/bundle/rpm/*"],
            },
            note: Some("Needs Rust and the platform's webview libraries."),
        });
    }
    if has("electron-builder") || has("electron") {
        let ok = platform == host_os || (platform == "windows" && host_os == "linux");
        if !ok || platform == "web" || platform == "android" {
            return Err(format!("Electron builds {platform} on that OS only"));
        }
        let flag = match platform {
            "windows" => "--win",
            "macos" => "--mac",
            _ => "--linux",
        };
        return Ok(ArtefactPlan {
            tool: "electron-builder",
            command: format!("npx --yes electron-builder {flag}"),
            outputs: vec!["dist/*.AppImage", "dist/*.deb", "dist/*.exe", "dist/*.msi", "dist/*.dmg", "dist/*.snap"],
            note: (platform == "windows" && host_os == "linux").then_some("A Windows build from Linux needs wine."),
        });
    }
    Err("no Expo, Flutter, Tauri or Electron app found here: a Files target builds mobile and desktop apps. A website or server goes to an SSH machine with Docker, or a static site target".into())
}

/// `*` and `?` globs on one file name.
pub fn glob_match(pattern: &str, name: &str) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => go(&p[1..], n) || (!n.is_empty() && go(p, &n[1..])),
            (Some(b'?'), Some(_)) => go(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &n[1..]),
            _ => false,
        }
    }
    go(pattern.as_bytes(), name.as_bytes())
}

/// Built file names in URLs: plain names only.
pub fn is_plain_name(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && s.len() <= 200 && s.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// "Test SSH" output, judged: (works, what to tell the user).
pub fn judge_test(code: i32, out: &str, user: &str, host: &str, port: u16) -> (bool, String) {
    let last = out.lines().map(str::trim).rfind(|l| !l.is_empty() && !l.starts_with("FORGE_")).unwrap_or("").to_string();
    if let Some(l) = out.lines().find(|l| l.starts_with("FORGE_DOCKER_OK")) {
        let v = l.trim_start_matches("FORGE_DOCKER_OK").trim();
        return (true, format!("SSH works as {user}, and Docker {v} answers there."));
    }
    if code == 255 {
        return (false, ssh_failure(user, host, port, &last));
    }
    if out.contains("FORGE_NO_DOCKER") {
        return (false, format!("SSH works, but Docker isn't installed on {host}: install Docker Engine there."));
    }
    if out.contains("FORGE_NOT_IN_GROUP") {
        return (false, format!("SSH works, but {user} can't use Docker: add the user to the docker group (sudo usermod -aG docker {user}), then log in again. {last}"));
    }
    (false, format!("SSH works, but Docker doesn't answer for {user}: {last}"))
}

/// Why SSH (exit 255) didn't get in, in plain words: the machine can't be reached at all (off, wrong address, not on
/// the tailnet), the name doesn't resolve, nothing listens on the port, or it answered but refused this computer's key.
pub fn ssh_failure(user: &str, host: &str, port: u16, last: &str) -> String {
    let l = last.to_lowercase();
    let hint = if l.contains("timed out") || l.contains("no route to host") || l.contains("network is unreachable") || l.contains("host is down") {
        format!("{host} doesn't answer: is the machine on, and is the address right (same network or tailnet as this computer)?")
    } else if l.contains("could not resolve") || l.contains("name or service not known") || l.contains("nodename nor servname") || l.contains("no such host") {
        format!("the name {host} doesn't resolve: check the spelling, or use its IP or tailnet name")
    } else if l.contains("connection refused") {
        format!("{host} is up, but nothing accepts SSH on port {port}: is the SSH server running there, and is the port right?")
    } else if l.contains("host key verification failed") || l.contains("remote host identification has changed") {
        format!("{host}'s host key changed since this computer last saw it: if that's expected, remove its line from your .ssh/known_hosts")
    } else {
        "add this computer's public key to that user's authorized_keys".to_string()
    };
    let stop = if hint.ends_with('?') { "" } else { "." };
    if last.is_empty() { format!("SSH to {user}@{host}:{port} failed: {hint}{stop}") } else { format!("SSH to {user}@{host}:{port} failed: {hint}{stop} ({last})") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn steps_and_rollback_machine() {
        assert_eq!(planned_steps("kamal").len(), 5);
        assert_eq!(planned_steps("artefact"), vec![Step::Build, Step::Artefacts]);
        assert_eq!(next_step("kamal", Step::Build, true, false), (Step::Push, "running"));
        assert_eq!(next_step("kamal", Step::Push, true, false), (Step::Databases, "running"));
        assert_eq!(next_step("static", Step::Push, true, false), (Step::Deploy, "running"));
        assert_eq!(next_step("kamal", Step::Health, true, true), (Step::Done, "healthy"));
        assert_eq!(next_step("kamal", Step::Deploy, false, true), (Step::Done, "failed"), "before the switch the old one still serves");
        assert_eq!(next_step("kamal", Step::Health, false, true), (Step::Rollback, "running"));
        assert_eq!(next_step("kamal", Step::Health, false, false), (Step::Done, "failed"));
        assert_eq!(next_step("kamal", Step::Rollback, true, true), (Step::Done, "rolled-back"));
        assert_eq!(next_step("kamal", Step::Rollback, false, true), (Step::Done, "failed"));
        assert_eq!(next_step("artefact", Step::Artefacts, true, false), (Step::Done, "healthy"));
    }

    #[test]
    fn tags() {
        let at = 1_762_430_400_000; // 2025-11-06T12:00:00Z
        assert_eq!(stamp(at), "20251106120000");
        assert_eq!(iso(at), "2025-11-06T12:00:00Z");
        assert_eq!(stamp(951_782_400_000), "20000229000000");
        let sha = "0123456789ABCDEF0123456789abcdef01234567";
        assert_eq!(image_version(Some(sha), false, at), "0123456789ab");
        assert_eq!(image_version(Some(sha), true, at), "0123456789ab-dirty-20251106120000");
        assert_eq!(image_version(None, true, at), "nogit-20251106120000");
        assert_eq!(image_version(Some("not a sha"), false, at), "nogit-20251106120000");
        assert_eq!(image_repo("Shop", "web"), "shop-web");
        assert_eq!(image_repo("shop", "shop"), "shop");
        assert_eq!(image_repo("My App_2", ""), "my-app-2-app");
        assert_eq!(image_ref(None, "shop-web", "abc").unwrap(), "shop-web:abc");
        assert_eq!(image_ref(Some("reg.example.com:5000/"), "shop-web", "abc").unwrap(), "reg.example.com:5000/shop-web:abc");
        assert!(image_ref(None, "x", "-bad tag").is_err());
    }

    #[test]
    fn targets_are_checked() {
        let t = parse_target(&json!({"name": "Home PC", "host": "pc.tail1234.ts.net", "sshUser": "ada", "sshPort": "2222", "sshKey": "id_ed25519"})).unwrap();
        assert_eq!((t.kind.as_str(), t.ssh_port, t.http_port, t.arch.as_str()), ("kamal", 2222, 80, "amd64"));
        assert!(parse_target(&json!({"name": "x", "host": "-oProxyCommand=evil"})).is_err());
        assert!(parse_target(&json!({"name": "x", "host": "h", "sshUser": "root; rm"})).is_err());
        assert!(parse_target(&json!({"name": "x", "host": "h", "sshKey": "../id_rsa"})).is_err());
        assert!(parse_target(&json!({"name": "x", "kind": "kamal"})).unwrap_err().contains("host"));
        assert!(parse_target(&json!({"name": "x", "kind": "coolify"})).unwrap_err().contains("Coolify"));
        assert!(parse_target(&json!({"name": "files", "kind": "artefact"})).is_ok());
        assert!(parse_target(&json!({"name": "x", "host": "h", "registry": "reg.example.com:5000/team"})).is_ok());
        assert!(parse_target(&json!({"name": "x", "host": "h", "registry": "-x"})).is_err());
        assert!(parse_target(&json!({"name": "x", "host": "h", "url": "javascript:x"})).is_err());
        assert!(is_health_path("/healthz?x=1") && !is_health_path("/a b") && !is_health_path("x") && !is_health_path("/'$(x)"));
    }

    #[test]
    fn build_choices() {
        assert_eq!(build_how("kamal", true, Some("vite"), "node"), BuildHow::Dockerfile);
        assert_eq!(build_how("kamal", false, Some("vite"), "node"), BuildHow::StaticImage("vite".into()));
        assert_eq!(build_how("kamal", false, Some("next"), "node"), BuildHow::Generated("node".into()));
        assert_eq!(build_how("kamal", false, Some("fastapi"), "python"), BuildHow::Generated("python".into()));
        assert_eq!(build_how("kamal", false, None, "go"), BuildHow::Generated("go".into()));
        assert_eq!(build_how("kamal", false, Some("static"), "static"), BuildHow::StaticImage("static".into()));
        assert!(matches!(build_how("kamal", false, None, "rust"), BuildHow::None(_)));
        assert_eq!(build_how("static", true, Some("astro"), "node"), BuildHow::StaticFiles("astro".into()));
        assert!(matches!(build_how("static", false, Some("express"), "node"), BuildHow::None(_)));
        assert_eq!(package_manager(&["pnpm-lock.yaml".into()]), "pnpm");
        assert_eq!(package_manager(&[]), "npm");
    }

    #[test]
    fn dockerfiles() {
        let s = static_dockerfile("vite", "pnpm", Some("v20.11.1"));
        assert!(s.contains("FROM node:20.11.1-slim AS build") && s.contains("pnpm install --frozen-lockfile") && s.contains("pnpm run build"));
        assert!(s.contains("COPY --from=build /src/dist /srv") && s.contains(CADDY_IMAGE) && s.contains("EXPOSE 80"));
        assert!(static_dockerfile("hugo", "npm", None).contains("RUN hugo --minify"));
        assert!(static_dockerfile("static", "npm", None).contains("COPY --from=build /src/ /srv"));
        let n = app_dockerfile(&AppImage { stack: "node", version: None, pm: "npm", start: "npm start", port: Some(3000) });
        assert!(n.contains("FROM node:22-slim") && n.contains("npm ci") && n.contains("ENV PORT=3000") && n.contains(r#"CMD ["sh","-c","exec npm start"]"#), "{n}");
        let p = app_dockerfile(&AppImage { stack: "python", version: Some("3.11"), pm: "npm", start: "uvicorn main:app --host 0.0.0.0 --port 8002", port: Some(8002) });
        assert!(p.contains("FROM python:3.11-slim") && p.contains("requirements.txt") && p.contains("EXPOSE 8002"));
        let g = app_dockerfile(&AppImage { stack: "go", version: Some("1.23"), pm: "npm", start: "", port: Some(8080) });
        assert!(g.contains("FROM golang:1.23 AS build") && g.contains("distroless") && g.contains(r#"CMD ["/app"]"#));
        assert_eq!(dockerfile_port("FROM x\nexpose 8080/tcp\n"), Some(8080));
        assert_eq!(dockerfile_port("FROM x\n"), None);
        let ig = dockerignore(Some("# c\ncoverage\n"));
        assert!(ig.contains(".env\n") && ig.contains("node_modules") && ig.contains("coverage"));
    }

    #[test]
    fn prod_commands() {
        assert_eq!(prod_command("node", Some("express"), "npm run dev", true, "npm"), "npm start");
        assert_eq!(prod_command("node", Some("express"), "pnpm run dev", true, "pnpm"), "pnpm start");
        assert_eq!(prod_command("python", Some("fastapi"), "uv run uvicorn main:app --reload --host 127.0.0.1 --port 8002", false, "npm"), "uvicorn main:app --host 0.0.0.0 --port 8002");
        assert_eq!(prod_command("python", Some("flask"), "flask --app app run --debug --port 5001", false, "npm"), "flask --app app run --port 5001 --host 0.0.0.0");
        assert_eq!(prod_command("python", Some("django"), "python manage.py runserver 127.0.0.1:8001", false, "npm"), "python manage.py runserver 0.0.0.0:8001");
    }

    #[test]
    fn databases_and_env() {
        let pg = prod_db("postgres", "shop-api").unwrap();
        assert_eq!(pg.name, "shop-api-postgres");
        assert_eq!(pg.url("pw1"), "postgres://app:pw1@shop-api-postgres:5432/shop_api");
        assert!(pg.env_with("pw1").contains(&("POSTGRES_PASSWORD".into(), "pw1".into())));
        assert!(!pg.image.is_empty());
        assert_eq!(prod_db("valkey", "s").unwrap().url("p"), "redis://:p@s-valkey:6379/0");
        assert!(prod_db("mongo", "s").unwrap().url("p").ends_with("?authSource=admin"));
        assert!(prod_db("kafka", "s").is_none());
        assert_eq!(prod_password_name("postgres"), "FORGE_PROD_POSTGRES_PASSWORD");
        let mut v = std::collections::BTreeMap::new();
        for k in ["DATABASE_URL", "PORT", "FORGE_PROD_POSTGRES_PASSWORD", "bad-name", "API_KEY"] {
            v.insert(k.to_string(), "x".to_string());
        }
        assert_eq!(app_env_names(&v), vec!["API_KEY".to_string(), "DATABASE_URL".to_string()]);
        let (body, skipped) = env_file(&[("A".into(), "1".into()), ("KEY".into(), "line1\nline2".into())]);
        assert_eq!((body.as_str(), skipped), ("A=1\n", vec!["KEY".to_string()]));
        assert!(is_public_name("VITE_API") && !is_public_name("SECRET"));
    }

    #[test]
    fn urls() {
        assert_eq!(proxy_host_for(Some("apps.example.com"), "Shop", "web", true).as_deref(), Some("shop.apps.example.com"));
        assert_eq!(proxy_host_for(Some("apps.example.com"), "shop", "api", false).as_deref(), Some("shop-api.apps.example.com"));
        assert_eq!(proxy_host_for(None, "shop", "api", true), None);
        assert_eq!(deploy_url(None, Some("pc"), 80, None).as_deref(), Some("http://pc"));
        assert_eq!(deploy_url(None, Some("pc"), 8080, Some("shop.x.dev")).as_deref(), Some("http://shop.x.dev:8080"));
        assert_eq!(deploy_url(Some("https://shop.ts.net/"), Some("pc"), 80, None).as_deref(), Some("https://shop.ts.net"));
        assert_eq!(site_address(None), ":80");
        assert_eq!(site_address(Some("a.b")), "http://a.b");
        assert_eq!(parse_http_url("http://pc:8080/x?y"), Some(("pc".into(), 8080, "/x?y".into())));
        assert_eq!(parse_http_url("http://pc"), Some(("pc".into(), 80, "/".into())));
        assert_eq!(parse_http_url("https://pc"), None);
        assert_eq!(health_request("http://shop.x.dev", None, Some("pc"), 80, "/up"), ("http://pc:80/up".into(), Some("shop.x.dev".into())));
        assert_eq!(health_request("http://pc", None, Some("pc"), 80, "/"), ("http://pc/".into(), None));
        assert_eq!(health_request("https://a.ts.net", Some("https://a.ts.net"), Some("pc"), 80, "/"), ("https://a.ts.net/".into(), None));
    }

    #[test]
    fn artefacts() {
        let deps = |d: &[&str]| d.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(artefact_plan(&deps(&["expo"]), &[], "ios", "linux").unwrap_err().contains("Mac"));
        let e = artefact_plan(&deps(&["expo"]), &[], "android", "windows").unwrap();
        assert_eq!(e.tool, "eas");
        assert!(e.command.contains("--platform android"));
        assert_eq!(artefact_plan(&[], &["pubspec.yaml"], "android", "linux").unwrap().tool, "flutter");
        assert!(artefact_plan(&[], &["pubspec.yaml"], "windows", "linux").is_err());
        assert!(artefact_plan(&deps(&["@tauri-apps/cli"]), &[], "windows", "windows").is_ok());
        assert!(artefact_plan(&deps(&["@tauri-apps/cli"]), &[], "windows", "linux").is_err());
        assert!(artefact_plan(&deps(&["electron"]), &[], "windows", "linux").unwrap().note.is_some());
        assert!(artefact_plan(&[], &[], "linux", "linux").is_err());
        assert!(glob_match("*.apk", "app-release.apk") && !glob_match("*.apk", "app.aab") && glob_match("a?c", "abc"));
        assert!(is_plain_name("app.apk") && !is_plain_name("..") && !is_plain_name("a/b"));
    }

    #[test]
    fn ssh_test_judged() {
        assert!(judge_test(0, "FORGE_DOCKER_OK 27.3.1\n", "ada", "pc", 22).0);
        let (ok, m) = judge_test(255, "Permission denied (publickey).\n", "ada", "pc", 22);
        assert!(!ok && m.contains("authorized_keys") && m.contains("Permission denied"));
        assert!(judge_test(3, "permission denied while trying to connect to the Docker daemon socket\nFORGE_NOT_IN_GROUP\n", "ada", "pc", 22).1.contains("docker group"));
        assert!(judge_test(3, "FORGE_NO_DOCKER\n", "ada", "pc", 22).1.contains("isn't installed"));
        let (ok, m) = judge_test(255, "ssh: connect to host 192.0.2.1 port 22: Connection timed out\n", "deploy", "192.0.2.1", 22);
        assert!(!ok && m.contains("doesn't answer") && !m.contains("authorized_keys"), "{m}");
        assert!(judge_test(255, "ssh: Could not resolve hostname nope: Name or service not known\n", "u", "nope", 22).1.contains("doesn't resolve"));
        assert!(judge_test(255, "ssh: connect to host pc port 2222: Connection refused\n", "u", "pc", 2222).1.contains("nothing accepts SSH on port 2222"));
        assert!(judge_test(255, "", "u", "pc", 22).1.ends_with("authorized_keys."));
    }
}
