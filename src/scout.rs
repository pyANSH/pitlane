//! Scout: a folder in, its services and databases out. Reads files only (never runs anything). Ports the v2 rules:
//! Node (npm/pnpm/yarn/bun, dev-script order, framework ports, vite `server.port`, fan-out scripts skipped,
//! workspaces), Python (Django, FastAPI/Starlette, Flask, Litestar, Streamlit, Gradio), Go, Rust, Deno, PHP/Laravel,
//! Ruby/Rails, Elixir/Phoenix, JVM (Spring, Gradle, Maven), .NET, Hugo, static sites, compose files.
//! Hand-written matching, no regex engine: keeps the binary small.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ScoutService {
    pub name: String,
    pub kind: String,
    pub cwd: String,
    pub command: String,
    pub port: Option<u16>,
    pub framework: Option<String>,
    pub stack: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Default)]
pub struct Scout {
    pub stack: String,
    pub stacks: Vec<String>,
    pub package_manager: Option<String>,
    pub services: Vec<ScoutService>,
    pub resources: Vec<String>, // postgres, valkey, mongo, mysql, ...
    pub env_files: Vec<String>,
    pub tools: Vec<(String, String)>, // (tool, version)
}

pub const SKIP_DIRS: &[&str] = &[
    "node_modules", ".git", "dist", "build", ".next", "venv", ".venv", "__pycache__", "coverage", "public", "static",
    "assets", "docs", "test", "tests", "scripts", "target", "vendor", "obj", "bin", "_build", "deps", "android", "ios",
    "src-tauri", "Pods",
];

pub const MARKERS: &[&str] = &[
    "package.json", "requirements.txt", "pyproject.toml", "Pipfile", "setup.py", "environment.yml", "go.mod",
    "Cargo.toml", "manage.py", "pom.xml", "build.gradle", "build.gradle.kts", "composer.json", "artisan", "Gemfile",
    "config.ru", "mix.exs", "deno.json", "deno.jsonc", "pubspec.yaml", "global.json", "hugo.toml",
];

pub fn is_marker(name: &str, root: bool) -> bool {
    MARKERS.contains(&name)
        || [".csproj", ".fsproj", ".vbproj", ".sln"].iter().any(|e| name.ends_with(e))
        || (root
            && (name == "index.html"
                || name == "index.php"
                || name == "Dockerfile"
                || name.ends_with(".ipynb")
                || ((name.starts_with("compose") || name.starts_with("docker-compose"))
                    && (name.ends_with(".yml") || name.ends_with(".yaml")))))
}

/// Does this folder look like a project at all (for auto-link and the import list)?
pub fn looks_like_project(dir: &Path) -> bool {
    dir.join(".git").exists() || list(dir).iter().any(|n| is_marker(n, true))
}

fn list(dir: &Path) -> Vec<String> {
    fs::read_dir(dir).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default()
}

fn read(p: &Path) -> Option<String> {
    let m = fs::metadata(p).ok()?;
    if m.len() > 2_000_000 {
        return None;
    }
    fs::read_to_string(p).ok()
}

fn join(dir: &str, f: &str) -> String {
    if dir.is_empty() || dir == "." { f.to_string() } else { format!("{dir}/{f}") }
}

fn digits_after(s: &str, at: usize) -> Option<u16> {
    let rest = s[at..].trim_start_matches([' ', '=', ':', '"', '\'']);
    let d: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if (2..=5).contains(&d.len()) { d.parse().ok() } else { None }
}

/// `--port 4000`, `--port=4000`, `-p 4000`, `PORT=4000` (not `DEBUG_PORT=`).
pub fn port_in_command(cmd: &str) -> Option<u16> {
    for (i, _) in cmd.match_indices("--port") {
        if let Some(p) = digits_after(cmd, i + 6) {
            return Some(p);
        }
    }
    for (i, _) in cmd.match_indices("-p ") {
        if (i == 0 || cmd.as_bytes()[i - 1] == b' ')
            && let Some(p) = digits_after(cmd, i + 3)
        {
            return Some(p);
        }
    }
    // `${PORT:-8080}` (the default a script falls back to) and `python -m http.server 8080`.
    for (pat, skip) in [("PORT:-", 6), ("http.server ", 12)] {
        for (i, _) in cmd.match_indices(pat) {
            if let Some(p) = digits_after(cmd, i + skip) {
                return Some(p);
            }
        }
    }
    for (i, _) in cmd.match_indices("PORT=") {
        if (i == 0 || !cmd.as_bytes()[i - 1].is_ascii_alphanumeric() && cmd.as_bytes()[i - 1] != b'_')
            && let Some(p) = digits_after(cmd, i + 5)
        {
            return Some(p);
        }
    }
    None
}

/// `listen(4000)`, `PORT || 4000`, `PORT ?? 4000`, `port: 4000`, `:8080"` in Go/Rust source.
pub fn port_in_source(src: &str) -> Option<u16> {
    for pat in ["PORT || ", "PORT ?? ", "PORT||", "PORT??", ".listen(", "port: ", "port=", "port = ", "Addr: \":", "\"127.0.0.1:", "\"0.0.0.0:", "\":"] {
        for (i, _) in src.match_indices(pat) {
            if let Some(p) = digits_after(src, i + pat.len())
                && p >= 1000
            {
                return Some(p);
            }
        }
    }
    None
}

/// The `port` directly inside vite's `server: { ... }` block, not `server.hmr.port`.
pub fn vite_port(cfg: &str) -> Option<u16> {
    let start = cfg.find("server")?;
    let after = &cfg[start + 6..];
    let brace = after.find('{')?;
    if !after[..brace].trim().trim_end_matches(':').trim().is_empty() {
        return None;
    }
    let body = &after[brace + 1..];
    let mut depth = 1;
    let mut own = String::new();
    for c in body.chars() {
        match c {
            '{' | '[' | '(' => depth += 1,
            '}' | ']' | ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ if depth == 1 => own.push(c),
            _ => {}
        }
    }
    let i = own.find("port")?;
    digits_after(&own, i + 4)
}

/// Scripts that only fan out to other folders aren't a service: concurrently, turbo, `cd x && ...`, workspace runs.
pub fn fans_out(cmd: &str) -> bool {
    let w: Vec<&str> = cmd.split_whitespace().collect();
    let has = |s: &str| w.contains(&s);
    cmd.contains("concurrently")
        || cmd.contains("npm-run-all")
        || has("run-p")
        || has("run-s")
        || w.first().is_some_and(|f| ["turbo", "lerna", "nx"].contains(f))
        || w.windows(2).any(|p| ["turbo", "lerna", "nx"].contains(&p[0]) && !p[1].starts_with('-'))
        || w.first() == Some(&"cd")
        || cmd.contains("&& cd ")
        || (has("pnpm") && (has("-r") || has("--recursive") || has("-F") || has("--filter") || cmd.contains("--filter=")))
        || (has("yarn") && (has("workspaces") || has("workspace")))
        || (has("npm") && (has("--workspaces") || has("--workspace") || has("-ws") || has("-w")))
        || (has("bun") && (has("-F") || has("--filter")))
}

const FRAMEWORK_PORTS: &[(&str, u16)] = &[
    ("vite", 5173), ("next", 3000), ("nuxt", 3000), ("astro", 4321), ("react-scripts", 3000), ("@sveltejs/kit", 5173),
    ("@remix-run/dev", 3000), ("@angular/cli", 4200), ("@11ty/eleventy", 8080), ("@docusaurus/core", 3000),
    ("express", 3000), ("fastify", 3000), ("koa", 3000), ("hono", 3000), ("@nestjs/core", 3000), ("elysia", 3000),
];

/// Libraries that imply a database or queue.
fn resources_from_deps(deps: &[String], out: &mut BTreeSet<String>) {
    for d in deps {
        let d = d.to_lowercase();
        let kind = match d.as_str() {
            "pg" | "postgres" | "pg-promise" | "@prisma/client" | "psycopg" | "psycopg2" | "psycopg2-binary"
            | "asyncpg" | "drizzle-orm" | "@neondatabase/serverless" | "github.com/jackc/pgx/v5" | "github.com/lib/pq"
            | "sqlx" | "tokio-postgres" | "diesel" => "postgres",
            "redis" | "ioredis" | "bullmq" | "bull" | "celery" | "rq" | "github.com/redis/go-redis/v9" | "@upstash/redis" => "valkey",
            "mongodb" | "mongoose" | "pymongo" | "motor" | "go.mongodb.org/mongo-driver" | "mongodb-driver" => "mongo",
            "mysql" | "mysql2" | "pymysql" | "mysqlclient" | "github.com/go-sql-driver/mysql" => "mysql",
            "kafkajs" | "kafka-python" | "confluent-kafka" | "github.com/segmentio/kafka-go" => "kafka",
            "amqplib" | "pika" | "aio-pika" | "github.com/rabbitmq/amqp091-go" => "rabbitmq",
            "nats" | "nats-py" | "github.com/nats-io/nats.go" => "nats",
            "meilisearch" => "meilisearch",
            "@opensearch-project/opensearch" | "opensearch-py" => "opensearch",
            "nodemailer" => "mailpit",
            "@clickhouse/client" | "clickhouse-connect" => "clickhouse",
            _ => continue,
        };
        out.insert(kind.into());
    }
}

fn lockfile_manager(names: &[String]) -> Option<&'static str> {
    let has = |n: &str| names.iter().any(|x| x == n);
    if has("package-lock.json") {
        Some("npm")
    } else if has("pnpm-lock.yaml") {
        Some("pnpm")
    } else if has("bun.lockb") || has("bun.lock") {
        Some("bun")
    } else if has("yarn.lock") {
        Some("yarn")
    } else {
        None
    }
}

fn run_script(pm: Option<&str>, s: &str) -> String {
    match pm {
        Some("yarn") => format!("yarn {s}"),
        Some("pnpm") => format!("pnpm {s}"),
        Some("bun") => format!("bun run {s}"),
        _ => format!("npm run {s}"),
    }
}

fn svc(name: &str, cwd: &str, command: String, port: Option<u16>, framework: Option<&str>, stack: &str) -> ScoutService {
    ScoutService {
        name: name.into(),
        kind: "app".into(),
        cwd: if cwd.is_empty() { ".".into() } else { cwd.into() },
        command,
        port,
        framework: framework.map(String::from),
        stack: stack.into(),
    }
}

fn node(root: &Path, dir: &str, names: &[String], pm: Option<&str>, res: &mut BTreeSet<String>) -> Option<ScoutService> {
    let pkg: Value = serde_json::from_str(&read(&root.join(join(dir, "package.json")))?).ok()?;
    let mut deps: Vec<String> = Vec::new();
    for k in ["dependencies", "devDependencies"] {
        if let Some(o) = pkg[k].as_object() {
            deps.extend(o.keys().cloned());
        }
    }
    resources_from_deps(&deps, res);
    let has = |d: &str| deps.iter().any(|x| x == d);
    let scripts = pkg["scripts"].as_object();
    let script = ["dev", "start:dev", "develop", "start", "serve"]
        .into_iter()
        .find(|s| scripts.and_then(|o| o.get(*s)).and_then(|v| v.as_str()).is_some_and(|c| !fans_out(c)));
    if has("expo") || has("react-native") {
        return Some(svc("", dir, run_script(pm, script.unwrap_or("start")), Some(8081), Some("expo"), "node"));
    }
    if has("electron") && script.is_none() {
        return None;
    }
    let framework = FRAMEWORK_PORTS.iter().find(|(f, _)| has(f)).map(|(f, p)| (*f, *p));
    let script = script?;
    let body = scripts.and_then(|o| o.get(script)).and_then(|v| v.as_str()).unwrap_or("");
    let mut port = port_in_command(body);
    if port.is_none() && framework.map(|f| f.0) == Some("vite") {
        for cfg in ["vite.config.ts", "vite.config.js", "vite.config.mts", "vite.config.mjs"] {
            if let Some(p) = read(&root.join(join(dir, cfg))).and_then(|c| vite_port(&c)) {
                port = Some(p);
                break;
            }
        }
    }
    if port.is_none() && framework.is_none_or(|f| !matches!(f.0, "vite" | "next" | "nuxt" | "astro")) {
        for f in ["src/index.ts", "src/main.ts", "src/server.ts", "index.js", "server.js", "src/index.js", "src/app.ts", "app.js"] {
            if let Some(p) = read(&root.join(join(dir, f))).and_then(|s| port_in_source(&s)) {
                port = Some(p);
                break;
            }
        }
    }
    let port = port.or(framework.map(|f| f.1));
    let _ = names;
    Some(svc("", dir, run_script(pm, script), port, framework.map(|f| f.0), "node"))
}

fn python(root: &Path, dir: &str, names: &[String], res: &mut BTreeSet<String>) -> Option<ScoutService> {
    let has = |n: &str| names.iter().any(|x| x == n);
    let mut text = String::new();
    for f in ["pyproject.toml", "requirements.txt", "Pipfile", "setup.py", "environment.yml"] {
        if let Some(t) = read(&root.join(join(dir, f))) {
            text.push_str(&t.to_lowercase());
            text.push('\n');
        }
    }
    if text.is_empty() && !has("manage.py") {
        return None;
    }
    let deps: Vec<String> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'))
        .filter(|w| !w.is_empty())
        .map(String::from)
        .collect();
    resources_from_deps(&deps, res);
    let dep = |d: &str| deps.iter().any(|x| x == d);
    let uv = has("uv.lock");
    let poetry = text.contains("[tool.poetry]");
    let run = |c: &str| if uv { format!("uv run {c}") } else if poetry { format!("poetry run {c}") } else { c.to_string() };
    let entry = ["main.py", "app.py", "server.py", "api.py", "src/main.py", "app/main.py"]
        .into_iter()
        .find(|f| root.join(join(dir, f)).is_file());
    let module = |e: &str| e.trim_end_matches(".py").replace('/', ".");
    if has("manage.py") || dep("django") {
        return Some(svc("", dir, run("python manage.py runserver 127.0.0.1:8001"), Some(8001), Some("django"), "python"));
    }
    if dep("fastapi") || dep("starlette") {
        let m = entry.map(module).unwrap_or("main".into());
        return Some(svc("", dir, run(&format!("uvicorn {m}:app --reload --host 127.0.0.1 --port 8002")), Some(8002), Some("fastapi"), "python"));
    }
    if dep("flask") {
        let e = entry.unwrap_or("app.py");
        return Some(svc("", dir, run(&format!("flask --app {} run --debug --port 5001", e.trim_end_matches(".py"))), Some(5001), Some("flask"), "python"));
    }
    if dep("litestar") {
        let m = entry.map(module).unwrap_or("app".into());
        return Some(svc("", dir, run(&format!("litestar --app {m}:app run --reload --port 8003")), Some(8003), Some("litestar"), "python"));
    }
    if dep("streamlit") {
        let e = entry.unwrap_or("app.py");
        return Some(svc("", dir, run(&format!("streamlit run {e} --server.port 8501 --server.address 127.0.0.1 --server.headless true")), Some(8501), Some("streamlit"), "python"));
    }
    if dep("gradio") {
        let e = entry.unwrap_or("app.py");
        return Some(svc("", dir, run(&format!("python {e}")), Some(7860), Some("gradio"), "python"));
    }
    let e = entry?;
    let port = read(&root.join(join(dir, e))).and_then(|s| port_in_source(&s));
    Some(svc("", dir, run(&format!("python {e}")), port, None, "python"))
}

fn go(root: &Path, dir: &str, res: &mut BTreeSet<String>) -> Option<ScoutService> {
    let m = read(&root.join(join(dir, "go.mod")))?;
    let deps: Vec<String> = m.split_whitespace().map(String::from).collect();
    resources_from_deps(&deps, res);
    let main = if root.join(join(dir, "main.go")).is_file() {
        ".".to_string()
    } else {
        let cmd = root.join(join(dir, "cmd"));
        list(&cmd).into_iter().find(|n| cmd.join(n).join("main.go").is_file()).map(|n| format!("./cmd/{n}"))?
    };
    let src = read(&root.join(join(dir, if main == "." { "main.go".into() } else { format!("{}/main.go", &main[2..]) }.as_str())));
    let air = root.join(join(dir, ".air.toml")).is_file();
    let cmd = if air { "air".into() } else { format!("go run {main}") };
    Some(svc("", dir, cmd, src.and_then(|s| port_in_source(&s)).or(Some(8080)), None, "go"))
}

fn rust(root: &Path, dir: &str, res: &mut BTreeSet<String>) -> Option<ScoutService> {
    let t = read(&root.join(join(dir, "Cargo.toml")))?;
    if !t.contains("[package]") {
        return None;
    }
    let deps: Vec<String> = t.lines().filter_map(|l| l.split('=').next().map(|s| s.trim().to_string())).collect();
    resources_from_deps(&deps, res);
    let web = ["axum", "actix-web", "rocket", "warp", "poem", "tide", "salvo"].iter().find(|d| deps.iter().any(|x| x == *d));
    if web.is_none() && !root.join(join(dir, "src/main.rs")).is_file() {
        return None;
    }
    let port = read(&root.join(join(dir, "src/main.rs"))).and_then(|s| port_in_source(&s));
    Some(svc("", dir, "cargo run".into(), port.or(web.map(|_| 3000)), web.copied(), "rust"))
}

fn deno(root: &Path, dir: &str) -> Option<ScoutService> {
    let t = read(&root.join(join(dir, "deno.json"))).or_else(|| read(&root.join(join(dir, "deno.jsonc"))))?;
    let task = if t.contains("\"dev\"") { "dev" } else if t.contains("\"start\"") { "start" } else { return None };
    let port = if t.contains("fresh") { Some(8000) } else { port_in_command(&t).or(Some(8000)) };
    Some(svc("", dir, format!("deno task {task}"), port, t.contains("fresh").then_some("fresh"), "deno"))
}

fn php(root: &Path, dir: &str, names: &[String], res: &mut BTreeSet<String>) -> Option<ScoutService> {
    let has = |n: &str| names.iter().any(|x| x == n);
    if has("artisan") {
        if let Some(env) = read(&root.join(join(dir, ".env.example"))) {
            if env.contains("DB_CONNECTION=pgsql") {
                res.insert("postgres".into());
            } else if env.contains("DB_CONNECTION=mysql") {
                res.insert("mysql".into());
            }
        }
        return Some(svc("", dir, "php artisan serve --port 8010".into(), Some(8010), Some("laravel"), "php"));
    }
    if has("composer.json") || has("index.php") {
        let docroot = if root.join(join(dir, "public/index.php")).is_file() { "public" } else { "." };
        return Some(svc("", dir, format!("php -S 127.0.0.1:8011 -t {docroot}"), Some(8011), None, "php"));
    }
    None
}

fn ruby(root: &Path, dir: &str, names: &[String], res: &mut BTreeSet<String>) -> Option<ScoutService> {
    let g = read(&root.join(join(dir, "Gemfile")))?;
    let deps: Vec<String> = g.lines().filter_map(|l| l.trim().strip_prefix("gem ").map(|r| r.trim_matches(|c| c == '\'' || c == '"' || c == ' ').split(['\'', '"']).next().unwrap_or("").to_string())).collect();
    for (gem, kind) in [("pg", "postgres"), ("redis", "valkey"), ("sidekiq", "valkey"), ("mysql2", "mysql"), ("mongoid", "mongo")] {
        if deps.iter().any(|d| d == gem) {
            res.insert(kind.into());
        }
    }
    if deps.iter().any(|d| d == "rails") {
        return Some(svc("", dir, rails_cmd(WIN), Some(3010), Some("rails"), "ruby"));
    }
    if names.iter().any(|n| n == "config.ru") {
        return Some(svc("", dir, "bundle exec rackup -p 9292".into(), Some(9292), Some("rack"), "ruby"));
    }
    None
}

fn elixir(root: &Path, dir: &str) -> Option<ScoutService> {
    let m = read(&root.join(join(dir, "mix.exs")))?;
    if m.contains(":phoenix") {
        return Some(svc("", dir, "mix phx.server".into(), Some(4000), Some("phoenix"), "elixir"));
    }
    None
}

fn jvm(root: &Path, dir: &str, names: &[String], res: &mut BTreeSet<String>) -> Option<ScoutService> {
    let has = |n: &str| names.iter().any(|x| x == n);
    let gradle = has("build.gradle") || has("build.gradle.kts");
    let text = read(&root.join(join(dir, if gradle { if has("build.gradle") { "build.gradle" } else { "build.gradle.kts" } } else { "pom.xml" })))?;
    if text.contains("postgresql") {
        res.insert("postgres".into());
    }
    if text.contains("mysql") {
        res.insert("mysql".into());
    }
    if text.contains("data-redis") {
        res.insert("valkey".into());
    }
    let spring = text.contains("spring-boot");
    let cmd = jvm_cmd(WIN, gradle, spring, &|f| root.join(join(dir, f)).is_file())?;
    let port = read(&root.join(join(dir, "src/main/resources/application.properties")))
        .and_then(|p| p.find("server.port").and_then(|i| digits_after(&p, i + 11)))
        .or(Some(8080));
    Some(svc("", dir, cmd, port, spring.then_some("spring"), "jvm"))
}

/// The JVM run command: the project's wrapper when it has one (`gradlew.bat` / `mvnw.cmd` on Windows, which cmd.exe
/// runs), else the installed tool.
fn jvm_cmd(win: bool, gradle: bool, spring: bool, has: &dyn Fn(&str) -> bool) -> Option<String> {
    let wrapper = |unix: &str, w: &str, bare: &str| {
        let f = if win { w } else { unix };
        if has(f.trim_start_matches("./")) { f.to_string() } else { bare.to_string() }
    };
    Some(match (gradle, spring) {
        (true, true) => format!("{} bootRun", wrapper("./gradlew", "gradlew.bat", "gradle")),
        (true, false) => format!("{} run", wrapper("./gradlew", "gradlew.bat", "gradle")),
        (false, true) => format!("{} spring-boot:run", wrapper("./mvnw", "mvnw.cmd", "mvn")),
        (false, false) => return None,
    })
}

/// Commands Forge proposes must run on the OS it proposes them on: cmd.exe can't run `bin/rails` (a Ruby script named
/// by a Unix path), `''`, or `python3` (on Windows that name is usually the Microsoft Store stub).
const WIN: bool = cfg!(windows);

fn rails_cmd(win: bool) -> String {
    if win { "ruby bin/rails server -p 3010".into() } else { "bin/rails server -p 3010".into() }
}

fn static_cmd(win: bool, d: &str) -> String {
    format!("{} -m http.server 8090 --bind 127.0.0.1 --directory {d}", if win { "python" } else { "python3" })
}

fn jupyter_cmd(win: bool) -> String {
    format!("jupyter lab --no-browser --port 8888 --ServerApp.token={}", if win { "\"\"" } else { "''" })
}

fn dotnet(dir: &str, names: &[String]) -> Option<ScoutService> {
    names.iter().find(|n| n.ends_with(".csproj") || n.ends_with(".fsproj"))?;
    Some(svc("", dir, "dotnet watch run".into(), Some(5000), Some("aspnet"), "dotnet"))
}

fn hugo(dir: &str, names: &[String]) -> Option<ScoutService> {
    names.iter().find(|n| *n == "hugo.toml" || *n == "hugo.yaml")?;
    Some(svc("", dir, "hugo server --port 1313".into(), Some(1313), Some("hugo"), "hugo"))
}

/// Compose files: database images become resources (Forge provides them, on demand).
fn compose_resources(text: &str, out: &mut BTreeSet<String>) {
    for l in text.lines() {
        let l = l.trim();
        let Some(img) = l.strip_prefix("image:") else { continue };
        let img = img.trim().trim_matches(['"', '\'']).to_lowercase();
        let base = img.rsplit('/').next().unwrap_or("").split(':').next().unwrap_or("");
        let kind = match base {
            "postgres" | "pgvector" | "postgis" => "postgres",
            "redis" | "valkey" | "keydb" => "valkey",
            "mongo" | "mongodb" => "mongo",
            "mysql" | "mariadb" => "mysql",
            "rabbitmq" => "rabbitmq",
            "nats" => "nats",
            "mailpit" | "mailhog" => "mailpit",
            "meilisearch" => "meilisearch",
            "clickhouse-server" => "clickhouse",
            _ if base.contains("kafka") || base == "redpanda" => "kafka",
            _ => continue,
        };
        out.insert(kind.into());
    }
}

fn workspace_dirs(root: &Path) -> Vec<String> {
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let skip = |n: &str| n.starts_with('.') || SKIP_DIRS.contains(&n);
    for n in list(root) {
        if skip(&n) || !root.join(&n).is_dir() {
            continue;
        }
        if ["apps", "packages", "services"].contains(&n.as_str()) {
            for m in list(&root.join(&n)) {
                let d = format!("{n}/{m}");
                if !skip(&m) && list(&root.join(&d)).iter().any(|x| is_marker(x, false)) {
                    dirs.insert(d);
                }
            }
        } else if list(&root.join(&n)).iter().any(|x| is_marker(x, false)) {
            dirs.insert(n);
        }
    }
    dirs.into_iter().collect()
}

pub fn scout(root: &Path) -> Scout {
    let mut out = Scout::default();
    let mut res = BTreeSet::new();
    let root_names = list(root);
    let pm = lockfile_manager(&root_names);
    out.package_manager = pm.map(String::from);
    let mut folders = vec![String::new()];
    folders.extend(workspace_dirs(root));
    let mut stacks = BTreeSet::new();
    for dir in &folders {
        let names = if dir.is_empty() { root_names.clone() } else { list(&root.join(dir)) };
        let has = |n: &str| names.iter().any(|x| x == n);
        let pm_here = lockfile_manager(&names).or(pm);
        let found = None
            .or_else(|| php(root, dir, &names, &mut res).filter(|_| has("composer.json") || has("artisan") || (dir.is_empty() && has("index.php"))))
            .or_else(|| ruby(root, dir, &names, &mut res))
            .or_else(|| elixir(root, dir))
            .or_else(|| dotnet(dir, &names))
            .or_else(|| jvm(root, dir, &names, &mut res))
            .or_else(|| deno(root, dir))
            .or_else(|| if has("package.json") { node(root, dir, &names, pm_here, &mut res) } else { None })
            .or_else(|| python(root, dir, &names, &mut res))
            .or_else(|| if has("go.mod") { go(root, dir, &mut res) } else { None })
            .or_else(|| if has("Cargo.toml") { rust(root, dir, &mut res) } else { None })
            .or_else(|| hugo(dir, &names));
        if let Some(mut s) = found {
            stacks.insert(s.stack.clone());
            s.name = if dir.is_empty() {
                if s.framework.as_deref().is_some_and(|f| FRAMEWORK_PORTS[..10].iter().any(|(x, _)| *x == f)) { "web".into() } else { "app".into() }
            } else {
                crate::store::slug(dir.rsplit('/').next().unwrap_or(dir))
            };
            out.services.push(s);
        }
        for n in &names {
            if (n.starts_with("compose") || n.starts_with("docker-compose")) && (n.ends_with(".yml") || n.ends_with(".yaml"))
                && let Some(t) = read(&root.join(join(dir, n)))
            {
                compose_resources(&t, &mut res);
            }
            if n.starts_with(".env") && dir.is_empty() {
                out.env_files.push(n.clone());
            }
        }
    }
    if out.services.is_empty() && (root.join("index.html").is_file() || root.join("public/index.html").is_file()) {
        let d = if root.join("index.html").is_file() { "." } else { "public" };
        out.services.push(svc("web", ".", static_cmd(WIN, d), Some(8090), Some("static"), "static"));
        stacks.insert("static".into());
    }
    if out.services.is_empty() && root_names.iter().any(|n| n.ends_with(".ipynb")) {
        out.services.push(svc("notebook", ".", jupyter_cmd(WIN), Some(8888), Some("jupyter"), "python"));
        stacks.insert("python".into());
    }
    // Two services wanting the same port: later ones move up, the same way v2 resolved clashes.
    let mut used = BTreeSet::new();
    for s in &mut out.services {
        if let Some(mut p) = s.port {
            while !used.insert(p) {
                p += 1;
            }
            s.port = Some(p);
        }
    }
    let mut names = BTreeSet::new();
    for s in &mut out.services {
        let base = s.name.clone();
        let mut n = 2;
        while !names.insert(s.name.clone()) {
            s.name = format!("{base}-{n}");
            n += 1;
        }
    }
    for (f, tool) in [(".nvmrc", "node"), (".node-version", "node"), (".python-version", "python")] {
        if let Some(v) = read(&root.join(f)) {
            out.tools.push((tool.into(), v.trim().trim_start_matches('v').to_string()));
        }
    }
    out.stacks = stacks.into_iter().collect();
    out.stack = match out.stacks.len() {
        0 => "unknown".into(),
        1 => out.stacks[0].clone(),
        _ => "multi".into(),
    };
    out.resources = res.into_iter().collect();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(files: &[(&str, &str)]) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("forge-scout-{}", crate::vault::random_hex(5)));
        for (p, c) in files {
            let f = d.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, c).unwrap();
        }
        d
    }

    #[test]
    fn helpers() {
        assert_eq!(port_in_command("vite --port 4000"), Some(4000));
        assert_eq!(port_in_command("next dev -p 3005"), Some(3005));
        assert_eq!(port_in_command("DEBUG_PORT=9229 node x"), None);
        assert_eq!(port_in_command("PORT=4100 node x"), Some(4100));
        assert_eq!(port_in_command("python3 -m http.server ${PORT:-8080}"), Some(8080));
        assert_eq!(port_in_command("python3 -m http.server 8123"), Some(8123));
        assert_eq!(vite_port("export default { server: { hmr: { port: 1 }, port: 5180 } }"), Some(5180));
        assert_eq!(vite_port("export default { preview: { port: 1 } }"), None);
        assert!(fans_out("concurrently \"a\" \"b\""));
        assert!(fans_out("turbo dev"));
        assert!(!fans_out("next dev --turbo"));
        assert!(fans_out("pnpm -r dev"));
        assert!(fans_out("cd web && npm run dev"));
    }

    #[test]
    fn monorepo() {
        let d = repo(&[
            ("package.json", r#"{"scripts":{"dev":"concurrently a b"}}"#),
            ("pnpm-lock.yaml", ""),
            ("apps/web/package.json", r#"{"scripts":{"dev":"vite"},"devDependencies":{"vite":"6"}}"#),
            ("apps/web/vite.config.ts", "export default { server: { port: 5199 } }"),
            ("apps/api/package.json", r#"{"scripts":{"dev":"tsx watch src/index.ts"},"dependencies":{"fastify":"5","pg":"8","ioredis":"5"}}"#),
            ("apps/api/src/index.ts", "app.listen({ port: Number(process.env.PORT ?? 4001) })"),
            ("worker/pyproject.toml", "[project]\ndependencies=[\"fastapi\",\"uvicorn\"]\n"),
            ("worker/main.py", "app = FastAPI()"),
            ("worker/uv.lock", ""),
            ("compose.yml", "services:\n  db:\n    image: mongo:7\n"),
        ]);
        let s = scout(&d);
        let by = |n: &str| s.services.iter().find(|x| x.name == n).cloned().unwrap();
        assert_eq!(s.services.len(), 3, "{:?}", s.services);
        assert_eq!(by("web").port, Some(5199));
        assert_eq!(by("web").command, "pnpm dev");
        assert_eq!(by("web").cwd, "apps/web");
        assert_eq!(by("api").port, Some(4001));
        assert_eq!(by("worker").command, "uv run uvicorn main:app --reload --host 127.0.0.1 --port 8002");
        assert_eq!(s.resources, vec!["mongo", "postgres", "valkey"]);
        assert_eq!(s.stack, "multi");
        let _ = fs::remove_dir_all(d);
    }

    /// Every command scout proposes runs on Windows as typed (cmd.exe, no Unix shell needed), and Linux / macOS keep
    /// exactly what they had.
    #[test]
    fn proposals_run_on_windows() {
        use crate::command::{Plan, classify};
        let plain = |c: &str| assert_eq!(classify(c), Plan::Plain, "{c}");
        plain(&rails_cmd(true));
        plain(&static_cmd(true, "public"));
        plain(&jupyter_cmd(true));
        let all = |_: &str| true;
        let none = |_: &str| false;
        for (g, sp) in [(true, true), (true, false), (false, true)] {
            plain(&jvm_cmd(true, g, sp, &all).unwrap());
            plain(&jvm_cmd(true, g, sp, &none).unwrap());
        }
        assert_eq!(rails_cmd(false), "bin/rails server -p 3010");
        assert_eq!(static_cmd(false, "."), "python3 -m http.server 8090 --bind 127.0.0.1 --directory .");
        assert_eq!(jupyter_cmd(false), "jupyter lab --no-browser --port 8888 --ServerApp.token=''");
        assert_eq!(jvm_cmd(false, true, true, &all).unwrap(), "./gradlew bootRun");
        assert_eq!(jvm_cmd(false, false, true, &all).unwrap(), "./mvnw spring-boot:run");
        assert_eq!(jvm_cmd(true, true, true, &all).unwrap(), "gradlew.bat bootRun");
        // Whole scouts of many stacks: on Windows, nothing needs a Unix shell.
        let d = repo(&[
            ("web/package.json", r#"{"scripts":{"dev":"vite"},"devDependencies":{"vite":"6"}}"#),
            ("api/pyproject.toml", "[project]\ndependencies=[\"fastapi\"]\n"),
            ("api/main.py", ""),
            ("dj/manage.py", ""),
            ("dj/requirements.txt", "django\n"),
            ("rb/Gemfile", "gem 'rails'\n"),
            ("jv/build.gradle", "id 'org.springframework.boot' // spring-boot\n"),
            ("jv/gradlew", ""),
            ("jv/gradlew.bat", ""),
            ("go/go.mod", "module x\n"),
            ("go/main.go", ""),
            ("rs/Cargo.toml", "[package]\nname=\"x\"\n[dependencies]\naxum = \"0.7\"\n"),
            ("php/artisan", ""),
            ("ex/mix.exs", ":phoenix"),
            ("net/App.csproj", ""),
            ("hu/hugo.toml", ""),
            ("dn/deno.json", r#"{"tasks":{"dev":"deno run -A main.ts"}}"#),
        ]);
        let s = scout(&d);
        assert!(s.services.len() >= 12, "{:?}", s.services);
        if cfg!(windows) {
            for x in &s.services {
                plain(&x.command);
            }
        }
        let _ = fs::remove_dir_all(d);
        for files in [&[("index.html", "<h1>hi</h1>")][..], &[("nb.ipynb", "{}")][..]] {
            let d = repo(files);
            let s = scout(&d);
            if cfg!(windows) {
                plain(&s.services[0].command);
            } else {
                assert!(s.services[0].command.starts_with(if files[0].0 == "index.html" { "python3 -m http.server" } else { "jupyter lab" }));
            }
            let _ = fs::remove_dir_all(d);
        }
    }

    #[test]
    fn single_go_and_static() {
        let d = repo(&[("go.mod", "module x\nrequire github.com/jackc/pgx/v5 v5.0.0\n"), ("main.go", "http.ListenAndServe(\":8099\", nil)")]);
        let s = scout(&d);
        assert_eq!(s.services[0].command, "go run .");
        assert_eq!(s.services[0].port, Some(8099));
        assert_eq!(s.resources, vec!["postgres"]);
        let _ = fs::remove_dir_all(d);
        let d = repo(&[("index.html", "<h1>hi</h1>")]);
        assert_eq!(scout(&d).services[0].framework.as_deref(), Some("static"));
        let _ = fs::remove_dir_all(d);
    }
}
