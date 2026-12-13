//! Templates (v2 PLAN-v3 §5.1): Forge's own Copier templates (embedded from the repo's `templates/` folder) and the
//! official generators at pinned versions. The catalogue says what each makes, how it runs in dev mode and what it
//! needs from the computer. Rendering: Copier when `copier` is on PATH (the template is written out to Forge's data
//! folder first, so `copier update` can follow it later), else Forge renders the same files itself (jinja.rs).

use super::jinja::{self, Vars};
use super::templates_data::FILES;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const ROLES: &[&str] = &["frontend", "backend", "worker", "mcp", "static", "mobile", "desktop"];

#[derive(Clone, Copy, Debug)]
pub struct Need {
    pub kind: &'static str, // runtime | tool
    pub name: &'static str,
    pub version: Option<&'static str>,
}

#[derive(Debug)]
pub struct Template {
    pub id: &'static str,
    pub label: &'static str,
    pub makes: &'static str,
    pub roles: &'static [&'static str],
    pub stack: &'static str,
    pub framework: Option<&'static str>,
    pub port: Option<u16>,
    pub command: &'static str,
    pub kind: &'static str,
    pub health: Option<&'static str>,
    pub needs: &'static [Need],
    pub env_names: &'static [&'static str],
    pub resources: &'static [&'static str],
    /// One of the five New repo starters.
    pub starter: bool,
}

const NODE: Need = Need { kind: "runtime", name: "node", version: Some(">=20") };
const PY: &[Need] = &[Need { kind: "runtime", name: "python", version: Some(">=3.10") }, Need { kind: "tool", name: "uv", version: None }];

macro_rules! t {
    ($id:expr, $label:expr, $makes:expr, $roles:expr, $stack:expr, $fw:expr, $port:expr, $cmd:expr, $kind:expr, $health:expr, $needs:expr, $env:expr, $res:expr, $starter:expr) => {
        Template { id: $id, label: $label, makes: $makes, roles: $roles, stack: $stack, framework: $fw, port: $port, command: $cmd, kind: $kind, health: $health, needs: $needs, env_names: $env, resources: $res, starter: $starter }
    };
}

pub const TEMPLATES: &[Template] = &[
    t!("empty", "Empty", "A README and a .gitignore: nothing runs yet", &["backend", "static"], "unknown", None, None, "", "app", None, &[], &[], &[], true),
    t!("node-api", "Node API (Express)", "An Express API: GET /health on PORT, restarts on save", &["backend"], "node", Some("express"), Some(3000), "npm run dev", "app", Some("/health"), &[NODE], &[], &[], true),
    t!("react-vite", "React (Vite)", "A React page with hot reload (Vite)", &["frontend"], "node", Some("vite"), Some(5173), "npm run dev", "app", Some("/"), &[NODE], &["VITE_API_URL"], &[], true),
    t!("python-api", "Python API (FastAPI)", "A FastAPI app: GET /health, reload on save (uv runs it)", &["backend"], "python", Some("fastapi"), Some(8000), "uv run uvicorn main:app --reload --host 127.0.0.1 --port 8000", "app", Some("/health"), PY, &[], &[], true),
    t!("mcp-server", "MCP server (Node, HTTP)", "An MCP server over HTTP with one example tool at /mcp, GET /health", &["mcp", "backend"], "node", Some("express"), Some(3100), "npm run dev", "app", Some("/health"), &[NODE], &[], &[], true),
    t!("nextjs", "Next.js", "A Next.js app (App Router) with GET /api/health", &["frontend", "backend"], "node", Some("next"), Some(3000), "npm run dev", "app", Some("/api/health"), &[NODE], &["NEXT_PUBLIC_API_URL"], &[], false),
    t!("nestjs", "NestJS API", "A NestJS API: GET /health on PORT, restarts on save", &["backend"], "node", Some("nestjs"), Some(3000), "npm run start:dev", "app", Some("/health"), &[NODE], &[], &[], false),
    t!("fastapi-postgres", "FastAPI + Postgres", "A FastAPI app reading DATABASE_URL: GET /health says whether Postgres answers", &["backend"], "python", Some("fastapi"), Some(8000), "uv run uvicorn main:app --reload --host 127.0.0.1 --port 8000", "app", Some("/health"), PY, &["DATABASE_URL"], &["postgres"], false),
    t!("express-prisma-postgres", "Express + Prisma + Postgres", "An Express API with Prisma on DATABASE_URL: GET /health checks the database", &["backend"], "node", Some("express"), Some(3000), "npm run dev", "app", Some("/health"), &[NODE], &["DATABASE_URL"], &["postgres"], false),
    t!("go-chi", "Go API (chi)", "A Go HTTP API with chi: GET /health on PORT", &["backend"], "go", Some("chi"), Some(8080), "go mod tidy && go run .", "app", Some("/health"), &[Need { kind: "runtime", name: "go", version: Some(">=1.22") }], &[], &[], false),
    t!("spring-boot", "Spring Boot (Java, Maven)", "A Spring Boot web app: GET /health on server.port", &["backend"], "java", Some("spring-boot"), Some(8080), "mvn -q spring-boot:run -Dspring-boot.run.arguments=--server.port=8080", "app", Some("/health"), &[Need { kind: "runtime", name: "java", version: Some(">=21") }, Need { kind: "tool", name: "maven", version: None }], &[], &[], false),
    t!("laravel", "Laravel (PHP)", "A slim Laravel app: GET /up (Laravel's health route) and GET /health", &["backend", "frontend"], "php", Some("laravel"), Some(8000), "composer install --no-interaction && php artisan serve --host=127.0.0.1 --port=8000", "app", Some("/health"), &[Need { kind: "runtime", name: "php", version: Some(">=8.2") }, Need { kind: "tool", name: "composer", version: None }], &["APP_KEY"], &[], false),
    t!("rails", "Ruby on Rails", "A slim Rails API: GET /up (Rails' health check) and GET /health", &["backend"], "ruby", Some("rails"), Some(3000), "bundle install && bundle exec rails server -b 127.0.0.1 -p 3000", "app", Some("/up"), &[Need { kind: "runtime", name: "ruby", version: Some(">=3.2") }], &[], &[], false),
    t!("phoenix", "Phoenix (Elixir)", "A slim Phoenix API: GET /health on PORT", &["backend"], "elixir", Some("phoenix"), Some(4000), "mix deps.get && mix phx.server", "app", Some("/health"), &[Need { kind: "runtime", name: "elixir", version: Some(">=1.15") }, Need { kind: "runtime", name: "erlang", version: Some(">=26") }], &[], &[], false),
    t!("django", "Django", "A Django project: GET /health, reload on save (uv runs it)", &["backend", "frontend"], "python", Some("django"), Some(8000), "uv run python manage.py runserver 127.0.0.1:8000", "app", Some("/health"), PY, &["DJANGO_SECRET_KEY"], &[], false),
    t!("astro-static", "Astro (static site)", "A static Astro site with hot reload", &["static", "frontend"], "node", Some("astro"), Some(4321), "npm run dev", "app", Some("/"), &[NODE], &[], &[], false),
    t!("expo-app", "Expo app (React Native)", "A mobile app with Expo: Metro on PORT, open it with Expo Go", &["mobile"], "node", Some("expo"), Some(8081), "npx expo start --port 8081", "app", None, &[NODE], &["EXPO_PUBLIC_API_URL"], &[], false),
    t!("electron-vite", "Electron + Vite", "A desktop app: Vite serves the window on PORT, `npm run app` opens it in Electron", &["desktop"], "node", Some("vite"), Some(5174), "npm run dev", "app", Some("/"), &[NODE], &[], &[], false),
    t!("worker-bullmq", "Worker (BullMQ on Valkey)", "A background worker for a BullMQ queue on REDIS_URL, with GET /health on PORT", &["worker"], "node", None, Some(3200), "npm run dev", "worker", Some("/health"), &[NODE], &["REDIS_URL"], &["valkey"], false),
];

pub fn template(id: &str) -> Option<&'static Template> {
    TEMPLATES.iter().find(|t| t.id == id)
}

/// One command of a generator, run in the parent folder; through `mise exec <via> --` when mise is here.
#[derive(Debug)]
pub struct GenStep {
    pub via: Option<&'static str>,
    pub cmd: &'static str,
    pub args: &'static [&'static str],
}

#[derive(Debug)]
pub struct Generator {
    pub id: &'static str,
    pub label: &'static str,
    pub makes: &'static str,
    pub roles: &'static [&'static str],
    pub stack: &'static str,
    pub framework: Option<&'static str>,
    pub port: Option<u16>,
    pub command: &'static str,
    pub kind: &'static str,
    pub health: Option<&'static str>,
    pub needs: &'static [Need],
    pub version: &'static str,
    pub steps: &'static [GenStep],
}

pub const GENERATORS: &[Generator] = &[
    Generator { id: "create-vite", label: "Vite (create-vite, React + TypeScript)", makes: "Vite's own React + TypeScript starter", roles: &["frontend"], stack: "node", framework: Some("vite"), port: Some(5173), command: "npm run dev", kind: "app", health: Some("/"), needs: &[NODE], version: "7.1.3",
        steps: &[GenStep { via: Some("node@22"), cmd: "npx", args: &["-y", "create-vite@7.1.3", "{dir}", "--template", "react-ts", "--no-interactive"] }] },
    Generator { id: "create-next-app", label: "Next.js (create-next-app)", makes: "Next.js's own starter: App Router, TypeScript, Tailwind, ESLint", roles: &["frontend", "backend"], stack: "node", framework: Some("next"), port: Some(3000), command: "npm run dev", kind: "app", health: Some("/"), needs: &[NODE], version: "15.5.4",
        steps: &[GenStep { via: Some("node@22"), cmd: "npx", args: &["-y", "create-next-app@15.5.4", "{dir}", "--ts", "--app", "--eslint", "--tailwind", "--src-dir", "--no-turbopack", "--import-alias", "@/*", "--use-npm", "--skip-install", "--disable-git", "--yes"] }] },
    Generator { id: "nest-new", label: "NestJS (nest new)", makes: "Nest's own starter (TypeScript, Jest)", roles: &["backend"], stack: "node", framework: Some("nestjs"), port: Some(3000), command: "npm run start:dev", kind: "app", health: Some("/"), needs: &[NODE], version: "11.0.10",
        steps: &[GenStep { via: Some("node@22"), cmd: "npx", args: &["-y", "@nestjs/cli@11.0.10", "new", "{dir}", "--package-manager", "npm", "--skip-git", "--skip-install"] }] },
    Generator { id: "cargo-new", label: "Rust (cargo new)", makes: "A Rust binary crate (hello world)", roles: &["backend", "worker"], stack: "rust", framework: None, port: None, command: "cargo run", kind: "app", health: None, needs: &[Need { kind: "runtime", name: "rust", version: Some(">=1.80") }], version: "1.90",
        steps: &[GenStep { via: Some("rust@1.90"), cmd: "cargo", args: &["new", "{dir}", "--vcs", "none"] }] },
    Generator { id: "dotnet-new-web", label: "ASP.NET Core (dotnet new web)", makes: "An empty ASP.NET Core web app", roles: &["backend"], stack: "dotnet", framework: Some("aspnet"), port: Some(5000), command: "dotnet watch run --urls http://127.0.0.1:5000", kind: "app", health: Some("/"), needs: &[Need { kind: "runtime", name: "dotnet", version: Some(">=9") }], version: "9",
        steps: &[GenStep { via: Some("dotnet@9"), cmd: "dotnet", args: &["new", "web", "-o", "{dir}"] }] },
    Generator { id: "rails-new", label: "Rails (rails new)", makes: "Rails's own full starter (SQLite, Hotwire)", roles: &["backend", "frontend"], stack: "ruby", framework: Some("rails"), port: Some(3000), command: "bin/rails server -b 127.0.0.1 -p 3000", kind: "app", health: Some("/up"), needs: &[Need { kind: "runtime", name: "ruby", version: Some(">=3.2") }], version: "8.0.3",
        steps: &[GenStep { via: Some("ruby@3.4"), cmd: "gem", args: &["install", "rails", "-v", "8.0.3", "--no-document"] }, GenStep { via: Some("ruby@3.4"), cmd: "rails", args: &["_8.0.3_", "new", "{dir}", "--skip-git", "--skip-bundle"] }] },
    Generator { id: "phx-new", label: "Phoenix (mix phx.new)", makes: "Phoenix's own starter (LiveView, Ecto on Postgres)", roles: &["backend", "frontend"], stack: "elixir", framework: Some("phoenix"), port: Some(4000), command: "mix phx.server", kind: "app", health: Some("/"), needs: &[Need { kind: "runtime", name: "elixir", version: Some(">=1.15") }, Need { kind: "runtime", name: "erlang", version: Some(">=26") }], version: "1.8.1",
        steps: &[GenStep { via: Some("elixir@1.18"), cmd: "mix", args: &["archive.install", "hex", "phx_new", "1.8.1", "--force"] }, GenStep { via: Some("elixir@1.18"), cmd: "mix", args: &["phx.new", "{dir}", "--app", "{name_}", "--no-install"] }] },
    Generator { id: "flutter-create", label: "Flutter (flutter create)", makes: "Flutter's counter app (mobile, web and desktop)", roles: &["mobile", "desktop", "frontend"], stack: "dart", framework: Some("flutter"), port: Some(8090), command: "flutter run -d web-server --web-port 8090", kind: "app", health: Some("/"), needs: &[Need { kind: "runtime", name: "flutter", version: Some(">=3.24") }], version: "3.35",
        steps: &[GenStep { via: Some("flutter@3.35"), cmd: "flutter", args: &["create", "--project-name", "{name_}", "{dir}"] }] },
    Generator { id: "create-expo-app", label: "Expo (create-expo-app)", makes: "Expo's blank starter", roles: &["mobile"], stack: "node", framework: Some("expo"), port: Some(8081), command: "npx expo start --port 8081", kind: "app", health: None, needs: &[NODE], version: "3.5.3",
        steps: &[GenStep { via: Some("node@22"), cmd: "npx", args: &["-y", "create-expo-app@3.5.3", "{dir}", "--template", "blank", "--no-install"] }] },
    Generator { id: "laravel-composer", label: "Laravel (composer create-project)", makes: "Laravel's own full starter", roles: &["backend", "frontend"], stack: "php", framework: Some("laravel"), port: Some(8000), command: "php artisan serve --host=127.0.0.1 --port=8000", kind: "app", health: Some("/up"), needs: &[Need { kind: "runtime", name: "php", version: Some(">=8.2") }, Need { kind: "tool", name: "composer", version: None }], version: "12",
        steps: &[GenStep { via: None, cmd: "composer", args: &["create-project", "laravel/laravel:^12.0", "{dir}", "--no-interaction", "--prefer-dist"] }] },
];

pub fn generator(id: &str) -> Option<&'static Generator> {
    GENERATORS.iter().find(|g| g.id == id)
}

fn needs_json(n: &[Need]) -> Value {
    json!(n.iter().map(|x| json!({"kind": x.kind, "name": x.name, "version": x.version})).collect::<Vec<_>>())
}

/// `GET /api/templates` and MCP `list_templates`.
pub fn list() -> Value {
    json!({
        "copier": crate::platform::which("copier").is_some(),
        "renderer": if crate::platform::which("copier").is_some() { "copier" } else { "forge (built in; install copier to take template updates later)" },
        "templates": TEMPLATES.iter().map(|t| json!({
            "id": t.id, "label": t.label, "makes": t.makes, "roles": t.roles, "stack": t.stack, "framework": t.framework,
            "port": t.port, "command": t.command, "healthPath": t.health, "envNames": t.env_names, "resources": t.resources,
            "needs": needs_json(t.needs), "starter": t.starter,
        })).collect::<Vec<_>>(),
        "generators": GENERATORS.iter().map(|g| json!({
            "id": g.id, "label": g.label, "makes": g.makes, "roles": g.roles, "stack": g.stack, "framework": g.framework,
            "port": g.port, "version": g.version, "needs": needs_json(g.needs),
        })).collect::<Vec<_>>(),
    })
}

/// The files of one embedded template: (path inside it, contents).
pub fn files(id: &str) -> Vec<(&'static str, &'static str)> {
    FILES.iter().filter(|(t, _, _)| *t == id).map(|(_, p, c)| (*p, *c)).collect()
}

#[cfg_attr(not(unix), allow(dead_code))]
const EXECUTABLE: &[&str] = &["manage.py", "artisan", "bin/rails"];

/// Forge's own renderer: every file of the template, paths and `.jinja` contents rendered, into `dest`.
/// Returns the relative paths written.
pub fn render_builtin(id: &str, dest: &Path, given: &Vars) -> Result<Vec<String>, String> {
    let fs = files(id);
    let yml = fs.iter().find(|(p, _)| *p == "copier.yml").map(|x| x.1).ok_or_else(|| format!("there's no template called {id}"))?;
    let qs = jinja::questions(yml);
    let mut vars = jinja::answers(&qs, given)?;
    vars.insert("_copier_answers".into(), jinja::answers_yaml(&qs, &vars, &format!("forge:{id}")));
    vars.insert("_copier_conf".into(), String::new());
    let mut written = vec![];
    for (rel, text) in fs {
        if rel == "copier.yml" {
            continue;
        }
        let rel = rel.replace("{{ _copier_conf.answers_file }}", ".copier-answers.yml");
        let (rel, body) = match rel.strip_suffix(".jinja") {
            Some(r) => (jinja::render(r, &vars)?, jinja::render(text, &vars).map_err(|e| format!("{rel}: {e}"))?),
            None => (jinja::render(&rel, &vars)?, text.to_string()),
        };
        if rel.split('/').any(|c| c == ".." || c.is_empty()) {
            return Err(format!("bad path in template: {rel}"));
        }
        let path = rel.split('/').fold(dest.to_path_buf(), |p, c| p.join(c));
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        std::fs::write(&path, body).map_err(|e| format!("{}: {e}", path.display()))?;
        #[cfg(unix)]
        if EXECUTABLE.contains(&rel.as_str()) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
        }
        written.push(rel);
    }
    Ok(written)
}

/// The template written out as a folder Copier can read (`<data>/templates/<id>`), fresh each time.
fn template_dir(data: &Path, id: &str) -> Result<PathBuf, String> {
    let dir = data.join("templates").join(id);
    let _ = std::fs::remove_dir_all(&dir);
    for (rel, text) in files(id) {
        let path = rel.split('/').fold(dir.clone(), |p, c| p.join(c));
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
    }
    Ok(dir)
}

/// `copier copy` arguments for one render (pure, for tests).
pub fn copier_args(src: &Path, dest: &Path, data: &Vars) -> Vec<String> {
    let mut a: Vec<String> = vec!["copy".into(), "--defaults".into(), "--quiet".into(), "--overwrite".into()];
    for (k, v) in data {
        a.push("--data".into());
        a.push(format!("{k}={v}"));
    }
    a.push(src.to_string_lossy().into_owned());
    a.push(dest.to_string_lossy().into_owned());
    a
}

/// Makes `dest` from a Forge template: Copier when it's on PATH, else the built-in renderer. Says which.
pub fn render(data_dir: &Path, id: &str, dest: &Path, given: &Vars) -> Result<String, String> {
    if template(id).is_none() {
        return Err(format!("there's no template called {id} ({})", TEMPLATES.iter().map(|t| t.id).collect::<Vec<_>>().join(", ")));
    }
    std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    if let Some(copier) = crate::platform::which("copier") {
        let src = template_dir(data_dir, id)?;
        let mut c = std::process::Command::new(copier);
        c.args(copier_args(&src, dest, given));
        match crate::supervisor::run_capture(&mut c, Duration::from_secs(300)) {
            Ok((0, _)) => return Ok("Copier".into()),
            r => {
                // Copier failed: clear what it left and use Forge's own renderer.
                let why = match r {
                    Ok((code, out)) => format!("exit {code}: {}", tail(&out)),
                    Err(e) => e,
                };
                clear_dir(dest);
                render_builtin(id, dest, given)?;
                return Ok(format!("Forge's renderer (Copier failed: {why})"));
            }
        }
    }
    render_builtin(id, dest, given)?;
    Ok("Forge's renderer".into())
}

pub fn clear_dir(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            let _ = if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) };
        }
    }
}

pub fn tail(out: &str) -> String {
    let lines: Vec<&str> = out.trim().lines().collect();
    let t = lines[lines.len().saturating_sub(4)..].join(" ");
    t.chars().take(600).collect()
}

/// `{dir}`, `{name}`, `{name_}` filled in a generator step's arguments.
pub fn generator_args(step: &GenStep, dir: &str, name: &str) -> Vec<String> {
    let mut under = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            under.push(c);
        } else if !under.ends_with('_') {
            under.push('_');
        }
    }
    let under = under.trim_matches('_');
    let under = if under.is_empty() { "app" } else { under };
    step.args.iter().map(|a| a.replace("{dir}", dir).replace("{name_}", under).replace("{name}", name)).collect()
}

/// The program and arguments of one generator step: through `mise exec` when it names a runtime and mise is here.
pub fn generator_command(step: &GenStep, dir: &str, name: &str, mise: bool) -> (String, Vec<String>) {
    let args = generator_args(step, dir, name);
    match step.via {
        Some(v) if mise => {
            let mut a = vec!["exec".to_string(), v.to_string(), "--".to_string(), step.cmd.to_string()];
            a.extend(args);
            ("mise".into(), a)
        }
        _ => (step.cmd.into(), args),
    }
}

/// Runs an official generator so it makes `dest` (an empty `dest` is removed first: some refuse an existing folder).
pub fn run_generator(g: &Generator, dest: &Path, name: &str) -> Result<(), String> {
    let parent = dest.parent().ok_or("no parent folder")?;
    let dir = dest.file_name().map(|s| s.to_string_lossy().into_owned()).ok_or("no folder name")?;
    if dest.exists() {
        let _ = std::fs::remove_dir(dest);
    }
    let mise = crate::platform::which("mise").is_some();
    for step in g.steps {
        let (prog, args) = generator_command(step, &dir, name, mise);
        let bin = crate::platform::which(&prog).ok_or_else(|| format!("{prog} is not installed (Setup page)"))?;
        let mut c = std::process::Command::new(bin);
        c.args(&args).current_dir(parent).env("CI", "1").env("npm_config_yes", "true").env("COMPOSER_NO_INTERACTION", "1");
        let (code, out) = crate::supervisor::run_capture(&mut c, Duration::from_secs(900))?;
        if code != 0 {
            return Err(format!("{} failed: {}", g.label, tail(&out)));
        }
    }
    if !dest.exists() {
        return Err(format!("{} ran but made no {dir} folder", g.label));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_matches_embedded_files() {
        for t in TEMPLATES {
            let fs = files(t.id);
            assert!(fs.iter().any(|(p, _)| *p == "copier.yml"), "{} has no copier.yml", t.id);
            for r in ROLES.iter().filter(|r| t.roles.contains(r)) {
                assert!(ROLES.contains(r));
            }
        }
        // every embedded template is in the catalogue
        for (id, _, _) in FILES {
            assert!(template(id).is_some(), "{id} not in the catalogue");
        }
        assert_eq!(TEMPLATES.iter().filter(|t| t.starter).count(), 5);
        assert!(generator("create-vite").is_some() && generator("nope").is_none());
    }

    #[test]
    fn every_template_renders() {
        let tmp = std::env::temp_dir().join(format!("forge-tpl-{}", crate::vault::random_hex(4)));
        for t in TEMPLATES {
            let dest = tmp.join(t.id);
            let mut given = Vars::new();
            given.insert("project_name".into(), "My-Shop".into());
            if let Some(p) = t.port {
                given.insert("port".into(), (p + 1).to_string());
            }
            let written = render_builtin(t.id, &dest, &given).unwrap_or_else(|e| panic!("{}: {e}", t.id));
            assert!(written.contains(&".copier-answers.yml".to_string()), "{}: {written:?}", t.id);
            assert!(!written.iter().any(|p| p.contains("{{") || p.ends_with(".jinja")), "{}: {written:?}", t.id);
            let answers = std::fs::read_to_string(dest.join(".copier-answers.yml")).unwrap();
            assert!(answers.contains("project_name: My-Shop"), "{answers}");
            assert!(answers.contains(&format!("_src_path: forge:{}", t.id)));
            for w in &written {
                let text = std::fs::read_to_string(w.split('/').fold(dest.clone(), |p, c| p.join(c))).unwrap();
                assert!(!text.contains("{{ project_name") && !text.contains("{{ port"), "{}/{w} not rendered", t.id);
            }
            if let Some(p) = t.port.filter(|_| t.id != "empty") {
                let all: String = written.iter().map(|w| std::fs::read_to_string(w.split('/').fold(dest.clone(), |p, c| p.join(c))).unwrap()).collect();
                assert!(all.contains(&(p + 1).to_string()), "{}: port not used", t.id);
            }
        }
        let pkg = std::fs::read_to_string(tmp.join("react-vite").join("package.json")).unwrap();
        assert!(pkg.contains("\"name\": \"my-shop\""), "{pkg}");
        assert!(tmp.join("phoenix").join("lib").join("my_shop").join("application.ex").is_file());
        let mix = std::fs::read_to_string(tmp.join("phoenix").join("mix.exs")).unwrap();
        assert!(mix.contains("{MyShop.Application"), "{mix}");
        let layout = std::fs::read_to_string(tmp.join("nextjs").join("app").join("layout.js")).unwrap();
        assert!(layout.contains("style={{ fontFamily"), "{layout}");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn generator_commands() {
        let g = generator("phx-new").unwrap();
        let (p, a) = generator_command(&g.steps[1], "shop-api", "Shop API", true);
        assert_eq!(p, "mise");
        assert_eq!(a, ["exec", "elixir@1.18", "--", "mix", "phx.new", "shop-api", "--app", "shop_api", "--no-install"]);
        let (p, a) = generator_command(&g.steps[1], "x", "--", false);
        assert_eq!(p, "mix");
        assert!(a.contains(&"app".to_string()));
        let c = copier_args(Path::new("src"), Path::new("dst"), &[("port".to_string(), "1".to_string())].into_iter().collect());
        assert_eq!(c, ["copy", "--defaults", "--quiet", "--overwrite", "--data", "port=1", "src", "dst"]);
    }
}
