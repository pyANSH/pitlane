//! The shape of `forge.toml` (spec: `docs/spec/FORGE-TOML.md`, section 2).

use indexmap::IndexMap;
use serde::{Deserialize, Deserializer, Serialize};

use crate::parse::Spans;

/// Ordered map, file order kept (so plans and the writer follow the file).
pub type Map<V> = IndexMap<String, V>;

/// Recipes Forge knows (`use = "<recipe>@<version>"`). `sqlite` has no container.
pub const RECIPES: &[&str] = &[
    "postgres",
    "mysql",
    "mongo",
    "valkey",
    "opensearch",
    "s3",
    "mailpit",
    "kafka",
    "rabbitmq",
    "nats",
    "meilisearch",
    "clickhouse",
    "sqlite",
];

/// Placeholders a resource's `gives` may use.
pub const GIVES_PLACEHOLDERS: &[&str] = &["url", "host", "port", "user", "password", "database"];

/// The whole setup file.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    /// Slug: lower-case letters, digits, dashes.
    pub name: String,
    /// Environment used when none is named. `None` means "local".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_env: Option<String>,
    #[serde(default)]
    pub app: Map<App>,
    #[serde(default)]
    pub job: Map<Job>,
    #[serde(default)]
    pub resource: Map<Resource>,
    #[serde(default)]
    pub env: Map<Env>,
    #[serde(default)]
    pub tunnel: Map<Tunnel>,
    #[serde(default)]
    pub secret: Map<Secret>,
    #[serde(default)]
    pub check: Map<Check>,
    /// Line numbers of every key, filled by [`crate::parse`]. Ignored by `==`.
    #[serde(skip)]
    pub spans: Spans,
}

impl PartialEq for Manifest {
    fn eq(&self, o: &Self) -> bool {
        self.name == o.name
            && self.default_env == o.default_env
            && self.app == o.app
            && self.job == o.job
            && self.resource == o.resource
            && self.env == o.env
            && self.tunnel == o.tunnel
            && self.secret == o.secret
            && self.check == o.check
    }
}

/// Where a command runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Runner {
    #[default]
    Host,
    Container,
}

impl Runner {
    pub fn is_host(&self) -> bool {
        *self == Runner::Host
    }
}

/// `limits = { cpus = 2, memory = "4g" }`
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    #[serde(default, deserialize_with = "de_opt_number", skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
}

/// `[app.<name>]`: something that keeps running.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct App {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    pub run: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub open: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    #[serde(default, skip_serializing_if = "Runner::is_host")]
    pub runner: Runner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    #[serde(default, deserialize_with = "de_values", skip_serializing_if = "IndexMap::is_empty")]
    pub values: Map<String>,
    /// Environments it exists in. `None` = all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envs: Option<Vec<String>>,
}

/// `[job.<name>]`: runs once and ends.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    pub run: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    #[serde(default, skip_serializing_if = "Runner::is_host")]
    pub runner: Runner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dockerfile: Option<String>,
    #[serde(default, deserialize_with = "de_values", skip_serializing_if = "IndexMap::is_empty")]
    pub values: Map<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub envs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

/// What happens to a resource's data when its environment stops.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    #[default]
    Persistent,
    Session,
}

impl Keep {
    pub fn is_persistent(&self) -> bool {
        *self == Keep::Persistent
    }
}

/// `[resource.<name>]`: a container Forge runs (or a sqlite file).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    /// `recipe@version`, like `postgres@17`.
    #[serde(default, rename = "use", skip_serializing_if = "Option::is_none")]
    pub use_: Option<String>,
    /// A service name in `.forge/compose.yaml`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose: Option<String>,
    /// Names the apps get, templates with `{url}` `{host}` `{port}` `{user}` `{password}` `{database}`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub gives: Map<String>,
    #[serde(default, skip_serializing_if = "Keep::is_persistent")]
    pub keep: Keep,
    /// For `s3`: bucket names; `$NAME` takes the name from a setting.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub buckets: Vec<String>,
}

impl Resource {
    /// `("postgres", Some("17"))` for `use = "postgres@17"`.
    pub fn recipe(&self) -> Option<(&str, Option<&str>)> {
        let u = self.use_.as_deref()?;
        Some(match u.split_once('@') {
            Some((r, v)) => (r, Some(v)),
            None => (u, None),
        })
    }
}

/// How careful Forge and agents must be in an environment. Ordered: Local < Shared < Production.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Safety {
    Local,
    Shared,
    Production,
}

impl Safety {
    pub fn as_str(&self) -> &'static str {
        match self {
            Safety::Local => "local",
            Safety::Shared => "shared",
            Safety::Production => "production",
        }
    }
    /// The word the window shows: Local, Shared, Live.
    pub fn label(&self) -> &'static str {
        match self {
            Safety::Local => "Local",
            Safety::Shared => "Shared",
            Safety::Production => "Live",
        }
    }
}

/// `aws = { profile = "...", region = "..." }`
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Aws {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
}

/// A per-environment change to one app or job (`app.api.run = "..."` inside `[env.x]`).
/// Every field is optional; a set field replaces the base value (`values` are merged on top).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Override {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<Limits>,
    #[serde(default, deserialize_with = "de_values", skip_serializing_if = "IndexMap::is_empty")]
    pub values: Map<String>,
}

/// `[env.<name>]`: where it runs.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Env {
    /// `None` = the default rule, see [`Manifest::safety`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safety: Option<Safety>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
    /// Jobs, in order, before the apps. Local only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub before: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aws: Option<Aws>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tunnels: Vec<String>,
    /// Plain settings every app and job in this environment gets.
    #[serde(default, deserialize_with = "de_values", skip_serializing_if = "IndexMap::is_empty")]
    pub values: Map<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub app: Map<Override>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub job: Map<Override>,
}

/// `[tunnel.<name>]`: a private cloud address on a local port.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tunnel {
    /// Only `aws-ssm` today.
    pub kind: String,
    /// The server that can reach it.
    pub via: String,
    pub host: String,
    pub port: u16,
    /// Defaults to `port`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
}

impl Tunnel {
    pub fn local_port(&self) -> u16 {
        self.local_port.unwrap_or(self.port)
    }
}

/// One entry of `[secret]`: a name whose value is hidden.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Secret {
    /// Apps (or jobs) that get it. Empty = every app and job.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub apps: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// `"generate"`: Forge makes a random value for local environments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<String>,
}

/// `[check.<name>]`
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Check {
    /// Runs before anything starts.
    #[serde(default, skip_serializing_if = "is_false")]
    pub before: bool,
    /// Runs after this app is up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Like `node>=20`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Accepts strings, numbers and booleans in a `values` table and keeps them as text.
fn de_values<'de, D: Deserializer<'de>>(d: D) -> Result<Map<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Scalar {
        S(String),
        I(i64),
        F(f64),
        B(bool),
    }
    let raw: IndexMap<String, Scalar> = IndexMap::deserialize(d)?;
    Ok(raw
        .into_iter()
        .map(|(k, v)| {
            let s = match v {
                Scalar::S(s) => s,
                Scalar::I(i) => i.to_string(),
                Scalar::F(f) => f.to_string(),
                Scalar::B(b) => b.to_string(),
            };
            (k, s)
        })
        .collect())
}

fn de_opt_number<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Num {
        I(i64),
        F(f64),
    }
    Ok(Option::<Num>::deserialize(d)?.map(|n| match n {
        Num::I(i) => i as f64,
        Num::F(f) => f,
    }))
}
