//! # forge-compose: containers per project and environment through Docker Compose
//!
//! Every project and environment gets its own Compose project, `forge-<project>-<env>` (or
//! `forge-<project>-<env>-<instance>` for a copy on another branch), with its own network and volumes, described
//! in a normal, human-editable `.forge/compose.yaml`. Wiping the environment removes its containers, network and
//! volumes and leaves nothing. This crate has no knowledge of `forge.toml`: the caller maps manifest entries to
//! [`ResourceSpec`]s.
//!
//! ## Public API (all errors are [`Error`] with a plain-English `message` and an [`ErrorKind`])
//!
//! **Describe a resource**
//! - [`ResourceSpec`] `{ name, recipe: Option<(kind, Option<version>)>, compose_service: Option<String>, gives:
//!   BTreeMap<NAME, template>, keep: Keep::{Persistent, Session}, buckets: Vec<String>, image: Option<String> }`.
//!   Helpers: [`ResourceSpec::recipe`]`(name, kind, version)`, [`ResourceSpec::service`]`(name, compose_service)`,
//!   [`ResourceSpec::from_use`]`(name, "postgres@16")`.
//! - [`recipe()`]`(kind) -> Option<&Recipe>`, [`RECIPES`], [`parse_use`]`("opensearch@2.19.1")`,
//!   [`default_gives`]`(kind)` (what `forge add` suggests: postgres `DATABASE_URL = "{url}"`, ...).
//! - Kinds: postgres (pgvector image), mysql, mongo, valkey (`redis` = valkey), opensearch, s3 (LocalStack 4.9),
//!   mailpit, kafka, rabbitmq, nats, meilisearch, clickhouse, and sqlite (no container: a file at
//!   `.forge/data/<env>[-<instance>]/<name>.sqlite`).
//!
//! **Secrets and ports** (never written in the file)
//! - The file references `${FORGE_<RESOURCE>_PASSWORD}` ([`var_name`]`(resource, "PASSWORD")`). The caller makes one
//!   per environment ([`generate_password`]`(24)`), stores it, and passes it to [`Compose::up`] in `values` every
//!   time (the database keeps the first one it saw). [`required_values`]`(resources)` lists the names needed.
//! - Host ports: `values["FORGE_<RESOURCE>_PORT"] = "15432"` pins one; without it Docker picks a free one and
//!   `up`/`ps` read it back. Kafka always gets one (it must know it). Ports publish on 127.0.0.1 only.
//!
//! **The file** (`.forge/compose.yaml`)
//! - [`ComposeFile::new`]`(root, project)`; `.ensure()` creates it; `.add(&spec)` inserts or replaces the
//!   service and its volume between `# forge:begin service <name>` / `# forge:end service <name>` markers (hand
//!   edits elsewhere, comments and order are kept; refuses to overwrite a hand-written service of that name);
//!   `.remove(name)`; `.read()`. Pure versions: [`add_to_text`], [`remove_from_text`], [`service_block`].
//! - [`adopt`]`(path) -> Vec<AdoptedService { name, image, build, ports, container_ports }>` lists an existing
//!   `docker-compose.yml`'s services so a resource can say `compose = "<service>"`.
//! - Every Forge service has labels `forge.project`, `forge.env`, `forge.instance`, `forge.resource`, `forge.keep`.
//!
//! **Lint**: [`lint`]`(text) -> Vec<Finding { line, severity: Error|Warning, message }>`. Errors: literal values
//! for secret-looking keys (PASSWORD, SECRET, KEY, TOKEN, ...), credentials in URLs, `--requirepass x`. `${NAME}`
//! and `$$NAME` are fine. Warnings: ports open beyond 127.0.0.1, `container_name`. `up` refuses on errors.
//!
//! **Run** — [`Compose::new`]`(prefix, root, files)` finds Compose (`FORGE_DOCKER`, `docker compose`, Windows
//! `docker.exe` from WSL, `docker-compose`, `podman compose`) and checks the daemon (one sentence when Docker isn't
//! running: [`ErrorKind::NotRunning`]). `prefix` is `"forge"` in the engine; every project name must start with
//! `<prefix>-` or the call is refused. `files`: `.forge/compose.yaml` first, then adopted files. Methods, each
//! with a timeout ([`Timeouts`]), taking a [`Target`]`::new(project, env, instance)`:
//! - `up(&target, &resources, &values) -> UpReport { status, values: resource -> {NAME: value}, warnings }`:
//!   lint, `up -d`, wait for every "Is it up?" check, create S3 buckets (`$NAME` reads `values`), fill `gives`.
//! - `stop(&target, &resources)`: containers stopped, data kept; `keep = Session` resources lose theirs.
//! - `down(&target, &resources)`: containers and network removed, volumes kept except Session ones.
//! - `wipe(&target, &resources)`: down plus every volume of the project and its sqlite files. Leaves nothing.
//! - `ps(&target) -> Status { project, services: [ServiceStatus { service, resource, state, health, ports }],
//!   volumes: [VolumeUsage { name, resource, bytes }] }`.
//! - `logs(&target, service, tail, &values) -> String` (values hidden), `connections(&target, &resources,
//!   &values)` (gives, without starting anything), `name(&target)`, `lint_files()`.
//! - Templates in `gives`: `{url} {host} {port} {user} {password} {database} {ui_port}` ([`render`]); user and
//!   password are percent-encoded inside `{url}`.

mod file;
mod lint;
mod recipe;
mod run;
mod values;

pub use file::{AdoptedService, ComposeFile, HEADER, add_to_text, adopt, adopt_text, compose_path, remove_from_text};
pub use lint::{Finding, Severity, errors_text, lint};
pub use recipe::{Blocks, RECIPES, Recipe, check_slug, check_tag, database_name, default_gives, generate_password, image_of, parse_use, recipe, required_values, service_block, var_name};
pub use run::{Compose, Engine, NOT_RUNNING, Output, Published, ServiceStatus, Status, Timeouts, UpReport, VolumeUsage, parse_ps, parse_size, project_name, run_with_timeout, scrub};
pub use values::{Fill, encode_userinfo, fill, gives, render, sqlite_path};

use std::collections::BTreeMap;

/// What kind of failure, so the caller can pick a next step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// Docker (or Compose) isn't installed.
    NotInstalled,
    /// Docker is installed but its daemon doesn't answer.
    NotRunning,
    /// Forge won't do it (a secret in the file, a bad name, someone else's project).
    Refused,
    /// A call ran over its timeout.
    Timeout,
    /// Docker said no.
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: ErrorKind,
    /// What happened and the one thing to do next. Never holds a value from `values`.
    pub message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, message: String) -> Self {
        Error { kind, message }
    }
    pub(crate) fn refused(m: String) -> Self {
        Error::new(ErrorKind::Refused, m)
    }
    pub(crate) fn failed(m: String) -> Self {
        Error::new(ErrorKind::Failed, m)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

/// `keep` in `forge.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Keep {
    #[default]
    Persistent,
    /// Data deleted every time the environment stops.
    Session,
}

/// One `[resource.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResourceSpec {
    pub name: String,
    /// `use = "postgres@17"` -> `Some(("postgres", Some("17")))`.
    pub recipe: Option<(String, Option<String>)>,
    /// `compose = "<service>"`: your own service in a Compose file.
    pub compose_service: Option<String>,
    /// Names the apps get -> templates.
    pub gives: BTreeMap<String, String>,
    pub keep: Keep,
    /// S3 buckets made at start; `$NAME` takes the name from a value.
    pub buckets: Vec<String>,
    /// A full image that replaces the recipe's (`postgres:17-alpine`).
    pub image: Option<String>,
}

impl ResourceSpec {
    pub fn recipe(name: &str, kind: &str, version: Option<&str>) -> Self {
        ResourceSpec { name: name.into(), recipe: Some((kind.into(), version.map(str::to_string))), ..Default::default() }
    }
    pub fn service(name: &str, compose_service: &str) -> Self {
        ResourceSpec { name: name.into(), compose_service: Some(compose_service.into()), ..Default::default() }
    }
    /// From a `use = "kind@version"` value; `redis` becomes valkey; unknown kinds and odd versions are refused.
    pub fn from_use(name: &str, use_: &str) -> Result<Self, Error> {
        let (k, v) = parse_use(use_)?;
        Ok(ResourceSpec::recipe(name, &k, v.as_deref()))
    }
    /// The Compose service it runs as (`None` for sqlite).
    pub fn service_name(&self) -> Option<String> {
        if let Some(s) = &self.compose_service {
            return Some(s.clone());
        }
        let (k, _) = self.recipe.as_ref()?;
        recipe(k).filter(|r| r.port != 0).map(|_| self.name.clone())
    }
    /// Has a recipe with a container (Forge writes its block).
    pub fn has_container_recipe(&self) -> bool {
        self.compose_service.is_none() && self.service_name().is_some()
    }
}

/// Which Compose project: `<prefix>-<project>-<env>[-<instance>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub project: String,
    pub env: String,
    pub instance: Option<String>,
}

impl Target {
    pub fn new(project: &str, env: &str, instance: Option<&str>) -> Self {
        Target { project: project.into(), env: env.into(), instance: instance.map(str::to_string) }
    }
}
