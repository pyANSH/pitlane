//! Blueprints (v2 "Design a new project from an objective"): Claude proposes a design for a NEW project through MCP
//! (`propose_blueprint`); Forge validates it, checks what this computer needs before anything exists, shows it on the
//! Design page, and once the user presses Accept & build makes it step by step: folders in the chosen project folder
//! (the active workspace's), each service from a template (or an official generator), git with a first commit, the
//! import, the group, the setup manifest, databases, links, the gateway, then Make it work. A failed step stops the
//! build and keeps what was made. Names, templates, ports and check specs only: never an env value.

use super::manifest::{self, catalog_kind, resource_env};
use super::preflight::{self, Found, Requirement};
use super::templates::{self, Need};
use crate::engine::Engine;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn d_layout() -> String {
    "single-repo-monorepo".into()
}
fn d_8080() -> u16 {
    8080
}
fn double<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<u16>>, D::Error> {
    Option::<u16>::deserialize(d).map(Some)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Objective {
    pub title: String,
    #[serde(default)]
    pub statement: String,
    #[serde(default)]
    pub success_metrics: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BService {
    pub name: String,
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stack: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generator: Option<String>,
    /// Absent: the template's port. null: no port.
    #[serde(default, deserialize_with = "double", skip_serializing_if = "Option::is_none")]
    pub port: Option<Option<u16>>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub env_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BResource {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Vec<String>>,
    pub used_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BLink {
    pub from: String,
    pub to: String,
    pub env_name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BRoute {
    pub path: String,
    pub service: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strip_prefix: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BGateway {
    #[serde(default = "d_8080")]
    pub port: u16,
    pub routes: Vec<BRoute>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Blueprint {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub objective: Option<Objective>,
    /// One of the project folders by name (`personal`, `work`...); default: the active workspace's first.
    #[serde(default, rename = "where", skip_serializing_if = "Option::is_none")]
    pub where_: Option<String>,
    #[serde(default = "d_layout")]
    pub layout: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub services: Vec<BService>,
    #[serde(default)]
    pub resources: Vec<BResource>,
    #[serde(default)]
    pub links: Vec<BLink>,
    #[serde(default)]
    pub gateway: Option<BGateway>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy_target: Option<String>,
    #[serde(default)]
    pub checks: Vec<Value>,
}

/// A service with what the blueprint left to its template filled in.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Resolved {
    pub name: String,
    pub role: String,
    pub template: Option<String>,
    pub generator: Option<String>,
    pub stack: String,
    pub port: Option<u16>,
    pub framework: Option<String>,
    pub command: String,
    pub kind: String,
    pub health_path: Option<String>,
    #[serde(skip)]
    pub needs: Vec<Need>,
    pub cwd: String,
    pub repo: String,
    pub made_by: String,
    pub depends_on: Vec<String>,
    pub env_names: Vec<String>,
    pub description: Option<String>,
}

pub fn repo_for(b: &Blueprint, service: &str) -> String {
    if b.layout == "repo-per-service" { format!("{}-{service}", b.name) } else { b.name.clone() }
}

/// Fills in stack, port, command... from the template or generator. Ports not given take the template's, moved up
/// past ones already taken in the blueprint (two Node APIs: 3000 and 3001).
pub fn resolve(b: &Blueprint) -> Vec<Resolved> {
    let mut taken: Vec<u16> = b.services.iter().filter_map(|s| s.port.flatten()).collect();
    if let Some(g) = &b.gateway {
        taken.push(g.port);
    }
    b.services
        .iter()
        .map(|s| {
            let t = s.template.as_deref().and_then(templates::template);
            let g = if t.is_none() { s.generator.as_deref().and_then(templates::generator) } else { None };
            let (stack, fw, port, cmd, kind, health, needs) = match (t, g) {
                (Some(t), _) => (t.stack, t.framework, t.port, t.command, t.kind, t.health, t.needs.to_vec()),
                (_, Some(g)) => (g.stack, g.framework, g.port, g.command, g.kind, g.health, g.needs.to_vec()),
                _ => ("unknown", None, None, "", if s.role == "worker" { "worker" } else { "app" }, None, vec![]),
            };
            let mut port = match s.port {
                Some(p) => p,
                None => port,
            };
            if s.port.is_none()
                && let Some(p) = port.as_mut()
            {
                while taken.contains(p) {
                    *p += 1;
                }
                taken.push(*p);
            }
            let mono = b.layout == "single-repo-monorepo";
            Resolved {
                name: s.name.clone(),
                role: s.role.clone(),
                template: s.template.clone(),
                generator: s.generator.clone(),
                stack: s.stack.clone().unwrap_or(stack.into()),
                port,
                framework: fw.map(String::from),
                command: cmd.into(),
                kind: kind.into(),
                health_path: health.map(String::from),
                needs,
                cwd: if mono { s.name.clone() } else { ".".into() },
                repo: repo_for(b, &s.name),
                made_by: match (t, g) {
                    (Some(t), _) => format!("{} template", t.label),
                    (_, Some(g)) => g.label.to_string(),
                    _ => "nothing yet".into(),
                },
                depends_on: s.depends_on.clone(),
                env_names: s.env_names.clone(),
                description: s.description.clone(),
            }
        })
        .collect()
}

fn repo_name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 100 && !n.starts_with('.') && n.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}

fn twice<T: PartialEq + Clone>(xs: &[T]) -> Option<T> {
    xs.iter().enumerate().find(|(i, x)| xs[..*i].contains(x)).map(|(_, x)| x.clone())
}

/// Everything wrong with a blueprint, in plain words (empty: it can be built).
pub fn validate(b: &Blueprint) -> Vec<Value> {
    let mut out = vec![];
    let mut add = |path: &str, m: String| out.push(json!({"path": path, "message": m}));
    if !repo_name_ok(&b.name) {
        add("name", format!("{} isn't a folder name: letters, digits, dashes, dots and underscores only", b.name));
    }
    if !["single-repo-monorepo", "repo-per-service"].contains(&b.layout.as_str()) {
        add("layout", "layout is single-repo-monorepo or repo-per-service".into());
    }
    if b.services.is_empty() || b.services.len() > 12 {
        add("services", "1 to 12 services".into());
    }
    if b.resources.len() > 20 || b.links.len() > 40 || b.checks.len() > 20 {
        add("blueprint", "too many resources, links or checks".into());
    }
    let names: Vec<String> = b.services.iter().map(|s| s.name.clone()).collect();
    if let Some(d) = twice(&names) {
        add("services", format!("two services are called {d}"));
    }
    let resolved = resolve(b);
    for s in &b.services {
        let at = format!("services.{}", s.name);
        if !manifest::is_slug(&s.name) {
            add(&at, format!("{}: lower-case letters, digits and dashes", s.name));
        }
        if !templates::ROLES.contains(&s.role.as_str()) {
            add(&at, format!("{}: role is one of {}", s.name, templates::ROLES.join(", ")));
        }
        if s.template.is_some() == s.generator.is_some() {
            add(&format!("{at}.template"), format!("{}: pick a template or a generator (one of them)", s.name));
        }
        if let Some(t) = &s.template
            && templates::template(t).is_none()
        {
            add(&format!("{at}.template"), format!("{}: there's no template {t} ({})", s.name, templates::TEMPLATES.iter().map(|t| t.id).collect::<Vec<_>>().join(", ")));
        }
        if let Some(g) = &s.generator
            && templates::generator(g).is_none()
        {
            add(&format!("{at}.generator"), format!("{}: there's no generator {g} ({})", s.name, templates::GENERATORS.iter().map(|g| g.id).collect::<Vec<_>>().join(", ")));
        }
        if let Some(Some(p)) = s.port
            && p < 1024
        {
            add(&at, format!("{}: port {p} is below 1024", s.name));
        }
        for d in &s.depends_on {
            if d == &s.name {
                add(&at, format!("{} can't wait for itself", s.name));
            } else if !names.contains(d) {
                add(&at, format!("{} waits for {d}, which isn't a service here", s.name));
            }
        }
        for n in &s.env_names {
            if !crate::vault::valid_name(n) {
                add(&at, format!("{n} isn't an env var name"));
            }
        }
    }
    if b.layout == "repo-per-service" {
        for r in resolved.iter().map(|s| s.repo.clone()) {
            if !repo_name_ok(&r) {
                add("name", format!("{r} isn't a folder name Forge can make (too long?)"));
            }
        }
    }
    let mut ports: Vec<u16> = resolved.iter().filter_map(|s| s.port).collect();
    if let Some(g) = &b.gateway {
        ports.push(g.port);
    }
    if let Some(p) = twice(&ports) {
        add("services", format!("port {p} is given to two services"));
    }
    let mut fills: Vec<(String, String, String)> = vec![];
    let mut fill = |out: &mut Vec<Value>, svc: &str, env: &str, from: &str, at: &str| {
        if let Some((_, _, had)) = fills.iter().find(|(s, e, _)| s == svc && e == env) {
            out.push(json!({"path": at, "message": format!("{svc} gets {env} from both {had} and {from}")}));
        } else {
            fills.push((svc.into(), env.into(), from.into()));
        }
    };
    for (i, r) in b.resources.iter().enumerate() {
        let at = format!("resources[{i}]");
        let kind = catalog_kind(&r.kind);
        if kind.is_none() {
            out.push(json!({"path": at, "message": format!("{} isn't a service Forge can provision ({})", r.kind, crate::containers::KINDS.iter().map(|k| k.kind).collect::<Vec<_>>().join(", "))}));
        }
        if r.used_by.is_empty() {
            out.push(json!({"path": at, "message": format!("{} is used by no service", r.kind)}));
        }
        for u in &r.used_by {
            if !names.contains(u) {
                out.push(json!({"path": at, "message": format!("{} is used by {u}, which isn't a service here", r.kind)}));
            }
        }
        if r.extensions.as_ref().is_some_and(|x| !x.is_empty()) && kind != Some("postgres") {
            out.push(json!({"path": at, "message": format!("only Postgres takes extensions, not {}", r.kind)}));
        }
        if let Some(env) = resource_env(&r.kind, r.env_name.as_deref()) {
            for u in &r.used_by {
                fill(&mut out, u, &env, &r.kind, &at);
            }
        }
    }
    for (i, l) in b.links.iter().enumerate() {
        let at = format!("links[{i}]");
        if !names.contains(&l.from) {
            out.push(json!({"path": at, "message": format!("the link from {} names no service here", l.from)}));
        }
        match resolved.iter().find(|s| s.name == l.to) {
            None => out.push(json!({"path": at, "message": format!("the link to {} names no service here", l.to)})),
            Some(t) if t.port.is_none() => out.push(json!({"path": at, "message": format!("{} calls {}, but {} has no port", l.from, l.to, l.to)})),
            _ => {}
        }
        if l.from == l.to {
            out.push(json!({"path": at, "message": format!("{} can't link to itself", l.from)}));
        }
        if !crate::vault::valid_name(&l.env_name) {
            out.push(json!({"path": at, "message": format!("{} isn't an env var name", l.env_name)}));
        }
        fill(&mut out, &l.from, &l.env_name, &l.to, &at);
    }
    if let Some(g) = &b.gateway {
        if let Some(p) = twice(&g.routes.iter().map(|r| r.path.clone()).collect::<Vec<_>>()) {
            out.push(json!({"path": "gateway", "message": format!("the gateway routes {p} twice")}));
        }
        for r in &g.routes {
            match resolved.iter().find(|s| s.name == r.service) {
                None => out.push(json!({"path": "gateway", "message": format!("route {} goes to {}, which isn't a service here", r.path, r.service)})),
                Some(s) if s.port.is_none() => out.push(json!({"path": "gateway", "message": format!("route {} goes to {}, which has no port", r.path, r.service)})),
                _ => {}
            }
        }
    }
    for (i, c) in b.checks.iter().enumerate() {
        let kind = c["spec"]["kind"].as_str().unwrap_or("");
        if !["http", "service-running", "command"].contains(&kind) {
            out.push(json!({"path": format!("checks[{i}]"), "message": "spec.kind is http, service-running or command"}));
        }
        if let Some(svc) = c["spec"]["service"].as_str()
            && !names.contains(&svc.to_string())
        {
            out.push(json!({"path": format!("checks[{i}]"), "message": format!("the check names {svc}, which isn't a service here")}));
        }
    }
    out
}

/// Parses and validates: the blueprint with its defaults, or what's wrong (shape errors first).
pub fn parse(v: &Value) -> Result<Blueprint, Vec<Value>> {
    let b: Blueprint = serde_json::from_value(v.clone()).map_err(|e| vec![json!({"path": "blueprint", "message": e.to_string()})])?;
    let issues = validate(&b);
    if issues.is_empty() { Ok(b) } else { Err(issues) }
}

/// What this computer needs to build and run it, before anything exists: git, each service's runtimes and tools,
/// Docker and each catalog service.
pub fn requirements(b: &Blueprint) -> Vec<Requirement> {
    let mut f = Found::default();
    let rs = resolve(b);
    f.add("tool", "git", None, "blueprint", None, "every repo starts with git and a first commit");
    for s in &rs {
        for n in &s.needs {
            f.add(n.kind, n.name, n.version, "blueprint", None, &format!("services.{} ({})", s.name, s.made_by));
        }
    }
    if !b.resources.is_empty() {
        f.add("tool", "docker", None, "blueprint", None, "catalog services run in Docker");
    }
    for r in &b.resources {
        if let Some(k) = catalog_kind(&r.kind) {
            f.add("service", k, None, "blueprint", None, &format!("resources: {} for {}", r.kind, r.used_by.join(", ")));
        }
    }
    f.0
}

fn env_group(kind: &str) -> &'static str {
    match kind {
        "postgres" | "mysql" | "mongo" | "clickhouse" => "database",
        "valkey" => "cache",
        "kafka" | "rabbitmq" | "nats" => "queue",
        "meilisearch" => "search",
        "mailpit" => "email",
        _ => "other",
    }
}

/// The setup manifest for each repo the blueprint makes.
pub fn manifests(b: &Blueprint) -> Vec<(String, Value)> {
    let rs = resolve(b);
    let mut repos: Vec<String> = vec![];
    for s in &rs {
        if !repos.contains(&s.repo) {
            repos.push(s.repo.clone());
        }
    }
    repos
        .into_iter()
        .map(|repo| {
            let mine: Vec<&Resolved> = rs.iter().filter(|s| s.repo == repo && !s.command.is_empty()).collect();
            let names: Vec<String> = mine.iter().map(|s| s.name.clone()).collect();
            let frontend = mine.iter().find(|s| s.role == "frontend" && s.port.is_some()).map(|s| s.name.clone());
            let mut env: Vec<Value> = vec![];
            let mut add_env = |name: &str, group: &str, svc: &str, note: Option<String>| {
                if let Some(x) = env.iter_mut().find(|x| x["name"] == name) {
                    if let Some(a) = x["services"].as_array_mut()
                        && !a.contains(&json!(svc))
                    {
                        a.push(json!(svc));
                    }
                } else {
                    let mut v = json!({"name": name, "group": group, "services": [svc], "required": true});
                    if let Some(n) = note {
                        v["note"] = json!(n);
                    }
                    env.push(v);
                }
            };
            for s in &mine {
                for n in &s.env_names {
                    add_env(n, "app", &s.name, None);
                }
            }
            let mut resources: Vec<Value> = vec![];
            for r in &b.resources {
                let users: Vec<&String> = r.used_by.iter().filter(|u| names.contains(u)).collect();
                let (Some(kind), Some(envn)) = (catalog_kind(&r.kind), resource_env(&r.kind, r.env_name.as_deref())) else { continue };
                if users.is_empty() {
                    continue;
                }
                if !resources.iter().any(|x| x["kind"] == kind && x["envName"] == envn.as_str()) {
                    let mut x = json!({"kind": kind, "envName": envn});
                    if let Some(e) = r.extensions.as_ref().filter(|e| !e.is_empty()) {
                        x["extensions"] = json!(e);
                    }
                    resources.push(x);
                }
                for u in users {
                    add_env(&envn, env_group(kind), u, Some(format!("Forge makes {kind} and fills it")));
                }
            }
            for l in &b.links {
                if names.contains(&l.from) {
                    add_env(&l.env_name, "app", &l.from, Some(format!("the URL of {} (a Forge service link)", l.to)));
                }
            }
            let gw = b.gateway.as_ref().filter(|g| g.routes.iter().all(|r| names.contains(&r.service)));
            let summary = b.summary.clone().unwrap_or_else(|| format!("{}: {}. Designed in Forge from a blueprint.", b.name, rs.iter().map(|s| format!("{} ({}, {})", s.name, s.role, s.made_by)).collect::<Vec<_>>().join(", ")));
            let m = json!({
                "version": 2,
                "summary": summary.chars().take(1000).collect::<String>(),
                "services": mine.iter().map(|s| {
                    let mut x = json!({
                        "name": s.name, "cwd": s.cwd, "command": s.command, "kind": s.kind, "framework": s.framework,
                        "frontend": Some(&s.name) == frontend.as_ref(), "port": s.port, "healthPath": s.health_path,
                        "dependsOn": s.depends_on.iter().filter(|d| names.contains(d)).collect::<Vec<_>>(),
                        "scaling": {"horizontal": false, "reason": "New from a blueprint: not measured yet, so one copy."},
                    });
                    if let Some(d) = &s.description {
                        x["notes"] = json!([d]);
                    }
                    x
                }).collect::<Vec<_>>(),
                "env": env,
                "gateway": gw.map(|g| json!({"name": "gateway", "port": g.port, "routes": g.routes.iter().map(|r| json!({"path": r.path, "service": r.service, "stripPrefix": r.strip_prefix.unwrap_or(r.path != "/")})).collect::<Vec<_>>(), "reason": "from the blueprint"})),
                "resources": resources,
            });
            (repo, m)
        })
        .collect()
}

// the build's steps ------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Step {
    pub id: String,
    pub kind: String,
    pub title: String,
    /// pending | running | done | skipped | failed
    pub status: String,
    pub detail: Option<String>,
    pub target: String,
    /// Creation steps stop the build when they fail; wiring steps say so and the rest carry on.
    pub critical: bool,
}

pub fn plan(b: &Blueprint) -> Vec<Step> {
    let rs = resolve(b);
    let mut repos: Vec<String> = vec![];
    for s in &rs {
        if !repos.contains(&s.repo) {
            repos.push(s.repo.clone());
        }
    }
    let step = |kind: &str, target: &str, title: String, critical: bool| Step { id: format!("{kind}:{target}"), kind: kind.into(), title, status: "pending".into(), detail: None, target: target.into(), critical };
    let mut out = vec![];
    for r in &repos {
        out.push(step("folder", r, format!("Make the folder {r}"), true));
    }
    for s in &rs {
        out.push(step("render", &s.name, format!("Make {} from the {}", s.name, s.made_by), true));
    }
    for r in &repos {
        out.push(step("git", r, format!("Start git in {r} with a first commit"), true));
    }
    for r in &repos {
        out.push(step("import", r, format!("Add {r} to Forge"), true));
    }
    if b.layout == "repo-per-service" && repos.len() > 1 {
        let g = b.group.clone().unwrap_or(b.name.clone());
        out.push(step("group", &g, format!("Put them in the group {g}"), false));
    }
    for r in &repos {
        out.push(step("manifest", r, format!("Apply the setup of {r}"), false));
    }
    for r in &b.resources {
        let k = catalog_kind(&r.kind).unwrap_or(&r.kind).to_string();
        out.push(step("resource", &k, format!("Make {k} for {} ({})", r.used_by.join(", "), resource_env(&r.kind, r.env_name.as_deref()).unwrap_or("?".into())), false));
    }
    for l in &b.links {
        out.push(step("link", &format!("{}>{}", l.from, l.to), format!("Link {} to {} as {}", l.from, l.to, l.env_name), false));
    }
    out.push(step("make-it-work", &home(b), "Make it work: start it and check it answers".into(), false));
    out
}

/// The repo the objective and Make it work are on: the frontend's, else the first service's.
pub fn home(b: &Blueprint) -> String {
    let rs = resolve(b);
    rs.iter().find(|s| s.role == "frontend").or(rs.first()).map(|s| s.repo.clone()).unwrap_or(b.name.clone())
}

pub fn line(b: &Blueprint) -> String {
    let s = resolve(b).iter().map(|x| format!("{} ({})", x.name, x.made_by.trim_end_matches(" template"))).collect::<Vec<_>>().join(", ");
    let r = b.resources.iter().map(|x| catalog_kind(&x.kind).unwrap_or(&x.kind).to_string()).collect::<Vec<_>>().join(", ");
    if r.is_empty() { s } else { format!("{s} / {r}") }
}

// storage ---------------------------------------------------------------------------------------------------------------

struct Row {
    id: String,
    name: String,
    status: String,
    blueprint: Value,
    requirements: Vec<Requirement>,
    checked_at: Option<i64>,
    steps: Vec<Step>,
    projects: Value,
    paths: Vec<String>,
    created_by: String,
    created_at: i64,
    updated_at: i64,
}

const COLS: &str = "id, name, status, blueprint, requirements, checked_at, steps, projects, paths, created_by, created_at, updated_at";

fn row_of(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    let j = |i: usize| -> rusqlite::Result<Value> { Ok(serde_json::from_str(&r.get::<_, String>(i)?).unwrap_or(Value::Null)) };
    Ok(Row {
        id: r.get(0)?,
        name: r.get(1)?,
        status: r.get(2)?,
        blueprint: j(3)?,
        requirements: serde_json::from_value(j(4)?).unwrap_or_default(),
        checked_at: r.get(5)?,
        steps: serde_json::from_value(j(6)?).unwrap_or_default(),
        projects: j(7)?,
        paths: serde_json::from_value(j(8)?).unwrap_or_default(),
        created_by: r.get(9)?,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

fn row(e: &Engine, id: &str) -> Option<Row> {
    e.store.with(|c| c.query_row(&format!("SELECT {COLS} FROM blueprints WHERE id=?"), [id], row_of).optional()).ok().flatten()
}

fn view(r: Row) -> Value {
    let parsed: Option<Blueprint> = serde_json::from_value(r.blueprint.clone()).ok();
    let (issues, services, line_, steps) = match &parsed {
        Some(b) => (validate(b), json!(resolve(b)), line(b), if r.steps.is_empty() { plan(b) } else { r.steps.clone() }),
        None => (vec![json!({"path": "blueprint", "message": "no longer reads as a blueprint"})], json!([]), String::new(), r.steps.clone()),
    };
    json!({
        "id": r.id, "name": r.name, "status": r.status, "blueprint": r.blueprint, "issues": issues, "services": services,
        "line": line_, "requirements": r.requirements, "blockers": r.requirements.iter().filter(|x| preflight::blocking(x)).count(),
        "commands": preflight::commands(&r.requirements), "checkedAt": r.checked_at, "steps": steps, "projects": r.projects,
        "paths": r.paths, "createdBy": r.created_by, "createdAt": r.created_at, "updatedAt": r.updated_at,
    })
}

pub fn get(e: &Engine, id: &str, fresh: bool) -> Result<Value, (u16, String)> {
    let r = row(e, id).ok_or((404, "no such design".to_string()))?;
    if (fresh || r.checked_at.is_none()) && ["proposed", "accepted", "failed"].contains(&r.status.as_str())
        && let Ok(b) = serde_json::from_value::<Blueprint>(r.blueprint.clone())
    {
        check(e, id, &b);
        return Ok(view(row(e, id).unwrap()));
    }
    Ok(view(r))
}

pub fn list(e: &Engine) -> Value {
    let rows: Vec<Row> = e.store.with(|c| c.prepare(&format!("SELECT {COLS} FROM blueprints ORDER BY created_at DESC LIMIT 100"))?.query_map([], row_of)?.collect()).unwrap_or_default();
    json!(rows
        .into_iter()
        .map(|r| {
            let v = view(r);
            json!({"id": v["id"], "name": v["name"], "status": v["status"], "line": v["line"], "blockers": v["blockers"], "projects": v["projects"], "createdBy": v["createdBy"], "createdAt": v["createdAt"], "updatedAt": v["updatedAt"]})
        })
        .collect::<Vec<_>>())
}

/// What it needs from this computer, checked now and kept on the row.
pub fn check(e: &Engine, id: &str, b: &Blueprint) -> Vec<Requirement> {
    let reqs = preflight::probe(requirements(b), &preflight::Ctx { project: None, env_with_values: Default::default() });
    let text = serde_json::to_string(&reqs).unwrap_or("[]".into());
    let _ = e.store.with(|c| c.execute("UPDATE blueprints SET requirements=?1, checked_at=?2 WHERE id=?3", rusqlite::params![text, crate::store::now(), id]));
    reqs
}

fn issues_text(issues: &[Value]) -> String {
    let mut t = issues.iter().take(6).filter_map(|i| i["message"].as_str()).collect::<Vec<_>>().join("; ");
    if issues.len() > 6 {
        t.push_str("; ...");
    }
    t
}

/// Stores a proposal and checks what it needs. Err: the issues to fix.
pub fn propose(e: &Engine, raw: &Value, created_by: &str) -> Result<Value, Vec<Value>> {
    let b = parse(raw)?;
    let id = format!("bp-{}", crate::vault::hex(&crate::vault::random_bytes::<8>()));
    let now = crate::store::now();
    let text = serde_json::to_string(&b).unwrap_or_default();
    e.store
        .with(|c| c.execute("INSERT INTO blueprints(id, name, status, blueprint, created_by, created_at, updated_at) VALUES(?,?,'proposed',?,?,?,?)", rusqlite::params![id, b.name, text, created_by, now, now]))
        .map_err(|x| vec![json!({"path": "blueprint", "message": x})])?;
    check(e, &id, &b);
    e.store.add_event("blueprint.proposed", None, Some(&format!("blueprint:{id}")), &format!("A design was proposed: {} ({}): review it in Forge > Design", b.name, line(&b)));
    e.bump();
    Ok(view(row(e, &id).unwrap()))
}

pub fn edit(e: &Engine, id: &str, raw: &Value) -> Result<Value, (u16, String)> {
    let r = row(e, id).ok_or((404, "no such design".to_string()))?;
    if r.status != "proposed" && r.status != "accepted" {
        return Err((409, format!("A design that is {} can't be edited", r.status)));
    }
    let b = parse(raw).map_err(|i| (400, format!("The design doesn't hold together yet: {}", issues_text(&i))))?;
    let text = serde_json::to_string(&b).unwrap_or_default();
    e.store.with(|c| c.execute("UPDATE blueprints SET blueprint=?1, name=?2, steps='[]', updated_at=?3 WHERE id=?4", rusqlite::params![text, b.name, crate::store::now(), id])).map_err(|x| (500, x))?;
    check(e, id, &b);
    e.bump();
    Ok(view(row(e, id).unwrap()))
}

pub fn decide(e: &Engine, id: &str, status: &str) -> Result<Value, (u16, String)> {
    let r = row(e, id).ok_or((404, "no such design".to_string()))?;
    if r.status != "proposed" && !(status == "rejected" && r.status == "accepted") {
        return Err((409, format!("That design is {} already", r.status)));
    }
    let now = crate::store::now();
    e.store.with(|c| c.execute("UPDATE blueprints SET status=?1, decided_at=?2, updated_at=?2 WHERE id=?3", rusqlite::params![status, now, id])).map_err(|x| (500, x))?;
    e.store.add_event(&format!("blueprint.{status}"), None, Some(&format!("blueprint:{id}")), &format!("Design {} {status}", r.name));
    e.bump();
    Ok(view(row(e, id).unwrap()))
}

pub fn delete(e: &Engine, id: &str) -> Result<Value, (u16, String)> {
    let r = row(e, id).ok_or((404, "no such design".to_string()))?;
    if r.status == "scaffolding" {
        return Err((409, "It is being built right now".into()));
    }
    e.store.with(|c| c.execute("DELETE FROM blueprints WHERE id=?", [id])).map_err(|x| (500, x))?;
    e.bump();
    Ok(json!({"ok": true}))
}

/// A build that was running when Forge stopped can't carry on: it says so.
pub fn recover(e: &Engine) {
    let rows: Vec<Row> = e.store.with(|c| c.prepare(&format!("SELECT {COLS} FROM blueprints WHERE status='scaffolding'"))?.query_map([], row_of)?.collect()).unwrap_or_default();
    for mut r in rows {
        for s in r.steps.iter_mut().filter(|s| s.status == "running" || s.status == "pending") {
            s.status = "failed".into();
            s.detail = Some("Forge stopped while this was running".into());
        }
        let text = serde_json::to_string(&r.steps).unwrap_or("[]".into());
        let _ = e.store.with(|c| c.execute("UPDATE blueprints SET status='failed', steps=?1, updated_at=?2 WHERE id=?3", rusqlite::params![text, crate::store::now(), r.id]));
    }
}

/// Accept & build (UI only): refused while this computer lacks anything it needs; one build at a time.
pub fn build(e: &Engine, id: &str) -> Result<Value, (u16, String)> {
    let r = row(e, id).ok_or((404, "no such design".to_string()))?;
    if r.status != "proposed" && r.status != "accepted" {
        return Err((409, if r.status == "scaffolding" { "It is being built right now".into() } else { format!("That design is {}: it was built (or tried) already. Propose it again to build another.", r.status) }));
    }
    let b = parse(&r.blueprint).map_err(|i| (400, format!("The design doesn't hold together yet: {}", issues_text(&i))))?;
    let reqs = check(e, id, &b);
    let missing: Vec<String> = reqs.iter().filter(|x| preflight::blocking(x)).map(|x| format!("{}{}: {}", x.name, x.version.as_ref().map(|v| format!(" {v}")).unwrap_or_default(), x.status)).collect();
    if !missing.is_empty() {
        return Err((409, format!("Not built yet: this computer is missing {} thing{} it needs ({}). Install them, then build again.", missing.len(), if missing.len() == 1 { "" } else { "s" }, missing.join("; "))));
    }
    let steps = plan(&b);
    let now = crate::store::now();
    let text = serde_json::to_string(&steps).unwrap_or_default();
    let moved = e
        .store
        .with(|c| c.execute("UPDATE blueprints SET status='scaffolding', steps=?1, decided_at=COALESCE(decided_at, ?2), updated_at=?2 WHERE id=?3 AND status IN ('proposed','accepted')", rusqlite::params![text, now, id]))
        .map_err(|x| (500, x))?;
    if moved == 0 {
        return Err((409, "It is being built right now".into()));
    }
    e.store.add_event("blueprint.scaffolding", None, Some(&format!("blueprint:{id}")), &format!("Building design {}: {} steps", b.name, steps.len()));
    e.bump();
    let (me, bid) = (e.clone(), id.to_string());
    std::thread::spawn(move || run_build(&me, &bid, &b, steps));
    Ok(view(row(e, id).unwrap()))
}

struct Build<'a> {
    e: &'a Engine,
    id: &'a str,
    b: &'a Blueprint,
    rs: Vec<Resolved>,
    root: Option<PathBuf>,
    projects: serde_json::Map<String, Value>,
    paths: Vec<String>,
}

impl Build<'_> {
    fn save(&self, steps: &[Step]) {
        let (s, p, ps) = (serde_json::to_string(steps).unwrap_or_default(), Value::Object(self.projects.clone()).to_string(), serde_json::to_string(&self.paths).unwrap_or_default());
        let ids = serde_json::to_string(&self.projects.values().collect::<Vec<_>>()).unwrap_or_default();
        let _ = self.e.store.with(|c| c.execute("UPDATE blueprints SET steps=?1, projects=?2, project_ids=?3, paths=?4, updated_at=?5 WHERE id=?6", rusqlite::params![s, p, ids, ps, crate::store::now(), self.id]));
        self.e.bump();
    }

    fn repo_path(&self, repo: &str) -> Result<PathBuf, String> {
        self.root.as_ref().map(|r| r.join(repo)).ok_or_else(|| "no project folder to make it in (Settings > project folders)".into())
    }

    fn service_path(&self, s: &Resolved) -> Result<PathBuf, String> {
        let r = self.repo_path(&s.repo)?;
        Ok(if s.cwd == "." { r } else { r.join(&s.cwd) })
    }

    fn project_of(&self, repo: &str) -> Result<String, String> {
        self.projects.get(repo).and_then(|v| v.as_str()).map(String::from).ok_or_else(|| format!("{repo} isn't in Forge (its import didn't happen)"))
    }

    /// The Forge service made for a blueprint service (by name, else by folder).
    fn forge_service(&self, name: &str) -> Result<(String, String), String> {
        let s = self.rs.iter().find(|x| x.name == name).ok_or_else(|| format!("no service {name}"))?;
        let pid = self.project_of(&s.repo)?;
        let svcs = self.e.store.services(Some(&pid));
        let hit = svcs.iter().find(|x| x.name == s.name).or_else(|| svcs.iter().find(|x| x.cwd == s.cwd && x.kind != "gateway")).or_else(|| if s.cwd == "." { svcs.iter().find(|x| x.kind != "gateway") } else { None });
        hit.map(|x| (pid.clone(), x.name.clone())).ok_or_else(|| format!("Forge found no service {} in {}", s.name, s.repo))
    }

    fn run(&mut self, step: &Step) -> Result<Option<String>, String> {
        let e = self.e;
        let b = self.b;
        match step.kind.as_str() {
            "folder" => {
                let dest = self.repo_path(&step.target)?;
                if dest.exists() {
                    return Err(format!("There's already a folder {}. Pick another name for the design.", dest.display()));
                }
                std::fs::create_dir_all(&dest).map_err(|x| format!("{}: {x}", dest.display()))?;
                self.paths.push(dest.to_string_lossy().replace('\\', "/"));
                if b.layout == "single-repo-monorepo" {
                    let lines: Vec<String> = self.rs.iter().map(|s| format!("- `{}/`: {} ({}, {})", s.cwd, s.name, s.role, s.made_by)).collect();
                    let intro = b.objective.as_ref().map(|o| o.statement.clone()).filter(|s| !s.is_empty()).or(b.summary.clone()).unwrap_or("Designed in Forge.".into());
                    std::fs::write(dest.join("README.md"), format!("# {}\n\n{intro}\n\n{}\n\nForge runs each part in dev mode; settings are names only (`.env.example`), values live in Forge's vault.\n", b.name, lines.join("\n"))).map_err(|x| x.to_string())?;
                    std::fs::write(dest.join(".gitignore"), "node_modules/\n.venv/\n__pycache__/\ndist/\nbuild/\ntarget/\n.env\n.env.*\n!.env.example\n*.log\n.DS_Store\n").map_err(|x| x.to_string())?;
                }
                Ok(Some(dest.display().to_string()))
            }
            "render" => {
                let s = self.rs.iter().find(|x| x.name == step.target).cloned().ok_or("no such service")?;
                let dest = self.service_path(&s)?;
                let name = if s.cwd == "." { s.repo.clone() } else { format!("{}-{}", b.name, s.name) };
                if let Some(t) = s.template.as_deref() {
                    if s.cwd != "." && dest.exists() && std::fs::read_dir(&dest).map(|mut d| d.next().is_some()).unwrap_or(false) {
                        return Err(format!("{} isn't empty", dest.display()));
                    }
                    let mut given = super::jinja::Vars::new();
                    given.insert("project_name".into(), name);
                    if let (Some(_), Some(p)) = (templates::template(t).and_then(|x| x.port), s.port) {
                        given.insert("port".into(), p.to_string());
                    }
                    let how = templates::render(&e.data, t, &dest, &given)?;
                    return Ok(Some(format!("{}: {} files from Forge's {t} template ({how})", dest.display(), count_files(&dest))));
                }
                let g = s.generator.as_deref().and_then(templates::generator).ok_or("no template or generator")?;
                templates::run_generator(g, &dest, &name)?;
                if s.cwd != "." && dest.join(".git").exists() {
                    let _ = std::fs::remove_dir_all(dest.join(".git"));
                }
                Ok(Some(format!("{}: made by {} {}", dest.display(), g.label, g.version)))
            }
            "git" => {
                let dest = self.repo_path(&step.target)?;
                let who = git_identity(e, &dest);
                first_commit(&dest, who.as_ref(), &format!("Start {} (designed in Forge)", step.target))?;
                Ok(Some(match who {
                    Some((n, m)) => format!("on main, first commit as {n} <{m}> (the workspace's git identity)"),
                    None => "on main, first commit with git's own identity".into(),
                }))
            }
            "import" => {
                let dest = self.repo_path(&step.target)?;
                let p = e.add_project(&dest.to_string_lossy())?;
                self.projects.insert(step.target.clone(), json!(p.id));
                let svcs = e.store.services(Some(&p.id));
                Ok(Some(format!("{} ({} service{}: {})", p.name, svcs.len(), if svcs.len() == 1 { "" } else { "s" }, if svcs.is_empty() { "none".into() } else { svcs.iter().map(|s| s.name.clone()).collect::<Vec<_>>().join(", ") })))
            }
            "group" => {
                let ids: Vec<String> = self.projects.values().filter_map(|v| v.as_str().map(String::from)).collect();
                let g = e.create_group(&step.target, &ids)?;
                Ok(Some(format!("group {} ({} projects)", g.id, ids.len())))
            }
            "manifest" => {
                let pid = self.project_of(&step.target)?;
                let Some((_, m)) = manifests(b).into_iter().find(|(r, m)| r == &step.target && m["services"].as_array().is_some_and(|a| !a.is_empty())) else { return Ok(None) };
                manifest::propose(e, &pid, &m).map_err(|x| x.1)?;
                manifest::apply(e, &pid, false, None).map_err(|x| x.1)?;
                let names: Vec<String> = m["services"].as_array().unwrap().iter().map(|s| format!("{}{}", s["name"].as_str().unwrap_or(""), s["port"].as_u64().map(|p| format!(" :{p}")).unwrap_or_default())).collect();
                let extra: Vec<String> = e.store.services(Some(&pid)).into_iter().filter(|x| !m["services"].as_array().unwrap().iter().any(|s| s["name"] == x.name.as_str())).map(|x| x.name).collect();
                Ok(Some(format!("{}{}", names.join(", "), if extra.is_empty() { String::new() } else { format!(". Forge also found {}: remove it if it isn't needed", extra.join(", ")) })))
            }
            "resource" => {
                let r = b.resources.iter().find(|x| catalog_kind(&x.kind).unwrap_or(&x.kind) == step.target).ok_or("no such resource")?;
                let env = resource_env(&r.kind, r.env_name.as_deref()).ok_or("no setting for it")?;
                let mut done = vec![];
                for u in &r.used_by {
                    let (pid, svc) = self.forge_service(u)?;
                    e.connect(&pid, &svc, &format!("shared:{}", step.target), Some(&env))?;
                    done.push(format!("{u} gets {env}"));
                }
                Ok(Some(done.join(", ")))
            }
            "link" => {
                let (from, to) = step.target.split_once('>').ok_or("bad link")?;
                let l = b.links.iter().find(|x| x.from == from && x.to == to).ok_or("no such link")?;
                let (fp, fs) = self.forge_service(from)?;
                let (tp, ts) = self.forge_service(to)?;
                let x = e.link(&fp, &fs, &tp, &ts, Some(&l.env_name), "")?;
                Ok(Some(format!("{from} reads {to}'s address from {}", x.env_name)))
            }
            "make-it-work" => {
                let pid = self.project_of(&step.target)?;
                let j = super::makeitwork::run_blocking(e, &pid, Duration::from_secs(360))?;
                if j.running {
                    return Ok(Some("still working on it: follow it on the project's Make it work tab".into()));
                }
                if j.ok != Some(true) {
                    let bad = j.steps.iter().find(|s| s.status == "failed" || s.status == "needs-you");
                    return Err(format!("stopped at \"{}\"{}", bad.map(|s| s.title.as_str()).unwrap_or("?"), bad.and_then(|s| s.detail.clone()).map(|d| format!(": {d}")).unwrap_or_default()));
                }
                Ok(Some(j.url.map(|u| format!("it answers at {u}")).unwrap_or("it runs".into())))
            }
            k => Err(format!("unknown step {k}")),
        }
    }
}

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .map(|rd| rd.flatten().filter(|e| e.file_name() != ".git").map(|e| if e.path().is_dir() { count_files(&e.path()) } else { 1 }).sum())
        .unwrap_or(0)
}

/// The git identity for a new repo in `dir`: the workspace whose folders hold it, else the active workspace's.
pub fn git_identity(e: &Engine, dir: &Path) -> Option<(String, String)> {
    let d = dir.to_string_lossy().replace('\\', "/");
    let ws = e.workspaces().into_iter().find(|w| {
        w.folders.values().any(|f| {
            let r = crate::platform::native_path(f).to_string_lossy().replace('\\', "/");
            let r = r.trim_end_matches('/');
            !r.is_empty() && d.starts_with(&format!("{r}/"))
        })
    });
    ws.or_else(|| e.active_workspace()).and_then(|w| w.git).filter(|g| !g.name.is_empty() && !g.email.is_empty()).map(|g| (g.name, g.email))
}

/// The git arguments of a repo's start, in order (pure, for tests).
pub fn git_commands(who: Option<&(String, String)>, message: &str) -> Vec<Vec<String>> {
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // `init -b` needs git 2.28; this works on every version.
    let mut out = vec![s(&["init", "-q"]), s(&["symbolic-ref", "HEAD", "refs/heads/main"])];
    if let Some((n, m)) = who {
        out.push(s(&["config", "--local", "user.name", n]));
        out.push(s(&["config", "--local", "user.email", m]));
    }
    out.push(s(&["add", "-A"]));
    out.push(s(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", message]));
    out
}

/// git init on main, the identity, and a first commit of everything there.
pub fn first_commit(dir: &Path, who: Option<&(String, String)>, message: &str) -> Result<(), String> {
    let git = crate::platform::which("git").ok_or("git is not installed (Setup > Git)")?;
    for args in git_commands(who, message) {
        let mut c = std::process::Command::new(&git);
        c.arg("-C").arg(dir).args(&args);
        let (code, out) = crate::supervisor::run_capture(&mut c, Duration::from_secs(60))?;
        if code != 0 {
            let hint = if out.contains("tell me who you are") { ": set a git identity on the workspace (Settings) or in git" } else { "" };
            return Err(format!("git {} failed: {}{hint}", args.join(" "), templates::tail(&out)));
        }
    }
    Ok(())
}

fn run_build(e: &Engine, id: &str, b: &Blueprint, mut steps: Vec<Step>) {
    let roots = e.roots();
    let root = match &b.where_ {
        Some(w) => roots.iter().find(|(n, _)| n == w).map(|x| x.1.clone()),
        None => roots.iter().find(|(n, _)| n == "personal").or(roots.first()).map(|x| x.1.clone()),
    };
    let mut st = Build { e, id, b, rs: resolve(b), root, projects: Default::default(), paths: vec![] };
    if st.root.is_none()
        && let Some(s) = steps.first_mut()
    {
        s.status = "failed".into();
        s.detail = Some(format!("There's no project folder called {}. Add it in Settings first.", b.where_.as_deref().unwrap_or("personal")));
    }
    let mut stopped = st.root.is_none();
    for i in 0..steps.len() {
        if stopped {
            if steps[i].status == "pending" {
                steps[i].status = "skipped".into();
                steps[i].detail = Some("not reached: an earlier step failed".into());
            }
            continue;
        }
        steps[i].status = "running".into();
        steps[i].detail = None;
        st.save(&steps);
        let step = steps[i].clone();
        match st.run(&step) {
            Ok(d) => {
                steps[i].status = if d.is_none() { "skipped" } else { "done" }.into();
                steps[i].detail = d;
            }
            Err(x) => {
                steps[i].status = "failed".into();
                steps[i].detail = Some(x);
                stopped = step.critical;
            }
        }
        st.save(&steps);
    }
    let failed_critical = stopped;
    let ok = !failed_critical && steps.iter().all(|s| s.status == "done" || s.status == "skipped");
    if !ok
        && !st.paths.is_empty()
        && let Some(last) = steps.iter_mut().find(|s| s.status == "failed")
    {
        last.detail = Some(format!(
            "{}. Kept what was made ({}{}): fix it and carry on by hand, or delete the folders.",
            last.detail.clone().unwrap_or_default(),
            st.paths.join(", "),
            if st.projects.is_empty() { String::new() } else { format!("; in Forge: {}", st.projects.keys().cloned().collect::<Vec<_>>().join(", ")) }
        ));
    }
    st.save(&steps);
    let status = if ok { "done" } else { "failed" };
    let _ = e.store.with(|c| c.execute("UPDATE blueprints SET status=?1, updated_at=?2 WHERE id=?3", rusqlite::params![status, crate::store::now(), id]));
    let summary = if ok {
        format!("Design {} built: {}", b.name, st.projects.keys().cloned().collect::<Vec<_>>().join(", "))
    } else {
        format!("Design {} stopped at \"{}\" (what was made is kept)", b.name, steps.iter().find(|s| s.status == "failed").map(|s| s.title.as_str()).unwrap_or("?"))
    };
    e.store.add_event(&format!("blueprint.{status}"), None, Some(&format!("blueprint:{id}")), &summary);
    e.bump();
}

/// A blueprint in a few lines for Claude: what's wrong, what's missing, how far a build got.
pub fn brief(v: &Value) -> Value {
    let status = v["status"].as_str().unwrap_or("");
    json!({
        "id": v["id"], "name": v["name"], "status": status,
        "services": v["services"].as_array().map(|a| a.iter().map(|s| json!({
            "name": s["name"], "role": s["role"], "madeBy": s["madeBy"], "stack": s["stack"], "port": s["port"],
            "folder": if s["cwd"] == "." { s["repo"].as_str().unwrap_or("").to_string() } else { format!("{}/{}", s["repo"].as_str().unwrap_or(""), s["cwd"].as_str().unwrap_or("")) },
        })).collect::<Vec<_>>()),
        "resources": v["blueprint"]["resources"].as_array().map(|a| a.iter().map(|r| format!("{} -> {}", r["kind"].as_str().unwrap_or(""), r["usedBy"].as_array().map(|u| u.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default())).collect::<Vec<_>>()),
        "issues": v["issues"].as_array().map(|a| a.iter().filter_map(|i| i["message"].as_str()).collect::<Vec<_>>()),
        "missingOnThisComputer": v["requirements"].as_array().map(|a| a.iter().filter(|r| r["status"] != "present" && r["status"] != "unknown").map(|r| format!("{}{}: {} ({})", r["name"].as_str().unwrap_or(""), r["version"].as_str().map(|x| format!(" {x}")).unwrap_or_default(), r["status"].as_str().unwrap_or(""), r["install"][0]["label"].as_str().unwrap_or("see Forge > Setup"))).collect::<Vec<_>>()),
        "steps": if status == "proposed" || status == "accepted" { Value::Null } else { json!(v["steps"].as_array().map(|a| a.iter().map(|s| format!("{}: {}{}", s["status"].as_str().unwrap_or(""), s["title"].as_str().unwrap_or(""), s["detail"].as_str().map(|d| format!(" ({d})")).unwrap_or_default())).collect::<Vec<_>>())) },
        "projects": v["projects"],
        "review": "Forge window > Design (g b)",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shop() -> Value {
        json!({
            "name": "shop", "summary": "A shop.", "objective": {"title": "Sell things"},
            "services": [
                {"name": "web", "role": "frontend", "template": "react-vite"},
                {"name": "api", "role": "backend", "template": "fastapi-postgres", "dependsOn": []},
                {"name": "api2", "role": "backend", "template": "node-api"},
                {"name": "api3", "role": "backend", "template": "node-api"}
            ],
            "resources": [{"kind": "postgresql", "usedBy": ["api"]}],
            "links": [{"from": "web", "to": "api", "envName": "VITE_API_URL"}]
        })
    }

    #[test]
    fn parse_resolve_validate() {
        let b = parse(&shop()).unwrap();
        let rs = resolve(&b);
        let port = |n: &str| rs.iter().find(|s| s.name == n).unwrap().port;
        assert_eq!(port("web"), Some(5173));
        assert_eq!(port("api2"), Some(3000));
        assert_eq!(port("api3"), Some(3001), "moved past a taken port");
        assert_eq!(rs[0].cwd, "web");
        assert_eq!(rs[0].repo, "shop");
        assert_eq!(rs[0].made_by, "React (Vite) template");
        let mut bad = shop();
        bad["services"][0]["template"] = json!("nope");
        bad["services"][1]["generator"] = json!("create-vite");
        bad["resources"][0]["usedBy"] = json!(["ghost"]);
        bad["links"][0]["to"] = json!("web");
        bad["services"][2]["port"] = json!(4000);
        bad["services"][3]["port"] = json!(4000);
        let issues = parse(&bad).unwrap_err();
        let text = issues.iter().filter_map(|i| i["message"].as_str()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("there's no template nope"), "{text}");
        assert!(text.contains("pick a template or a generator"), "{text}");
        assert!(text.contains("ghost"), "{text}");
        assert!(text.contains("can't link to itself"), "{text}");
        assert!(text.contains("port 4000 is given to two services"), "{text}");
        let mut bad = shop();
        bad["services"][0]["secretValue"] = json!("x");
        assert!(parse(&bad).is_err(), "unknown fields refused");
        // null port: no port at all
        let mut np = shop();
        np["services"][2]["port"] = Value::Null;
        assert_eq!(resolve(&parse(&np).unwrap())[2].port, None);
    }

    #[test]
    fn requirements_plan_and_manifests() {
        let b = parse(&shop()).unwrap();
        let ids: Vec<String> = requirements(&b).into_iter().map(|r| r.id).collect();
        for want in ["tool:git", "runtime:node@>=20", "runtime:python@>=3.10", "tool:uv", "tool:docker", "service:postgres"] {
            assert!(ids.contains(&want.to_string()), "{want} in {ids:?}");
        }
        let steps = plan(&b);
        let kinds: Vec<&str> = steps.iter().map(|s| s.kind.as_str()).collect();
        assert_eq!(kinds, ["folder", "render", "render", "render", "render", "git", "import", "manifest", "resource", "link", "make-it-work"]);
        assert!(steps.iter().filter(|s| ["folder", "render", "git", "import"].contains(&s.kind.as_str())).all(|s| s.critical));
        let ms = manifests(&b);
        assert_eq!(ms.len(), 1);
        let m = manifest::parse(&ms[0].1).unwrap_or_else(|i| panic!("{i:?}"));
        assert_eq!(m.services.len(), 4);
        assert!(m.services.iter().find(|s| s.name == "web").unwrap().frontend);
        assert!(m.env.iter().any(|x| x.name == "DATABASE_URL" && x.group == "database"));
        assert!(m.env.iter().any(|x| x.name == "VITE_API_URL"));
        // repo per service: one repo each, and a group
        let mut rp = shop();
        rp["layout"] = json!("repo-per-service");
        let b = parse(&rp).unwrap();
        assert_eq!(resolve(&b)[1].repo, "shop-api");
        assert_eq!(resolve(&b)[1].cwd, ".");
        assert!(plan(&b).iter().any(|s| s.kind == "group" && s.target == "shop"));
        assert_eq!(manifests(&b).len(), 4);
        assert_eq!(home(&b), "shop-web");
        assert_eq!(git_commands(Some(&("A".into(), "a@x".into())), "m")[2], ["config", "--local", "user.name", "A"]);
    }

    #[test]
    fn stored_lifecycle() {
        let tmp = std::env::temp_dir().join(format!("forge-bp-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        let v = propose(&e, &shop(), "claude").unwrap();
        let id = v["id"].as_str().unwrap().to_string();
        assert_eq!(v["status"], "proposed");
        assert!(v["checkedAt"].is_i64());
        assert_eq!(list(&e).as_array().unwrap().len(), 1);
        assert!(propose(&e, &json!({"name": "x"}), "claude").is_err());
        let mut edited = shop();
        edited["services"].as_array_mut().unwrap().pop();
        assert_eq!(edit(&e, &id, &edited).unwrap()["services"].as_array().unwrap().len(), 3);
        assert_eq!(decide(&e, &id, "rejected").unwrap()["status"], "rejected");
        assert!(build(&e, &id).is_err(), "a rejected design isn't built");
        assert!(brief(&get(&e, &id, false).unwrap())["services"].is_array());
        delete(&e, &id).unwrap();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn local_build_of_an_empty_repo() {
        // A real (local only) build: folder, template, git, import, Make it work (no services to start).
        if crate::platform::which("git").is_none() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("forge-bpb-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::api::as_window(|| e.patch_settings(&json!({"projectFolders": {"personal": tmp.join("projects").to_string_lossy()}}))).unwrap();
        std::fs::create_dir_all(tmp.join("projects")).unwrap();
        let b = json!({"name": "notes", "layout": "repo-per-service", "services": [{"name": "docs", "role": "static", "template": "empty"}]});
        let v = propose(&e, &b, "dashboard").unwrap();
        let id = v["id"].as_str().unwrap().to_string();
        let b = parse(&b).unwrap();
        let steps = plan(&b);
        let _ = e.store.with(|c| c.execute("UPDATE blueprints SET status='scaffolding' WHERE id=?", [&id]));
        // identity for the commit, whatever this computer's git says
        let ws = crate::workspace::Workspace { name: "T".into(), folders: [("personal".to_string(), tmp.join("projects").to_string_lossy().into_owned())].into(), git: Some(crate::workspace::GitIdentity { name: "Forge Test".into(), email: "t@example.invalid".into(), ssh_key: None }), ..Default::default() };
        e.save_workspace(ws).unwrap();
        run_build(&e, &id, &b, steps);
        let v = get(&e, &id, false).unwrap();
        let st: Vec<(String, String)> = v["steps"].as_array().unwrap().iter().map(|s| (s["kind"].as_str().unwrap().to_string(), s["status"].as_str().unwrap().to_string())).collect();
        assert_eq!(st[0], ("folder".into(), "done".into()), "{v}");
        assert_eq!(st[1], ("render".into(), "done".into()), "{v}");
        assert_eq!(st[2], ("git".into(), "done".into()), "{v}");
        assert_eq!(st[3], ("import".into(), "done".into()), "{v}");
        let repo = tmp.join("projects").join("notes-docs");
        assert!(repo.join("README.md").is_file() && repo.join(".copier-answers.yml").is_file());
        assert!(repo.join(".git").is_dir());
        assert!(e.store.project("notes-docs").is_some());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
