//! resmap: what each env NAME of a project stands for, and where its value comes from in each environment.
//!
//! Classification reads names only: the names in the vault (every layer, every environment), the names Forge's own
//! connections write or make from their URL, the names in the repo's example env files, and evidence that is not a
//! value: Forge's connections (which container) and its
//! dependency files (pg, mysql2, mongoose...). A need is one resource: a database URL and the split parts of the same
//! database (DB_HOST, DB_PORT, DB_USER...) are one need; every key and every setting is a need of its own.
//!
//! The plan, per environment: what is already there (a value here or inherited, a Forge connection, a name made from
//! one), and for the rest a proposed source: Forge's own container (`connect`, with `derive` for split parts) in a
//! local environment, the value another environment has, or the person (a masked box in the window). The agent and
//! the person pick other sources per need (saved per project under `envmap:<id>`); apply runs the plan. An agent
//! applies only in a local environment and never a copy (copies between environments are the person's): the rest is
//! an approval in the window (`gate`). Values never appear in anything here.

use super::layers::{self, Layer};
use super::profiles::{self, Safety};
use crate::authority::ToolGate;
use crate::engine::{ConnectOpts, Engine};
use crate::store::Project;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

type R<T> = Result<T, String>;

// what a name stands for ----------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    Postgres,
    Mysql,
    Mongo,
    Redis,
    Search,
    S3,
    Kafka,
    Rabbitmq,
    Nats,
    Mail,
    Meilisearch,
    Clickhouse,
    Sqlite,
    Memcached,
    Aws,
    /// Another app or API of this system, over HTTP or gRPC.
    Service,
    /// A third-party API.
    Api,
    Secret,
    Config,
    Other,
}

/// Every kind, as `parse` takes it (errors list these).
pub const KINDS: &str = "postgres, mysql, mongo, redis, search, s3, kafka, rabbitmq, nats, mail, meilisearch, clickhouse, sqlite, memcached, service, api, aws, secret, config, other";

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Postgres => "postgres",
            Kind::Mysql => "mysql",
            Kind::Mongo => "mongo",
            Kind::Redis => "redis",
            Kind::Search => "search",
            Kind::S3 => "s3",
            Kind::Kafka => "kafka",
            Kind::Rabbitmq => "rabbitmq",
            Kind::Nats => "nats",
            Kind::Mail => "mail",
            Kind::Meilisearch => "meilisearch",
            Kind::Clickhouse => "clickhouse",
            Kind::Sqlite => "sqlite",
            Kind::Memcached => "memcached",
            Kind::Aws => "aws",
            Kind::Service => "service",
            Kind::Api => "api",
            Kind::Secret => "secret",
            Kind::Config => "config",
            Kind::Other => "other",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "postgres" | "postgresql" | "pg" => Kind::Postgres,
            "mysql" | "mariadb" => Kind::Mysql,
            "mongo" | "mongodb" => Kind::Mongo,
            "redis" | "valkey" => Kind::Redis,
            "search" | "opensearch" | "elasticsearch" | "elastic" => Kind::Search,
            "s3" | "bucket" | "storage" | "minio" => Kind::S3,
            "kafka" | "redpanda" => Kind::Kafka,
            "rabbitmq" | "rabbit" | "amqp" => Kind::Rabbitmq,
            "nats" => Kind::Nats,
            "mail" | "smtp" | "email" | "mailpit" => Kind::Mail,
            "meilisearch" | "meili" => Kind::Meilisearch,
            "clickhouse" => Kind::Clickhouse,
            "sqlite" | "sqlite3" => Kind::Sqlite,
            "memcached" | "memcache" => Kind::Memcached,
            "aws" => Kind::Aws,
            "service" | "http" | "grpc" | "internal" => Kind::Service,
            "api" | "third-party" | "thirdparty" | "external" => Kind::Api,
            "secret" | "key" | "api key" => Kind::Secret,
            "config" | "setting" | "plain" => Kind::Config,
            "other" => Kind::Other,
            _ => return None,
        })
    }

    /// What it is, as the window says it.
    pub fn word(self) -> &'static str {
        match self {
            Kind::Postgres => "Postgres database",
            Kind::Mysql => "MySQL database",
            Kind::Mongo => "MongoDB database",
            Kind::Redis => "Redis",
            Kind::Search => "OpenSearch",
            Kind::S3 => "S3 storage",
            Kind::Kafka => "Kafka",
            Kind::Rabbitmq => "RabbitMQ",
            Kind::Nats => "NATS",
            Kind::Mail => "Mail server (SMTP)",
            Kind::Meilisearch => "Meilisearch",
            Kind::Clickhouse => "ClickHouse",
            Kind::Sqlite => "SQLite file",
            Kind::Memcached => "Memcached",
            Kind::Aws => "AWS credentials",
            Kind::Service => "Another service",
            Kind::Api => "Outside API",
            Kind::Secret => "Secret key",
            Kind::Config => "Setting",
            Kind::Other => "Other connection",
        }
    }

    /// Forge's container for it (`connect` target without `shared:`).
    pub fn container(self) -> Option<&'static str> {
        Some(match self {
            Kind::Postgres => "postgres",
            Kind::Mysql => "mysql",
            Kind::Mongo => "mongo",
            Kind::Redis => "valkey",
            Kind::Search => "opensearch",
            Kind::S3 => "s3",
            Kind::Kafka => "kafka",
            Kind::Rabbitmq => "rabbitmq",
            Kind::Nats => "nats",
            Kind::Mail => "mailpit",
            Kind::Meilisearch => "meilisearch",
            Kind::Clickhouse => "clickhouse",
            _ => return None,
        })
    }

    fn from_container(k: &str) -> Option<Kind> {
        Some(match crate::containers::split_kind(k).0 {
            "postgres" => Kind::Postgres,
            "mysql" => Kind::Mysql,
            "mongo" => Kind::Mongo,
            "valkey" | "redis" => Kind::Redis,
            "opensearch" => Kind::Search,
            "s3" => Kind::S3,
            "kafka" => Kind::Kafka,
            "rabbitmq" => Kind::Rabbitmq,
            "nats" => Kind::Nats,
            "mailpit" => Kind::Mail,
            "meilisearch" => Kind::Meilisearch,
            "clickhouse" => Kind::Clickhouse,
            _ => return None,
        })
    }

    /// A data store (a database, a cache, search, storage, a queue, mail): one need for its URL and parts, whether
    /// Forge has a container for it or not.
    pub fn is_store(self) -> bool {
        self <= Kind::Memcached
    }
}

/// What a name holds of its resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Url,
    Host,
    Address,
    Port,
    User,
    Password,
    Database,
    Bucket,
    Region,
    KeyId,
    Secret,
    Token,
    Profile,
    Other,
}

impl Part {
    pub fn as_str(self) -> &'static str {
        match self {
            Part::Url => "url",
            Part::Host => "host",
            Part::Address => "address",
            Part::Port => "port",
            Part::User => "user",
            Part::Password => "password",
            Part::Database => "database",
            Part::Bucket => "bucket",
            Part::Region => "region",
            Part::KeyId => "key id",
            Part::Secret => "secret",
            Part::Token => "token",
            Part::Profile => "profile",
            Part::Other => "other",
        }
    }

    /// The `derive` template that makes this part from a connection's URL.
    pub fn template(self) -> Option<&'static str> {
        Some(match self {
            Part::Url => "{url}",
            Part::Host => "{host}",
            Part::Address => "{host}:{port}",
            Part::Port => "{port}",
            Part::User => "{user}",
            Part::Password => "{password}",
            Part::Database => "{database}",
            _ => return None,
        })
    }

    /// A part as an agent says it (`url`, `host`, `key id`...).
    pub fn parse(s: &str) -> Option<Part> {
        Some(match s.trim().to_ascii_lowercase().replace(['_', '-'], " ").as_str() {
            "url" | "uri" | "dsn" | "endpoint" | "connection string" => Part::Url,
            "host" | "hostname" | "server" => Part::Host,
            "address" | "addr" | "brokers" | "broker" => Part::Address,
            "port" => Part::Port,
            "user" | "username" | "login" => Part::User,
            "password" | "pass" => Part::Password,
            "database" | "db" | "name" | "dbname" => Part::Database,
            "bucket" => Part::Bucket,
            "region" => Part::Region,
            "key id" | "keyid" | "id" | "access key id" => Part::KeyId,
            "secret" | "key" | "api key" | "apikey" => Part::Secret,
            "token" => Part::Token,
            "profile" => Part::Profile,
            "other" => Part::Other,
            _ => return None,
        })
    }
}

/// One name, read alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Read {
    pub kind: Kind,
    /// The name says "a database" without saying which (DB_HOST, DATABASE_URL): Postgres until evidence says another.
    pub generic: bool,
    pub part: Part,
    /// Names with the same group are one resource (DB_HOST and DB_PORT: `DB`). Keys and settings: the name itself.
    pub group: String,
    /// The name alone is clear about it.
    pub sure: bool,
}

fn store_word(t: &[&str], i: usize) -> Option<Kind> {
    Some(match t[i] {
        "POSTGRES" | "POSTGRESQL" | "PG" | "PSQL" => Kind::Postgres,
        "MYSQL" | "MARIADB" => Kind::Mysql,
        "MONGO" | "MONGODB" => Kind::Mongo,
        "REDIS" | "VALKEY" => Kind::Redis,
        "OPENSEARCH" | "ELASTICSEARCH" | "ELASTIC" => Kind::Search,
        "KAFKA" => Kind::Kafka,
        "RABBITMQ" | "RABBIT" | "AMQP" => Kind::Rabbitmq,
        "NATS" => Kind::Nats,
        "SMTP" => Kind::Mail,
        "MEILI" | "MEILISEARCH" => Kind::Meilisearch,
        "CLICKHOUSE" => Kind::Clickhouse,
        "MEMCACHED" => Kind::Memcached,
        // Short words count only as the whole prefix: ES_HOST, CACHE_URL.
        "ES" if i == 0 && t.len() <= 2 => Kind::Search,
        "CACHE" if i == 0 && t.len() <= 2 => Kind::Redis,
        // MAIL only right before the part (MAIL_HOST, MAIL_PORT), never alone (MAIL, MAIL_FROM_ADDRESS).
        "MAIL" if i == 0 && t.len() == 1 => Kind::Mail,
        _ => return None,
    })
}

/// The part a name ends in and how many words that takes.
fn part_of(t: &[&str]) -> (Part, usize) {
    let n = t.len();
    if n >= 2 && t[n - 2] == "CONNECTION" && t[n - 1] == "STRING" {
        return (Part::Url, 2);
    }
    if n >= 3 && t[n - 3] == "ACCESS" && t[n - 2] == "KEY" && t[n - 1] == "ID" {
        return (Part::KeyId, 3);
    }
    if n >= 2 && t[n - 2] == "BOOTSTRAP" && t[n - 1] == "SERVERS" {
        return (Part::Address, 2);
    }
    let p = match t[n - 1] {
        "URL" | "URI" | "DSN" | "CONNECTION" | "CONN" | "CONNSTR" | "ENDPOINT" | "NODE" | "NODES" => Part::Url,
        "HOST" | "HOSTNAME" | "SERVER" => Part::Host,
        "ADDR" | "ADDRESS" | "BROKERS" | "BROKER" => Part::Address,
        "PORT" => Part::Port,
        "USER" | "USERNAME" | "LOGIN" => Part::User,
        "PASS" | "PASSWORD" | "PWD" | "PASSWD" => Part::Password,
        "NAME" | "DB" | "DATABASE" | "DBNAME" if n >= 2 => Part::Database,
        _ => Part::Other,
    };
    (p, if p == Part::Other { 0 } else { 1 })
}

fn secretish(t: &[&str]) -> bool {
    let last = t[t.len() - 1];
    matches!(last, "KEY" | "SECRET" | "TOKEN" | "PASSWORD" | "PASS" | "PWD" | "PASSWD" | "APIKEY" | "SALT" | "PEPPER" | "DSN" | "CREDENTIALS" | "CREDS" | "PASSPHRASE")
        || t.iter().any(|x| matches!(*x, "SECRET" | "PRIVATE" | "APIKEY"))
        || t.windows(2).any(|w| w == ["API", "KEY"] || w == ["ACCESS", "KEY"])
}

/// What one name stands for, from the name alone.
pub fn read_name(name: &str) -> Read {
    let up = name.to_ascii_uppercase();
    let mk = |kind, generic, part, group: &str, sure| Read { kind, generic, part, group: group.to_string(), sure };
    // libpq's own names.
    let pg = match up.as_str() {
        "PGHOST" => Some(Part::Host),
        "PGPORT" => Some(Part::Port),
        "PGUSER" => Some(Part::User),
        "PGPASSWORD" => Some(Part::Password),
        "PGDATABASE" => Some(Part::Database),
        _ => None,
    };
    if let Some(part) = pg {
        return mk(Kind::Postgres, false, part, "PG", true);
    }
    let t: Vec<&str> = up.split('_').filter(|x| !x.is_empty()).collect();
    if t.is_empty() {
        return mk(Kind::Config, false, Part::Other, &up, false);
    }
    let has = |w: &str| t.contains(&w);
    let s3 = has("S3") || has("MINIO") || t.iter().any(|x| x.starts_with("BUCKET"));
    if s3 {
        let part = if t.iter().any(|x| x.starts_with("BUCKET")) {
            Part::Bucket
        } else if has("ENDPOINT") || has("URL") || has("HOST") {
            Part::Url
        } else if has("REGION") {
            Part::Region
        } else if has("SECRET") {
            Part::Secret
        } else if has("ACCESS") && has("KEY") {
            Part::KeyId
        } else {
            Part::Other
        };
        return mk(Kind::S3, false, part, "S3", true);
    }
    if t[0] == "AWS" {
        let part = if has("SECRET") {
            Part::Secret
        } else if has("ACCESS") && has("KEY") {
            Part::KeyId
        } else if has("SESSION") || has("TOKEN") {
            Part::Token
        } else if has("REGION") {
            Part::Region
        } else if has("PROFILE") {
            Part::Profile
        } else if has("ENDPOINT") || has("URL") {
            Part::Url
        } else {
            Part::Other
        };
        return mk(Kind::Aws, false, part, "AWS", true);
    }
    let (mut part, took) = part_of(&t);
    let rest = &t[..t.len() - took];
    let specific = (0..rest.len()).find_map(|i| store_word(rest, i).map(|k| (i, k)));
    let generic = rest.iter().position(|x| matches!(*x, "DB" | "DATABASE"));
    // A whole name that is only the store: REDIS, DATABASE.
    if part == Part::Other && t.len() == 1 && (specific.is_some_and(|x| x.1 != Kind::Mail) || generic.is_some()) {
        part = Part::Url;
    }
    if part == Part::Other || (specific.is_none() && generic.is_none()) {
        // Not a store's URL or part: a key, or a setting (DB_POOL_SIZE, API_URL, PORT).
        return if secretish(&t) { mk(Kind::Secret, false, Part::Other, &up, true) } else { mk(Kind::Config, false, Part::Other, &up, false) };
    }
    // The group: the words before the part, DATABASE said as DB, a DB after the store's word dropped (POSTGRES_DB_HOST
    // is POSTGRES's host).
    let mut g: Vec<&str> = rest.iter().map(|x| if *x == "DATABASE" { "DB" } else { *x }).collect();
    if specific.is_some() && g.len() >= 2 && g[g.len() - 1] == "DB" && store_word(&g, g.len() - 2).is_some() {
        g.pop();
    }
    let group = if g.is_empty() { up.clone() } else { g.join("_") };
    match specific {
        Some((_, kind)) => {
            // A Redis "DB" is its index, a setting of it; only databases have a database name.
            if part == Part::Database && !matches!(kind, Kind::Postgres | Kind::Mysql | Kind::Mongo | Kind::Clickhouse) {
                part = Part::Other;
            }
            mk(kind, false, part, &group, true)
        }
        None => mk(Kind::Postgres, true, part, &group, false),
    }
}

// the project's names and the evidence -------------------------------------------------------------------------------

/// One resource the project needs, or one key, or one setting.
#[derive(Clone, Debug)]
pub struct Need {
    pub id: String,
    pub kind: Kind,
    pub names: Vec<(String, Part)>,
    /// The service it belongs to (its section of the vault, the connection, the folder of the example file).
    pub service: Option<String>,
    pub confidence: &'static str,
    pub evidence: Vec<String>,
    /// From the agent's connections map (`connmap`): its label, its connection id, where the code uses it and where
    /// it is hard-coded (paths only).
    pub label: Option<String>,
    pub slot: Option<String>,
    pub used_in: Vec<String>,
    pub hardcoded: Vec<String>,
}

impl Need {
    fn new(id: String, kind: Kind, names: Vec<(String, Part)>, service: Option<String>, confidence: &'static str, evidence: Vec<String>) -> Need {
        Need { id, kind, names, service, confidence, evidence, label: None, slot: None, used_in: vec![], hardcoded: vec![] }
    }

    /// The name its address goes in: the URL name (Kafka: its brokers' address).
    fn url_name(&self) -> Option<&str> {
        self.names.iter().find(|x| x.1 == Part::Url || (self.kind == Kind::Kafka && x.1 == Part::Address)).map(|x| x.0.as_str())
    }

    /// The one name a `link:` fills: its URL name, else its only name.
    fn link_name(&self) -> Option<&str> {
        self.names.iter().find(|x| x.1 == Part::Url).or(if self.names.len() == 1 { self.names.first() } else { None }).map(|x| x.0.as_str())
    }

    /// Another service can fill it with a `link:` (`http://localhost:<port>`).
    fn linkable(&self) -> bool {
        match self.kind {
            Kind::Service => self.link_name().is_some(),
            // A URL, never a host-only name (a link gives `http://localhost:<port>`).
            Kind::Config => self.names.len() == 1 && ["_URL", "_URI", "_ENDPOINT"].iter().any(|x| self.names[0].0.to_ascii_uppercase().ends_with(x)),
            _ => false,
        }
    }
}

/// The ids a need's names had before (a key, a setting, a store's group, AWS) and its connection's, without its own id:
/// a pick or a kind saved under one of them still counts when the need's id changed.
fn legacy_ids(id: &str, names: &[(String, Part)], slot: Option<&str>) -> Vec<String> {
    let mut v: Vec<String> = vec![];
    if let Some(s) = slot {
        v.push(format!("conn:{s}"));
    }
    for (n, _) in names {
        let r = read_name(n);
        if r.kind.is_store() {
            v.push(format!("store:{}", r.group));
        } else if r.kind == Kind::Aws {
            v.push("aws".into());
        }
        v.push(format!("key:{n}"));
        v.push(format!("setting:{n}"));
    }
    let mut seen = BTreeSet::new();
    v.retain(|x| x != id && seen.insert(x.clone()));
    v
}

/// What `m` (saved kinds, or one environment's saved picks) holds for a need: under its id, else under an id it had
/// before (`legacy_ids`).
fn said_for<'a>(m: &'a Value, id: &str, names: &[(String, Part)], slot: Option<&str>) -> Option<&'a str> {
    std::iter::once(id.to_string()).chain(legacy_ids(id, names, slot)).find_map(|k| m.get(&k).and_then(|v| v.as_str()))
}

/// What the plan is read from (names and evidence only).
struct Facts {
    envs: Vec<String>,
    /// Vault owners of the project (its own, each service's, its group's) with the service's name.
    owners: Vec<(String, Option<String>)>,
    /// Names held, per owner index and environment.
    held: HashMap<(usize, String), BTreeSet<String>>,
    /// Forge's connections: the connection, its container kind, its service's name.
    edges: Vec<(crate::store::Edge, Option<Kind>, String, String)>,
    examples: BTreeMap<String, String>,
    deps: Vec<(Kind, &'static str)>,
    bases: BTreeMap<String, String>,
    /// The agent's connections map, when there is one.
    report: Option<super::connmap::Report>,
    /// The project's service names.
    services: Vec<String>,
}

const DEP_FILES: &[&str] = &["package.json", "requirements.txt", "pyproject.toml", "Pipfile", "Gemfile", "go.mod", "Cargo.toml", "composer.json", "pom.xml", "build.gradle", "prisma/schema.prisma"];
const DEP_MARKS: &[(Kind, &str)] = &[
    (Kind::Postgres, "\"pg\""),
    (Kind::Postgres, "psycopg"),
    (Kind::Postgres, "asyncpg"),
    (Kind::Postgres, "postgres"),
    (Kind::Postgres, "jackc/pgx"),
    (Kind::Postgres, "lib/pq"),
    (Kind::Postgres, "npgsql"),
    (Kind::Mysql, "mysql"),
    (Kind::Mysql, "mariadb"),
    (Kind::Mongo, "mongoose"),
    (Kind::Mongo, "mongodb"),
    (Kind::Mongo, "pymongo"),
    (Kind::Kafka, "kafkajs"),
    (Kind::Kafka, "kafka-python"),
    (Kind::Kafka, "confluent-kafka"),
    (Kind::Rabbitmq, "amqplib"),
    (Kind::Nats, "\"nats\""),
    (Kind::Nats, "nats-py"),
    (Kind::Nats, "nats-io/nats.go"),
    (Kind::Mail, "nodemailer"),
    (Kind::Clickhouse, "@clickhouse/client"),
    (Kind::Clickhouse, "clickhouse-connect"),
    (Kind::Meilisearch, "meilisearch"),
];

fn small_file(p: &Path) -> Option<Vec<u8>> {
    let m = std::fs::symlink_metadata(p).ok()?;
    if !m.is_file() || m.len() > 512 * 1024 {
        return None;
    }
    std::fs::read(p).ok()
}

/// The folders to look in: the project's and each service's own (inside the project only).
fn folders(p: &Project, services: &[crate::store::Service]) -> Vec<(std::path::PathBuf, Option<String>)> {
    let root = Path::new(&p.path).to_path_buf();
    let mut out = vec![(root.clone(), None)];
    for s in services {
        let cwd = s.cwd.trim_matches('/');
        if cwd.is_empty() || cwd == "." || cwd.split('/').any(|x| x == "..") {
            continue;
        }
        let d = root.join(cwd);
        if !out.iter().any(|(x, _)| *x == d) {
            out.push((d, Some(s.name.clone())));
        }
    }
    out
}

fn facts(e: &Engine, p: &Project) -> Facts {
    let services = e.store.services(Some(&p.id));
    let mut owners: Vec<(String, Option<String>)> = vec![];
    for l in layers::project_layers(e, p) {
        let svc = match &l {
            Layer::Service { name, .. } => Some(name.clone()),
            _ => None,
        };
        owners.push((l.owner(), svc));
    }
    let mut envs = layers::env_slugs(e, p);
    for (o, _) in &owners {
        for x in e.vault.envs(o) {
            if !envs.contains(&x) {
                envs.push(x);
            }
        }
    }
    let mut held = HashMap::new();
    for (i, (o, _)) in owners.iter().enumerate() {
        for x in &envs {
            let names: BTreeSet<String> = e.vault.names(o, x).unwrap_or_default().into_iter().map(|n| n.name).collect();
            if !names.is_empty() {
                held.insert((i, x.clone()), names);
            }
        }
    }
    let res = e.store.resources(Some(&p.id));
    let edges = e
        .store
        .edges(Some(&p.id))
        .into_iter()
        .filter_map(|x| {
            let s = services.iter().find(|s| s.id == x.service_id)?;
            let rk = res.iter().find(|r| r.id == x.resource_id).map(|r| r.kind.clone()).unwrap_or_default();
            Some((x, Kind::from_container(&rk), s.name.clone(), crate::containers::split_kind(&rk).0.to_string()))
        })
        .collect();
    let mut examples = BTreeMap::new();
    let mut deps: Vec<(Kind, &'static str)> = vec![];
    for (dir, svc) in folders(p, &services) {
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut files: Vec<String> = rd.flatten().map(|f| f.file_name().to_string_lossy().into_owned()).filter(|n| layers::is_env_file(n) && layers::is_example(n)).collect();
            files.sort();
            for f in files {
                let Some(bytes) = small_file(&dir.join(&f)) else { continue };
                let rel = match &svc {
                    Some(_) => dir.strip_prefix(&p.path).map(|r| format!("{}/{f}", r.to_string_lossy().replace('\\', "/"))).unwrap_or(f.clone()),
                    None => f.clone(),
                };
                for n in super::dotenv::parse(&bytes).names() {
                    examples.entry(n).or_insert_with(|| rel.clone());
                }
            }
        }
        for f in DEP_FILES {
            let Some(bytes) = small_file(&dir.join(f)) else { continue };
            let text = String::from_utf8_lossy(&bytes).to_ascii_lowercase();
            for (k, m) in DEP_MARKS {
                if text.contains(m) && !deps.iter().any(|(x, _)| x == k) {
                    deps.push((*k, m));
                }
            }
        }
    }
    let report = super::connmap::load(e, &p.id);
    let services = services.into_iter().map(|s| s.name).collect();
    Facts { envs, owners, held, edges, examples, deps, bases: layers::bases_of(e, &p.id), report, services }
}

/// The settings this keeps: `{kinds: {needId: kind}, choices: {env: {needId: source}}}`.
fn saved(e: &Engine, pid: &str) -> Value {
    e.store.setting(&format!("envmap:{pid}")).filter(|v| v.is_object()).unwrap_or_else(|| json!({}))
}

fn dep_word(m: &str) -> String {
    m.trim_matches('"').to_string()
}

/// The project's needs, from every name it has anywhere, with the evidence for each.
fn needs_of(e: &Engine, p: &Project, f: &Facts) -> Vec<Need> {
    // Every name, with the service it belongs to.
    let mut names: BTreeMap<String, Option<String>> = BTreeMap::new();
    for ((i, _), set) in &f.held {
        for n in set {
            let svc = f.owners[*i].1.clone();
            let slot = names.entry(n.clone()).or_insert(None);
            if slot.is_none() {
                *slot = svc;
            }
        }
    }
    for (x, _, svc, _) in &f.edges {
        for n in std::iter::once(&x.env_name).chain(x.derive.keys()) {
            names.insert(n.clone(), Some(svc.clone()));
        }
    }
    for n in f.examples.keys() {
        names.entry(n.clone()).or_insert(None);
    }
    // Names Forge sets on its own are not the project's to map.
    names.retain(|n, _| !n.starts_with("FORGE_") && crate::vault::valid_name(n));
    let kinds_said = saved(e, &p.id).get("kinds").cloned().unwrap_or(json!({}));
    // Group -> (the first name's reading, the names with their parts, the service).
    type Group = (Read, Vec<(String, Part)>, Option<String>);
    let mut groups: BTreeMap<String, Group> = BTreeMap::new();
    let mut alone: Vec<Need> = vec![];
    for (n, svc) in names {
        let r = read_name(&n);
        if r.kind.is_store() || r.kind == Kind::Aws {
            let g = groups.entry(r.group.clone()).or_insert_with(|| (r.clone(), vec![], None));
            g.1.push((n.clone(), r.part));
            if g.2.is_none() {
                g.2 = svc;
            }
            continue;
        }
        let id = format!("{}:{n}", if r.kind == Kind::Secret { "key" } else { "setting" });
        let mut ev = vec![if r.kind == Kind::Secret { "the name says it's a secret".to_string() } else { "nothing in the name says it's a secret or a database".to_string() }];
        if let Some(file) = f.examples.get(&n) {
            ev.push(format!("listed in {file}"));
        }
        alone.push(Need::new(id, r.kind, vec![(n, Part::Other)], svc, if r.sure { "high" } else { "medium" }, ev));
    }
    let mut out: Vec<Need> = vec![];
    for (group, (r, names, svc)) in groups {
        let id = if r.kind == Kind::Aws { "aws".to_string() } else { format!("store:{group}") };
        let mut ev: Vec<String> = vec![];
        let mut kind = r.kind;
        let mut confidence = if r.sure { "high" } else { "low" };
        let mut svc = svc;
        // Forge's own connection for one of these names says which container it is.
        let conn = f.edges.iter().find(|(x, ..)| names.iter().any(|(n, _)| *n == x.env_name || x.derive.contains_key(n)));
        if let Some((x, k, s, _)) = conn {
            if let Some(k) = k
                && r.generic
            {
                kind = *k;
            }
            confidence = "high";
            svc = Some(s.clone());
            let wh = if x.envs.is_empty() { String::new() } else { format!(" in {}", x.envs.join(", ")) };
            ev.push(format!("Forge connects {s} to its own {} as {}{wh}", k.unwrap_or(kind).word(), x.env_name));
        } else if r.generic {
            let dk: Vec<&(Kind, &str)> = f.deps.iter().filter(|(k, _)| matches!(k, Kind::Postgres | Kind::Mysql | Kind::Mongo)).collect();
            if dk.len() == 1 {
                kind = dk[0].0;
                confidence = "medium";
                ev.push(format!("the name says a database; the app's dependencies use {}", dep_word(dk[0].1)));
            } else if let Some((k, m)) = dk.first() {
                kind = *k;
                ev.push(format!("the name says a database; the app's dependencies use {} (and others)", dep_word(m)));
            } else {
                ev.push("the name says a database but not which; Postgres is a guess".into());
            }
        } else {
            ev.push(format!("the name says {}", kind.word()));
        }
        // A store stays a store (a kind saved under a key's or setting's old id may not fit).
        if let Some(k) = said_for(&kinds_said, &id, &names, None).and_then(Kind::parse).filter(|k| id == "aws" || k.is_store()) {
            if k != kind {
                ev.push(format!("set to {} by hand", k.word()));
            }
            kind = k;
            confidence = "high";
        }
        let listed: Vec<&String> = names.iter().filter_map(|(n, _)| f.examples.get(n)).collect::<BTreeSet<_>>().into_iter().collect();
        for file in listed {
            ev.push(format!("listed in {file}"));
        }
        out.push(Need::new(id, kind, names, svc, confidence, ev));
    }
    // A store whose kind was set to a key or a setting by hand stays one need; keys and settings come after stores.
    let mut alone: Vec<Need> = alone
        .into_iter()
        .map(|mut n| {
            if let Some(k) = said_for(&kinds_said, &n.id, &n.names, None).and_then(Kind::parse).filter(|k| !k.is_store() && *k != Kind::Aws) {
                n.kind = k;
                n.confidence = "high";
            }
            n
        })
        .collect();
    if let Some(rep) = &f.report {
        overlay(rep, &mut out, &mut alone, &f.services, &kinds_said);
    }
    // Databases first, then Redis, search, storage, queues, AWS, services and APIs; keys and settings come after.
    out.sort_by(|a, b| (a.kind, &a.id).cmp(&(b.kind, &b.id)));
    out.extend(alone);
    out
}

/// The agent's map over the needs read from names: each reported connection takes its names from whatever need held
/// them (a need left with no names goes) and becomes one need with its label. Its id: the old need's when it has
/// exactly that need's names, or when a database/store/AWS need holds the most of them and at least half (saved picks
/// stay); else `conn:<its id>`. A name two connections list goes to the first; a connection left with no names adds
/// its label to that one. One reported with no names but hard-coded places is a need with no names; one with neither
/// is left out.
fn overlay(rep: &super::connmap::Report, out: &mut Vec<Need>, alone: &mut Vec<Need>, services: &[String], kinds_said: &Value) {
    let who = rep.who();
    // Name -> the index in `made` of the connection that took it.
    let mut claimed: BTreeMap<String, usize> = BTreeMap::new();
    let mut made: Vec<Need> = vec![];
    for c in &rep.connections {
        let names: Vec<(String, Part)> = c.names.iter().filter(|(n, _)| !claimed.contains_key(n)).cloned().collect();
        if names.is_empty() {
            if let Some(i) = c.names.iter().find_map(|(n, _)| claimed.get(n)) {
                let line = format!("{who} also lists it as: {}", c.label);
                if !made[*i].evidence.contains(&line) {
                    made[*i].evidence.push(line);
                }
                continue;
            }
            if c.hardcoded.is_empty() {
                continue;
            }
        }
        for (n, _) in &names {
            claimed.insert(n.clone(), made.len());
        }
        let set: BTreeSet<&str> = names.iter().map(|x| x.0.as_str()).collect();
        let taken: BTreeSet<String> = made.iter().map(|n| n.id.clone()).collect();
        let overlap = |n: &Need| n.names.iter().filter(|x| set.contains(x.0.as_str())).count();
        let exact = out.iter().chain(alone.iter()).find(|n| !set.is_empty() && n.names.len() == set.len() && overlap(n) == set.len());
        let most = out.iter().filter(|n| n.id.starts_with("store:") || n.id == "aws").max_by_key(|n| (overlap(n), std::cmp::Reverse(n.id.clone()))).filter(|n| overlap(n) > 0 && overlap(n) * 2 >= set.len());
        let same = exact.or(most).map(|n| n.id.clone()).filter(|id| !taken.contains(id));
        let used = c.used_in.first().map(|u| format!("; used in {u}")).unwrap_or_default();
        let mut ev = vec![format!("{who} found it: {}{used}", c.label)];
        let mut old_svc = None;
        for n in out.iter_mut().chain(alone.iter_mut()) {
            if n.names.iter().any(|x| set.contains(x.0.as_str())) {
                for x in &n.evidence {
                    if !ev.contains(x) {
                        ev.push(x.clone());
                    }
                }
                if old_svc.is_none() {
                    old_svc = n.service.clone();
                }
                n.names.retain(|x| !set.contains(x.0.as_str()));
            }
        }
        // The need whose id it keeps, when names are left in it, goes on as `<id>-more` (its picks still read through
        // `legacy_ids`).
        if let Some(id) = &same
            && let Some(n) = out.iter_mut().chain(alone.iter_mut()).find(|n| n.id == *id && !n.names.is_empty())
        {
            n.id = format!("{id}-more");
        }
        let id = same.unwrap_or_else(|| format!("conn:{}", c.id));
        let mut kind = c.kind;
        if let Some(k) = said_for(kinds_said, &id, &names, Some(&c.id)).and_then(Kind::parse) {
            if k != kind {
                ev.push(format!("set to {} by hand", k.word()));
            }
            kind = k;
        }
        let service = c.services.iter().find(|s| services.contains(s)).cloned().or(old_svc);
        let mut n = Need::new(id, kind, names, service, "high", ev);
        n.label = Some(c.label.clone());
        n.slot = Some(c.id.clone());
        n.used_in = c.used_in.clone();
        n.hardcoded = c.hardcoded.clone();
        made.push(n);
    }
    out.retain(|n| !n.names.is_empty());
    alone.retain(|n| !n.names.is_empty());
    out.extend(made);
}

// the plan -------------------------------------------------------------------------------------------------------------

/// A source someone can pick for a need.
#[derive(Clone, Debug, PartialEq)]
pub struct Opt {
    /// `container` | `copy:<env>` | `ask` | `leave` | `keep`.
    pub source: String,
    pub words: String,
    /// An agent may apply it here without asking the person.
    pub agent: bool,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub need: Need,
    /// `ready` | `partly` | `missing`.
    pub status: &'static str,
    pub have: Vec<String>,
    pub missing: Vec<String>,
    pub where_: String,
    pub options: Vec<Opt>,
    pub source: String,
    pub picked: bool,
    /// Where its value comes from here, in one word: `forge` (Forge's own container), `external` (a value someone
    /// gave), `none` (nothing yet).
    pub from: &'static str,
}

/// Where a need's value comes from, from what the plan found (names only, never a value): any name Forge's own
/// connection or link fills -> `forge`; nothing set -> `none`; else `external`.
pub fn origin(status: &str, wheres: &[String]) -> &'static str {
    if status == "missing" {
        "none"
    } else if wheres.iter().any(|w| w.starts_with("Forge's own") || w.starts_with("made from") || w.starts_with("Forge links")) {
        "forge"
    } else {
        "external"
    }
}

impl Row {
    fn opt(&self) -> Option<&Opt> {
        self.options.iter().find(|o| o.source == self.source)
    }
    /// Apply does something for it.
    pub fn actionable(&self) -> bool {
        self.status != "ready" && !matches!(self.source.as_str(), "keep" | "leave")
    }
}

pub struct Plan {
    pub project: String,
    pub project_name: String,
    pub env: String,
    pub env_name: String,
    pub safety: Safety,
    pub rows: Vec<Row>,
    /// When the agent's connections map was made and by whom (`claude`, `t3`, `agent`).
    pub mapped: Option<(u64, String)>,
}

/// "A", "A and B", "A, B and 3 more".
fn names_list(v: &[String]) -> String {
    match v.len() {
        0 => String::new(),
        1 => v[0].clone(),
        2 => format!("{} and {}", v[0], v[1]),
        3 => format!("{}, {} and {}", v[0], v[1], v[2]),
        n => format!("{}, {} and {} more", v[0], v[1], n - 2),
    }
}

/// A name a connection can make from its URL (a part it knows, a name Forge may set).
fn derivable(n: &str, pt: Part) -> bool {
    pt.template().is_some() && profiles::settable_name(n)
}

/// The name a container's URL goes in when the need has none (only split parts).
fn url_name_for(need: &Need, all: &BTreeSet<String>) -> String {
    if let Some(n) = need.url_name() {
        return n.to_string();
    }
    let group = match need.id.strip_prefix("store:") {
        Some(g) => g.to_string(),
        None => name_group(need),
    };
    let group = group.as_str();
    let mut tries = vec![];
    let default = crate::engine::default_env_name(need.kind.container().unwrap_or("postgres"));
    if matches!(group, "DB" | "PG") || default.split('_').next() == Some(group) {
        tries.push(default.to_string());
    }
    tries.push(format!("{group}_URL"));
    tries.push(format!("FORGE_{group}_URL"));
    tries.into_iter().find(|n| !all.contains(n) && profiles::settable_name(n)).unwrap_or_else(|| format!("FORGE_{group}_URL"))
}

/// The words a need's names share (MEILI_HOST and MEILI_PORT: `MEILI`); one name: all but its last word; else the
/// connection's id.
fn name_group(need: &Need) -> String {
    let words: Vec<Vec<&str>> = need.names.iter().map(|(n, _)| n.split('_').filter(|x| !x.is_empty()).collect()).collect();
    let mut common: Vec<&str> = words.first().cloned().unwrap_or_default();
    for w in &words[1.min(words.len())..] {
        let k = common.iter().zip(w.iter()).take_while(|(a, b)| a == b).count();
        common.truncate(k);
    }
    if words.len() == 1 && !common.is_empty() {
        common.pop();
    }
    let g = common.join("_").to_ascii_uppercase();
    if crate::vault::valid_name(&g) {
        g
    } else {
        need.slot.clone().unwrap_or_else(|| "SERVICE".into()).to_ascii_uppercase().replace('-', "_")
    }
}

impl Facts {
    /// Where `name` has a value in `env` (own or inherited), as words; None: nowhere.
    fn value_in(&self, env: &str, name: &str) -> Option<String> {
        let mut at = vec![env.to_string()];
        at.extend(layers::chain_in(&self.bases, env));
        for (k, x) in at.iter().enumerate() {
            if (0..self.owners.len()).any(|i| self.held.get(&(i, x.clone())).is_some_and(|s| s.contains(name))) {
                return Some(if k == 0 { "set here".into() } else { format!("from {}", layers::title_of(x)) });
            }
        }
        None
    }

    /// Environments other than `env` that hold every one of `names` themselves (what a copy reads), not a group's.
    fn holders(&self, env: &str, names: &[String]) -> Vec<String> {
        self.envs
            .iter()
            .filter(|x| *x != env)
            .filter(|x| names.iter().all(|n| self.owners.iter().enumerate().any(|(i, (o, _))| !o.starts_with("group:") && self.held.get(&(i, (*x).clone())).is_some_and(|s| s.contains(n)))))
            .cloned()
            .collect()
    }
}

/// The plan for `env`: each need, what is there, what is proposed. `overrides`: need id (or one of its names) ->
/// source, over the saved picks.
pub fn plan(e: &Engine, p: &Project, env: &str, overrides: &BTreeMap<String, String>) -> Plan {
    let f = facts(e, p);
    let needs = needs_of(e, p, &f);
    let safety = profiles::safety(e, &p.id, env);
    let env_name = layers::env_name(e, p, env);
    let all_names: BTreeSet<String> = needs.iter().flat_map(|n| n.names.iter().map(|x| x.0.clone())).collect();
    let picks = saved(e, &p.id).get("choices").and_then(|c| c.get(env)).cloned().unwrap_or(json!({}));
    // Every Forge service (every project) and the links this project's services have here, by (from service, name).
    let all_services = e.store.services(None);
    let project_names: HashMap<String, String> = e.store.projects().into_iter().map(|x| (x.id, x.name)).collect();
    let title = |s: &crate::store::Service| format!("{} · {}", project_names.get(&s.project_id).cloned().unwrap_or_else(|| s.project_id.clone()), s.name);
    let linked: HashMap<(String, String), String> = e
        .store
        .links()
        .into_iter()
        .filter(|l| crate::deps::applies(&l.envs, env))
        .filter_map(|l| {
            let from = all_services.iter().find(|s| s.id == l.from_service_id && s.project_id == p.id)?;
            let to = all_services.iter().find(|s| s.id == l.to_service_id)?;
            Some(((from.name.clone(), l.env_name.clone()), title(to)))
        })
        .collect();
    let mut rows = vec![];
    for need in needs {
        let mut have = vec![];
        let mut missing = vec![];
        let mut wheres: Vec<String> = vec![];
        // A link fills a name for the service it is from: the need's, or the project's first (as apply makes it).
        let from = need.service.clone().or_else(|| f.services.first().cloned()).unwrap_or_default();
        for (n, _) in &need.names {
            let link = linked.get(&(from.clone(), n.clone()));
            // A name a Forge connection makes (or writes) where it applies.
            let conn = f.edges.iter().find(|(x, ..)| crate::deps::applies(&x.envs, env) && (x.env_name == *n || (x.derive.contains_key(n) && f.value_in(env, &x.env_name).is_some())));
            let w = match conn {
                _ if link.is_some() => link.map(|t| format!("Forge links it to {t}")),
                Some((x, k, _, _)) if x.env_name == *n && f.value_in(env, n).is_some() => Some(format!("Forge's own {}", k.map(|k| k.word()).unwrap_or("database"))),
                Some((x, ..)) if x.env_name != *n => Some(format!("made from {}", x.env_name)),
                _ => f.value_in(env, n),
            };
            match w {
                Some(w) => {
                    have.push(n.clone());
                    if !wheres.contains(&w) {
                        wheres.push(w);
                    }
                }
                None => missing.push(n.clone()),
            }
        }
        // A connection the code has hard-coded has no name yet: nothing here can set it.
        let status = if need.names.is_empty() {
            "missing"
        } else if missing.is_empty() {
            "ready"
        } else if have.is_empty() {
            "missing"
        } else {
            "partly"
        };
        // The sources.
        let mut options: Vec<Opt> = vec![];
        if need.names.is_empty() {
            options.push(Opt { source: "leave".into(), words: "hard-coded in the code: make it read an env var first".into(), agent: true });
        } else if status == "ready" {
            options.push(Opt { source: "keep".into(), words: format!("already set ({})", wheres.join(", ")), agent: true });
        } else {
            let url = url_name_for(&need, &all_names);
            let url_taken = have.contains(&url) && !f.edges.iter().any(|(x, ..)| x.env_name == url);
            let endpoint = need.kind != Kind::S3 || need.names.iter().any(|x| x.1 == Part::Url);
            if safety == Safety::Local && need.kind.container().is_some() && !url_taken && endpoint {
                let made: Vec<String> = need.names.iter().filter(|(n, pt)| *n != url && derivable(n, *pt)).map(|x| x.0.clone()).collect();
                let rest: Vec<String> = need.names.iter().filter(|(n, pt)| *n != url && !derivable(n, *pt) && missing.contains(n)).map(|x| x.0.clone()).collect();
                let mut w = format!("Forge's own {} on this computer", need.kind.word());
                if need.url_name().is_none() {
                    w.push_str(&format!(" (its address in {url}"));
                    w.push_str(if made.is_empty() { ")" } else { "; " });
                } else if !made.is_empty() {
                    w.push_str(" (");
                }
                if !made.is_empty() {
                    w.push_str(&format!("{} made from it)", names_list(&made)));
                }
                if !rest.is_empty() {
                    w.push_str(&format!("; you set {}", names_list(&rest)));
                }
                options.push(Opt { source: "container".into(), words: w, agent: true });
            }
            // Another Forge service on this computer (any project's, not its own).
            if safety == Safety::Local && need.linkable() && need.link_name().is_some_and(|n| missing.iter().any(|m| m == n)) {
                for s in &all_services {
                    if s.project_id == p.id && s.name == from {
                        continue;
                    }
                    if let Some(port) = e.effective_port(s) {
                        options.push(Opt { source: format!("link:{}/{}", s.project_id, s.name), words: format!("{} on this computer (port {port})", title(s)), agent: true });
                    }
                }
            }
            let mut holders = f.holders(env, &missing);
            // Same care first, then less protected, then more protected (a copy down raises this one).
            holders.sort_by_key(|x| {
                let s = profiles::safety(e, &p.id, x);
                (if s == safety { 0 } else if s < safety { 1 } else { 2 }, x.clone())
            });
            for x in holders {
                let s = profiles::safety(e, &p.id, x.as_str());
                // A database of this computer is no use to a shared environment, and the other way round only on purpose.
                if need.kind.is_store() && (s == Safety::Local) != (safety == Safety::Local) && safety != Safety::Local {
                    continue;
                }
                let mut w = format!("same value as {}", layers::env_name(e, p, &x));
                if s > safety {
                    w.push_str(&format!(" ({env_name} then counts as {})", s.as_str()));
                }
                options.push(Opt { source: format!("copy:{x}"), words: w, agent: false });
            }
            options.push(Opt { source: "ask".into(), words: "ask you for it".into(), agent: true });
            options.push(Opt {
                source: "leave".into(),
                words: "leave it unset".into(),
                agent: true,
            });
        }
        let said = overrides
            .get(&need.id)
            .or_else(|| need.names.iter().find_map(|(n, _)| overrides.get(n)))
            .cloned()
            .or_else(|| said_for(&picks, &need.id, &need.names, need.slot.as_deref()).map(String::from));
        let valid = |s: &str| options.iter().any(|o| o.source == s);
        let (source, picked) = match said.filter(|s| valid(s)) {
            Some(s) => (s, true),
            None => {
                let d = if status == "ready" {
                    "keep".to_string()
                } else if !valid("ask") {
                    "leave".into()
                } else if valid("container") {
                    "container".into()
                } else if let Some(o) = options.iter().find(|o| o.source.starts_with("copy:") && profiles::safety(e, &p.id, &o.source[5..]) == safety) {
                    o.source.clone()
                } else if need.kind == Kind::Config {
                    "leave".into()
                } else {
                    "ask".into()
                };
                (d, false)
            }
        };
        let from = origin(status, &wheres);
        rows.push(Row { need, status, have, missing, where_: wheres.join(", "), options, source, picked, from });
    }
    let mapped = f.report.as_ref().map(|r| (r.at, r.by.clone()));
    Plan { project: p.id.clone(), project_name: p.name.clone(), env: env.to_string(), env_name, safety, rows, mapped }
}

impl Plan {
    /// Rows apply would act on.
    pub fn actions(&self) -> Vec<&Row> {
        self.rows.iter().filter(|r| r.actionable()).collect()
    }

    /// Whether an agent's apply needs the person: not a local environment, or a copy between environments.
    pub fn needs_person(&self) -> bool {
        let acts = self.actions();
        !acts.is_empty() && (self.safety != Safety::Local || acts.iter().any(|r| !r.opt().is_some_and(|o| o.agent)))
    }

    pub fn to_json(&self) -> Value {
        let needs: Vec<Value> = self
            .rows
            .iter()
            .map(|r| {
                json!({
                    "id": r.need.id, "kind": r.need.kind.as_str(), "what": r.need.kind.word(),
                    "names": r.need.names.iter().map(|(n, p)| json!({"name": n, "part": p.as_str()})).collect::<Vec<_>>(),
                    "service": r.need.service, "confidence": r.need.confidence, "evidence": r.need.evidence,
                    "label": r.need.label, "slot": r.need.slot, "usedIn": r.need.used_in, "hardcoded": r.need.hardcoded,
                    "status": r.status, "have": r.have, "missing": r.missing, "where": r.where_, "from": r.from,
                    "source": r.source, "proposal": r.opt().map(|o| o.words.clone()), "picked": r.picked,
                    "options": r.options.iter().map(|o| json!({"source": o.source, "words": o.words, "agent": o.agent})).collect::<Vec<_>>(),
                })
            })
            .collect();
        // Plain settings and hard-coded connections (nothing here can set them) don't count.
        let main = |r: &&Row| r.need.kind != Kind::Config && !r.need.names.is_empty();
        let ready = self.rows.iter().filter(main).filter(|r| r.status == "ready").count();
        let todo = self.rows.iter().filter(main).filter(|r| r.status != "ready").count();
        let settings = self.rows.iter().filter(|r| r.need.kind == Kind::Config && r.status != "ready").count();
        let summary = if todo == 0 {
            format!("Everything {} needs is set ({ready} ready).", self.env_name)
        } else {
            format!("{todo} of {} things {} needs {} nothing yet.", ready + todo, self.env_name, if todo == 1 { "has" } else { "have" })
        };
        json!({
            "project": self.project, "environment": self.env, "name": self.env_name, "safety": self.safety,
            "needs": needs, "ready": ready, "toSetUp": todo, "settingsMissing": settings, "summary": summary,
            "agentMayApply": !self.needs_person(),
            "mapped": self.mapped.as_ref().map(|(at, by)| json!({"at": at, "by": by})),
            "note": "Names only, never values. Pick a source per need with action set; apply does it (a shared or production environment, or a copy between environments, asks the person in the Forge window).",
        })
    }
}

// switch: what has nothing ---------------------------------------------------------------------------------------------

/// What the environment needs and has nothing for, in words ("DATABASE_URL has nothing in sandbox: connect a database
/// or set it"). Plain settings are left out (an app often has defaults for them).
pub fn unmapped(e: &Engine, p: &Project, env: &str) -> Vec<String> {
    let pl = plan(e, p, env, &BTreeMap::new());
    pl.rows
        .iter()
        .filter(|r| r.status != "ready" && r.need.kind != Kind::Config && r.source != "leave")
        .map(|r| {
            let verb = if r.missing.len() == 1 { "has" } else { "have" };
            let copy = r.options.iter().find(|o| o.source.starts_with("copy:")).map(|o| layers::env_name(e, p, &o.source[5..]));
            let fix = match (r.need.kind.is_store(), r.options.iter().any(|o| o.source == "container"), copy) {
                (true, true, _) => format!("connect Forge's own {} or set it", r.need.kind.word()),
                (true, false, Some(c)) => format!("connect a database, set it, or copy it from {c}"),
                (true, false, None) => "connect a database or set it".into(),
                (false, _, Some(c)) => format!("set it or copy it from {c}"),
                (false, _, None) => "set it".into(),
            };
            format!("{} {verb} nothing in {}: {fix}", names_list(&r.missing), pl.env_name)
        })
        .collect()
}

// set and apply -------------------------------------------------------------------------------------------------------

/// Need id or name -> source, from a request's `choices`.
pub fn choices_of(v: Option<&Value>) -> BTreeMap<String, String> {
    v.and_then(|x| x.as_object()).map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.trim().to_string()))).collect()).unwrap_or_default()
}

/// Saves picks for `env` (`choices`: need id or name -> source; checked against the plan) and what needs really are
/// (`kinds`: need id -> kind). Answers the plan after.
pub fn save(e: &Engine, p: &Project, env: &str, choices: Option<&Value>, kinds: Option<&Value>) -> R<Plan> {
    let mut all = saved(e, &p.id);
    if let Some(k) = kinds.and_then(|v| v.as_object()) {
        let f = facts(e, p);
        let ids: Vec<String> = needs_of(e, p, &f).into_iter().map(|n| n.id).collect();
        for (id, v) in k {
            if !ids.contains(id) {
                return Err(format!("{} has no need `{id}` (environment_map lists them)", p.name));
            }
            let kind = v.as_str().and_then(Kind::parse).ok_or_else(|| format!("`{v}` isn't a kind ({KINDS})"))?;
            if !id.starts_with("conn:") && id.starts_with("store:") != kind.is_store() {
                return Err(format!("{id} can only be {}", if id.starts_with("store:") { "a database, cache, search, storage, queue or mail server" } else { "a secret, a setting, a service, an API or other" }));
            }
            all["kinds"][id] = json!(kind.as_str());
        }
    }
    let said = choices_of(choices);
    if !said.is_empty() {
        let pl = plan(e, p, env, &BTreeMap::new());
        for (k, s) in &said {
            let row = pl.rows.iter().find(|r| r.need.id == *k || r.need.names.iter().any(|(n, _)| n == k)).ok_or_else(|| format!("{} has no need `{k}` (environment_map lists them)", p.name))?;
            if !row.options.iter().any(|o| o.source == *s) {
                let can: Vec<&str> = row.options.iter().map(|o| o.source.as_str()).collect();
                return Err(format!("`{s}` isn't a source for {} in {} (it can be: {})", row.need.id, pl.env_name, can.join(", ")));
            }
            all["choices"][env][&row.need.id] = json!(s);
        }
    }
    e.store.set_setting(&format!("envmap:{}", p.id), &all)?;
    e.bump();
    Ok(plan(e, p, env, &BTreeMap::new()))
}

/// Runs the plan for `env` (with `overrides` over the saved picks): connects Forge's containers, copies values from
/// another environment (the person's), asks the person for the rest. What each row did, in words; never values.
pub fn apply(e: &Engine, p: &Project, env: &str, overrides: &BTreeMap<String, String>) -> R<Value> {
    if crate::instances::get(e, &p.id).is_some() {
        return Err(format!("{} is a worktree instance: set up the project it was made from; the instance follows it.", p.name));
    }
    let pl = plan(e, p, env, overrides);
    let person = crate::authority::is_person();
    if !person && pl.needs_person() {
        return Err(format!("{} is {}: setting it up is the person's, in the Forge window (agents set up local environments only, and never copy values between environments).", pl.env_name, pl.safety.as_str()));
    }
    let services = e.store.services(Some(&p.id));
    let all_names: BTreeSet<String> = pl.rows.iter().flat_map(|r| r.need.names.iter().map(|x| x.0.clone())).collect();
    let mut done: Vec<Value> = vec![];
    let mut failed: Vec<Value> = vec![];
    let mut asked: Vec<String> = vec![];
    let edges = e.store.edges(Some(&p.id));
    for r in pl.actions() {
        let words = r.opt().map(|o| o.words.clone()).unwrap_or_default();
        let res: R<String> = (|| match r.source.as_str() {
            "container" => {
                let kind = r.need.kind.container().ok_or("no container for this")?;
                let svc = r.need.service.clone().or_else(|| services.first().map(|s| s.name.clone())).ok_or_else(|| format!("{} has no service to connect; add one first", p.name))?;
                let url = url_name_for(&r.need, &all_names);
                let derive: BTreeMap<String, String> = r.need.names.iter().filter(|(n, pt)| *n != url && derivable(n, *pt)).filter_map(|(n, pt)| pt.template().map(|t| (n.clone(), t.to_string()))).collect();
                let buckets: Vec<String> = r.need.names.iter().filter(|x| x.1 == Part::Bucket).map(|x| format!("${}", x.0)).collect();
                let old = edges.iter().find(|x| x.env_name == url && services.iter().any(|s| s.id == x.service_id && s.name == svc));
                // A connection that had no environments wrote `dev` only: it keeps dev.
                let mut envs: Vec<String> = old.map(|x| crate::engine::vault_envs(&x.envs)).unwrap_or_default();
                if !envs.contains(&env.to_string()) {
                    envs.push(env.to_string());
                }
                let mut o = ConnectOpts { envs: Some(envs), derive: (!derive.is_empty()).then_some(derive), ..Default::default() };
                if kind == "s3" && !buckets.is_empty() {
                    o.buckets = Some(buckets);
                }
                e.connect_with(&p.id, &svc, &format!("shared:{kind}"), Some(&url), &o)?;
                // Parts a URL can't make: the person sets them.
                let rest: Vec<String> = r.need.names.iter().filter(|(n, pt)| *n != url && !derivable(n, *pt) && r.missing.contains(n)).map(|x| x.0.clone()).collect();
                for n in &rest {
                    e.ask_secret(&p.id, n, Some(&format!("for {}: {}", pl.env_name, r.need.kind.word())));
                    asked.push(n.clone());
                }
                Ok(words.clone())
            }
            s if s.starts_with("copy:") => {
                let from = &s[5..];
                let ls: Vec<Layer> = layers::project_layers(e, p).into_iter().filter(|l| !matches!(l, Layer::Group(_))).collect();
                let rows = layers::copy_plan(e, &ls, from, env)?;
                let keys: Vec<String> = rows.iter().filter(|x| r.missing.contains(&x.name)).map(|x| x.key()).collect();
                layers::copy_apply(e, rows, from, env, false, Some(&keys), person)?;
                Ok(words.clone())
            }
            "ask" => {
                for n in &r.missing {
                    e.ask_secret(&p.id, n, Some(&format!("for {}: {}", pl.env_name, r.need.kind.word())));
                    asked.push(n.clone());
                }
                Ok(words.clone())
            }
            s if s.starts_with("link:") => {
                let (to_p, to_s) = s[5..].split_once('/').ok_or("not a service")?;
                let from = r.need.service.clone().or_else(|| services.first().map(|s| s.name.clone())).ok_or_else(|| format!("{} has no service to link from; add one first", p.name))?;
                let name = r.need.link_name().ok_or("it has no name to link")?;
                // Only in this environment: an existing link of the same name to the same service gains it.
                let from_id = services.iter().find(|s| s.name == from).map(|s| s.id.clone()).unwrap_or_default();
                let to_id = e.project(to_p).ok().and_then(|tp| e.store.services(Some(&tp.id)).into_iter().find(|s| s.name == to_s)).map(|s| s.id);
                let mut envs = vec![env.to_string()];
                if let Some(old) = e.store.links().into_iter().find(|l| l.from_service_id == from_id && l.env_name == name) {
                    if old.envs.is_empty() || Some(&old.to_service_id) != to_id.as_ref() {
                        let to = e.store.services(None).into_iter().find(|s| s.id == old.to_service_id).map(|s| s.name).unwrap_or(old.to_service_id.clone());
                        let wh = if old.envs.is_empty() { "every environment".to_string() } else { old.envs.join(", ") };
                        return Err(format!("{name} of {from} is already linked to {to} in {wh}: change that link first"));
                    }
                    envs = old.envs.clone();
                    envs.push(env.to_string());
                }
                e.link_in(&p.id, &from, to_p, to_s, Some(name), "", envs)?;
                Ok(words.clone())
            }
            x => Err(format!("`{x}` isn't something Forge can do")),
        })();
        let names: Vec<&String> = r.need.names.iter().map(|x| &x.0).collect();
        match res {
            Ok(did) => done.push(json!({"id": r.need.id, "names": names, "did": did})),
            Err(m) => failed.push(json!({"id": r.need.id, "names": names, "error": m})),
        }
    }
    if !done.is_empty() {
        layers::event(e, &Layer::Project(p.id.clone()), "env.mapped", &format!("{}: {} set up ({} done{})", p.name, pl.env_name, done.len(), if failed.is_empty() { String::new() } else { format!(", {} failed", failed.len()) }));
    }
    e.bump();
    let after = plan(e, p, env, &BTreeMap::new()).to_json();
    let note = if asked.is_empty() {
        "Restart the project there to pick these up.".to_string()
    } else {
        format!("The person types {} in the Forge window (Keys and settings); nobody else sees them. Restart the project there once they are in.", names_list(&asked))
    };
    Ok(json!({"environment": env, "done": done, "failed": failed, "asked": asked, "note": note, "summary": after["summary"], "toSetUp": after["toSetUp"]}))
}

// the agent's gate ----------------------------------------------------------------------------------------------------

/// `environment_map` for an agent: reading and saving picks are free; applying is free in a local environment with no
/// copy between environments, else the person answers a card listing each need and its source.
pub fn gate(e: &Engine, a: &Value) -> ToolGate {
    let s = |k: &str| a.get(k).and_then(|v| v.as_str()).filter(|x| !x.is_empty());
    if s("action") != Some("apply") {
        return ToolGate::Free;
    }
    let Some(p) = s("projectId").and_then(|x| e.project(x).ok()) else { return ToolGate::Free };
    let Some(env) = s("environment").and_then(|x| layers::find_env(e, &p, x)) else { return ToolGate::Free };
    let pl = plan(e, &p, &env, &choices_of(a.get("choices")));
    if !pl.needs_person() {
        return ToolGate::Free;
    }
    let mut sp = crate::approvals::Spec::new("envmap", &format!("set up {} of {}", pl.env_name, pl.project_name));
    sp.project = Some(p.id.clone());
    sp.target = env.clone();
    sp.here_only = pl.safety == Safety::Production;
    sp.lines.push(format!("{} · {} is {}", pl.project_name, pl.env_name, pl.safety.as_str()));
    for r in pl.actions() {
        let names: Vec<String> = r.need.names.iter().map(|x| x.0.clone()).collect();
        sp.lines.push(format!("{}: {}", names_list(&names), r.opt().map(|o| o.words.as_str()).unwrap_or("")));
    }
    ToolGate::Ask(Box::new(sp))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::engine::t1a_support::{Fake, done, setup};

    fn r(n: &str) -> (Kind, bool, Part, String) {
        let x = read_name(n);
        (x.kind, x.generic, x.part, x.group)
    }

    #[test]
    fn origin_says_where_a_value_comes_from() {
        let w = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(origin("missing", &[]), "none");
        assert_eq!(origin("ready", &w(&["Forge's own Postgres"])), "forge");
        assert_eq!(origin("partly", &w(&["made from DATABASE_URL", "set here"])), "forge");
        assert_eq!(origin("ready", &w(&["set here"])), "external");
        assert_eq!(origin("ready", &w(&["from Sandbox"])), "external");
    }

    #[test]
    fn classification_table() {
        use Kind::{Aws, Clickhouse, Config, Kafka, Mail, Meilisearch, Memcached, Mongo, Mysql, Nats, Postgres, Rabbitmq, Redis, S3, Search};
        use Part::*;
        let table: &[(&str, Kind, bool, Part, &str)] = &[
            ("DATABASE_URL", Postgres, true, Url, "DB"),
            ("DB_HOST", Postgres, true, Host, "DB"),
            ("DB_PORT", Postgres, true, Port, "DB"),
            ("DB_USER", Postgres, true, User, "DB"),
            ("DB_PASSWORD", Postgres, true, Password, "DB"),
            ("DB_NAME", Postgres, true, Database, "DB"),
            ("POSTGRES_DB_HOST", Postgres, false, Host, "POSTGRES"),
            ("POSTGRES_DB", Postgres, false, Database, "POSTGRES"),
            ("POSTGRES_URL", Postgres, false, Url, "POSTGRES"),
            ("PGHOST", Postgres, false, Host, "PG"),
            ("READER_DB_HOST", Postgres, true, Host, "READER_DB"),
            ("MYSQL_HOST", Mysql, false, Host, "MYSQL"),
            ("MONGODB_URI", Mongo, false, Url, "MONGODB"),
            ("MONGO_DB_NAME", Mongo, false, Database, "MONGO"),
            ("REDIS_URL", Redis, false, Url, "REDIS"),
            ("REDIS_HOST", Redis, false, Host, "REDIS"),
            ("REDIS_DB", Redis, false, Other, "REDIS"),
            ("REDIS", Redis, false, Url, "REDIS"),
            ("CACHE_URL", Redis, false, Url, "CACHE"),
            ("OPENSEARCH_URL", Search, false, Url, "OPENSEARCH"),
            ("ELASTICSEARCH_NODE", Search, false, Url, "ELASTICSEARCH"),
            ("ES_HOST", Search, false, Host, "ES"),
            ("S3_BUCKET", S3, false, Bucket, "S3"),
            ("AWS_S3_BUCKET_NAME", S3, false, Bucket, "S3"),
            ("S3_ENDPOINT", S3, false, Url, "S3"),
            ("AWS_ACCESS_KEY_ID", Aws, false, KeyId, "AWS"),
            ("AWS_SECRET_ACCESS_KEY", Aws, false, Secret, "AWS"),
            ("AWS_REGION", Aws, false, Region, "AWS"),
            ("STRIPE_SECRET_KEY", Kind::Secret, false, Other, "STRIPE_SECRET_KEY"),
            ("OPENAI_API_KEY", Kind::Secret, false, Other, "OPENAI_API_KEY"),
            ("JWT_SECRET", Kind::Secret, false, Other, "JWT_SECRET"),
            ("SENTRY_DSN", Kind::Secret, false, Other, "SENTRY_DSN"),
            ("SMTP_PASSWORD", Mail, false, Password, "SMTP"),
            ("SMTP_HOST", Mail, false, Host, "SMTP"),
            ("MAIL_HOST", Mail, false, Host, "MAIL"),
            ("MAIL_PORT", Mail, false, Port, "MAIL"),
            ("MAIL_FROM", Config, false, Other, "MAIL_FROM"),
            ("MAIL_FROM_ADDRESS", Config, false, Other, "MAIL_FROM_ADDRESS"),
            ("MAIL_FROM_NAME", Config, false, Other, "MAIL_FROM_NAME"),
            ("MAIL", Config, false, Other, "MAIL"),
            ("KAFKA_BROKERS", Kafka, false, Address, "KAFKA"),
            ("KAFKA_BOOTSTRAP_SERVERS", Kafka, false, Address, "KAFKA"),
            ("KAFKA_BROKER", Kafka, false, Address, "KAFKA"),
            ("AMQP_URL", Rabbitmq, false, Url, "AMQP"),
            ("RABBITMQ_HOST", Rabbitmq, false, Host, "RABBITMQ"),
            ("RABBIT_PASSWORD", Rabbitmq, false, Password, "RABBIT"),
            ("NATS_URL", Nats, false, Url, "NATS"),
            ("MEILI_HOST", Meilisearch, false, Host, "MEILI"),
            ("MEILISEARCH_URL", Meilisearch, false, Url, "MEILISEARCH"),
            ("MEILI_MASTER_KEY", Kind::Secret, false, Other, "MEILI_MASTER_KEY"),
            ("CLICKHOUSE_URL", Clickhouse, false, Url, "CLICKHOUSE"),
            ("CLICKHOUSE_DB", Clickhouse, false, Database, "CLICKHOUSE"),
            ("MEMCACHED_HOST", Memcached, false, Host, "MEMCACHED"),
            ("CELERY_BROKER_URL", Config, false, Other, "CELERY_BROKER_URL"),
            ("PORT", Config, false, Other, "PORT"),
            ("NODE_ENV", Config, false, Other, "NODE_ENV"),
            ("API_URL", Config, false, Other, "API_URL"),
            ("DB_POOL_SIZE", Config, false, Other, "DB_POOL_SIZE"),
            ("TOKEN_TTL", Config, false, Other, "TOKEN_TTL"),
        ];
        for (n, k, g, p, grp) in table {
            assert_eq!(r(n), (*k, *g, *p, grp.to_string()), "{n}");
        }
        assert_eq!(Kind::parse("opensearch"), Some(Kind::Search));
        assert_eq!(Kind::Redis.container(), Some("valkey"));
        assert_eq!((Kind::Mail.container(), Kind::Kafka.container(), Kind::Sqlite.container()), (Some("mailpit"), Some("kafka"), None));
        assert!(Kind::Sqlite.is_store() && Kind::Memcached.is_store() && Kind::Clickhouse.is_store());
        assert!(!Kind::Service.is_store() && !Kind::Api.is_store() && !Kind::Aws.is_store() && !Kind::Other.is_store());
        assert_eq!(Kind::from_container("mailpit"), Some(Kind::Mail));
        for k in KINDS.split(", ") {
            assert_eq!(Kind::parse(k).map(|x| x.as_str()), Some(k), "{k}");
        }
        assert_eq!(Part::parse("key id"), Some(Part::KeyId));
        assert_eq!(Part::parse("brokers"), Some(Part::Address));
        assert_eq!(Part::Address.template(), Some("{host}:{port}"));
    }

    #[cfg(unix)]
    const CANARY: &str = "CanaryResMap7Qz9";

    /// storefront with DB_* split parts and REDIS_URL in dev, a key set in sandbox only, a Postgres dependency.
    #[cfg(unix)]
    fn storefront(tag: &str) -> (Engine, std::sync::Arc<Fake>, std::path::PathBuf) {
        let (e, f, tmp) = setup(tag);
        let p = e.project("storefront").unwrap();
        std::fs::write(Path::new(&p.path).join("package.json"), r#"{"dependencies":{"pg":"8","express":"4"}}"#).unwrap();
        std::fs::write(Path::new(&p.path).join(".env.example"), "DB_HOST=\nDB_PORT=\nDB_USER=\nDB_PASSWORD=\nDB_NAME=\nREDIS_URL=\nSTRIPE_SECRET_KEY=\nLOG_LEVEL=\n").unwrap();
        for n in ["DB_HOST", "DB_PORT", "DB_USER", "DB_PASSWORD", "DB_NAME", "REDIS_URL", "LOG_LEVEL"] {
            e.vault.set("project:storefront", "sandbox", n, CANARY).unwrap();
        }
        e.vault.set("project:storefront", "sandbox", "STRIPE_SECRET_KEY", CANARY).unwrap();
        (e, f, tmp)
    }

    #[cfg(unix)]
    fn row<'a>(v: &'a Value, id: &str) -> &'a Value {
        v["needs"].as_array().unwrap().iter().find(|x| x["id"] == id).unwrap_or_else(|| panic!("no {id} in {v}"))
    }

    #[cfg(unix)]
    #[test]
    fn plan_per_safety() {
        let (e, _f, tmp) = storefront("resmap-plan");
        let p = e.project("storefront").unwrap();
        // local: Forge's own containers, the split parts made from one URL; the key: ask (only shared ones have it).
        let v = plan(&e, &p, "local", &BTreeMap::new()).to_json();
        let db = row(&v, "store:DB");
        assert_eq!((db["kind"].as_str(), db["status"].as_str(), db["source"].as_str()), (Some("postgres"), Some("missing"), Some("container")), "{db}");
        assert_eq!(db["from"], "none", "{db}");
        assert_eq!(db["confidence"], "medium", "{db}");
        assert!(db["evidence"].to_string().contains("dependencies use pg"), "{db}");
        assert!(db["proposal"].as_str().unwrap().contains("DATABASE_URL"), "{db}");
        assert_eq!(row(&v, "store:REDIS")["source"], "container");
        let key = row(&v, "key:STRIPE_SECRET_KEY");
        assert_eq!(key["source"], "ask", "{key}");
        assert!(key["options"].to_string().contains("copy:sandbox"), "a copy from a shared one is offered, not proposed");
        assert_eq!(row(&v, "setting:LOG_LEVEL")["source"], "leave");
        assert_eq!(v["agentMayApply"], true);
        // sandbox (shared): all there but none from Forge.
        let v = plan(&e, &p, "sandbox", &BTreeMap::new()).to_json();
        let db = row(&v, "store:DB");
        assert_eq!((db["status"].as_str(), db["where"].as_str()), (Some("ready"), Some("set here")), "{db}");
        assert_eq!(db["from"], "external", "{db}");
        assert_eq!(row(&v, "key:STRIPE_SECRET_KEY")["from"], "external");
        // test made shared: no container offered there; the other shared one's values are.
        profiles::pin_safety(&e, "storefront", "test", Safety::Shared).unwrap();
        let v = plan(&e, &p, "test", &BTreeMap::new()).to_json();
        let db = row(&v, "store:DB");
        assert!(!db["options"].to_string().contains("\"container\""), "{db}");
        assert_eq!(db["source"], "copy:sandbox", "same care: the other shared one's value");
        assert_eq!(row(&v, "key:STRIPE_SECRET_KEY")["source"], "copy:sandbox");
        assert_eq!(v["agentMayApply"], false);
        let words = unmapped(&e, &p, "test");
        assert!(words.iter().any(|w| w.starts_with("DB_HOST, DB_NAME and 3 more have nothing in test: ")), "{words:?}");
        let words = unmapped(&e, &p, "local");
        assert!(words.iter().any(|w| w == "REDIS_URL has nothing in local: connect Forge's own Redis or set it"), "{words:?}");
        assert!(!words.iter().any(|w| w.contains("LOG_LEVEL")), "settings are left out");
        // A switch (here only picking the next start's environment: nothing runs) says the same.
        let v = e.select_env("storefront", "local", Default::default()).unwrap().unwrap();
        assert!(v["unmapped"].to_string().contains("REDIS_URL has nothing in local"), "{v}");
        assert!(!v.to_string().contains(CANARY));
        // Picks: saved per environment, checked against the plan.
        assert!(save(&e, &p, "local", Some(&json!({"STRIPE_SECRET_KEY": "container"})), None).is_err());
        let pl = save(&e, &p, "local", Some(&json!({"DB_HOST": "ask"})), Some(&json!({"store:DB": "mysql"}))).unwrap().to_json();
        let db = row(&pl, "store:DB");
        assert_eq!((db["source"].as_str(), db["kind"].as_str(), db["picked"].as_bool()), (Some("ask"), Some("mysql"), Some(true)));
        assert!(save(&e, &p, "local", None, Some(&json!({"key:STRIPE_SECRET_KEY": "postgres"}))).is_err());
        for x in [plan(&e, &p, "local", &BTreeMap::new()).to_json(), plan(&e, &p, "sandbox", &BTreeMap::new()).to_json()] {
            assert!(!x.to_string().contains(CANARY));
        }
        done(e, tmp);
    }

    #[cfg(unix)]
    #[test]
    fn apply_as_agent_local_and_shared() {
        let (e, f, tmp) = storefront("resmap-apply");
        let p = e.project("storefront").unwrap();
        // As an agent, local: containers connected, the key asked for; nothing about values comes back.
        let r = crate::mcp::call(&e, "environment_map", &json!({"projectId": "storefront", "environment": "local", "action": "apply"})).unwrap();
        assert!(!r.to_string().contains(CANARY) && !r.to_string().contains("fakepw"), "{r}");
        assert_eq!(r["failed"], json!([]), "{r}");
        assert_eq!(r["done"].as_array().unwrap().len(), 3, "{r}");
        assert!(f.calls.lock().unwrap().iter().any(|c| c.starts_with("provision postgres")));
        let edges = e.store.edges(Some("storefront"));
        let db = edges.iter().find(|x| x.env_name == "DATABASE_URL").unwrap();
        assert_eq!(db.envs, vec!["local".to_string()], "only where it was set up");
        assert_eq!(db.derive.get("DB_PORT").map(String::as_str), Some("{port}"));
        assert!(e.pending_secrets().iter().any(|x| x["name"] == "STRIPE_SECRET_KEY"));
        let v = plan(&e, &p, "local", &BTreeMap::new()).to_json();
        assert_eq!(row(&v, "store:DB")["status"], "ready", "{v}");
        assert!(row(&v, "store:DB")["where"].as_str().unwrap().contains("Forge's own Postgres"), "{v}");
        assert_eq!(row(&v, "store:DB")["from"], "forge", "{v}");
        assert_eq!(row(&v, "store:REDIS")["from"], "forge", "{v}");
        assert_eq!(row(&v, "store:REDIS")["status"], "ready");
        // A copy, even in a local environment, is the person's: it asks.
        let g = gate(&e, &json!({"projectId": "storefront", "environment": "local", "action": "apply", "choices": {"STRIPE_SECRET_KEY": "copy:sandbox"}}));
        assert!(matches!(g, ToolGate::Ask(_)));
        assert!(matches!(gate(&e, &json!({"projectId": "storefront", "environment": "sandbox"})), ToolGate::Free), "reads are free");
        // sandbox is shared: the agent's apply asks the person (nobody at the window: pending at once).
        e.vault.remove("project:storefront", "sandbox", "STRIPE_SECRET_KEY").unwrap();
        let r = crate::mcp::call(&e, "environment_map", &json!({"projectId": "storefront", "environment": "sandbox", "action": "apply"})).unwrap();
        assert_eq!(r["pending"], true, "{r}");
        let id = r["approvalId"].as_str().unwrap().to_string();
        let card = crate::approvals::get(&e, &id).unwrap();
        assert!(card.to_string().contains("STRIPE_SECRET_KEY"), "{card}");
        assert!(!card.to_string().contains(CANARY));
        // Called around the gate, the engine itself refuses an agent.
        assert!(apply(&e, &p, "sandbox", &BTreeMap::new()).unwrap_err().contains("the person's"));
        // The person's apply in sandbox: the key is asked for (no other shared environment holds it).
        let r = crate::api::as_window(|| apply(&e, &p, "sandbox", &BTreeMap::new())).unwrap();
        assert!(!r.to_string().contains(CANARY), "{r}");
        done(e, tmp);
    }

    /// storefront' map: the database exactly as Forge read it, Redis with a name more, a hard-coded search, another service.
    #[cfg(unix)]
    fn storefront_report() -> Value {
        json!({"projectId": "storefront", "summary": "An API with a database, a cache, search and the payments service.", "connections": [
            {"id": "main-db", "label": "Main database", "kind": "postgres", "names": ["DB_HOST", "DB_PORT", "DB_USER", "DB_PASSWORD", "DB_NAME"], "services": ["api"], "usedIn": ["src/db.ts:12"]},
            {"id": "cache", "label": "Session cache", "kind": "valkey", "names": [{"name": "REDIS_URL", "part": "url"}, {"name": "CACHE_TTL", "part": "other"}], "services": ["worker", "nope"]},
            {"id": "search", "label": "Product search", "kind": "opensearch", "hardcoded": ["src/search.ts:8 localhost:9200"], "usedIn": ["src/search.ts:8"]},
            {"id": "payments", "label": "Payments service", "kind": "http", "names": [{"name": "PAYMENTS_URL", "part": "url"}], "services": ["api"], "usedIn": ["src/pay.ts:3"]},
            {"id": "stripe", "label": "Stripe", "kind": "third-party", "names": ["STRIPE_SECRET_KEY", "STRIPE_WEBHOOK_SECRET"]},
            {"id": "reader", "label": "Reporting reads", "kind": "postgres", "names": ["DB_HOST"]},
            {"id": "ghost", "label": "Nothing to set", "kind": "other"},
        ]})
    }

    #[cfg(unix)]
    #[test]
    fn a_report_overlays_the_names() {
        use crate::ext::setup::agent;
        let (e, _f, tmp) = storefront("resmap-overlay");
        let p = e.project("storefront").unwrap();
        // Never mapped: the route says so; the plan has no map.
        let seg = ["api", "projects", "storefront", "connections"];
        let v = crate::ext::envplus::route(&e, &tiny_http::Method::Get, &seg, &BTreeMap::new(), &json!({})).unwrap().unwrap();
        assert_eq!((v["at"].is_null(), v["connections"].as_array().map(|a| a.len())), (true, Some(0)), "{v}");
        assert!(plan(&e, &p, "local", &BTreeMap::new()).to_json()["mapped"].is_null());
        // Saved picks: the database's and the cache's ids stay; the key's moves to conn:stripe and still counts.
        save(&e, &p, "local", Some(&json!({"store:DB": "ask", "store:REDIS": "ask", "key:STRIPE_SECRET_KEY": "leave"})), None).unwrap();
        // The person asked Copy to map it: the job waits for the report.
        let t = agent::map_target(&e, "storefront").unwrap();
        agent::launch_custom(&e, Some(agent::Agent::Copy), vec![t], Some(tmp.join("storefront")), "x", false).unwrap();
        assert_eq!(agent::check(&e, "map:storefront", None)["installed"], false);
        // A value anywhere: refused, and not stored.
        let mut bad = storefront_report();
        bad["connections"][0]["note"] = json!(format!("password is {CANARY}"));
        let err = crate::mcp::call(&e, "report_connections", &bad).unwrap_err();
        assert!(err.contains("connections[0].note") && !err.contains(CANARY), "{err}");
        assert!(super::super::connmap::load(&e, "storefront").is_none());
        let r = crate::mcp::call(&e, "report_connections", &storefront_report()).unwrap();
        assert_eq!(r["stored"], 7, "{r}");
        assert!(r["next"].as_str().unwrap().contains("environment_map") && r["needs"].is_string(), "{r}");
        assert!(!r.to_string().contains(CANARY));
        // The job is done.
        let j = agent::job("map:storefront").unwrap();
        assert_eq!((j.state.as_str(), j.message.as_deref()), ("done", Some("storefront's connections are labelled")));
        assert!(e.store.events(Some("storefront"), 50).iter().any(|x| x.kind == "setup.mapped"));
        assert_eq!(agent::check(&e, "map:storefront", None)["installed"], true);

        let v = plan(&e, &p, "local", &BTreeMap::new()).to_json();
        assert_eq!(v["mapped"]["by"], "agent", "{v}");
        let ids: Vec<&str> = v["needs"].as_array().unwrap().iter().filter_map(|x| x["id"].as_str()).collect();
        // Exactly the heuristic need's names: its id, its pick, the label and the old evidence.
        let db = row(&v, "store:DB");
        assert_eq!((db["label"].as_str(), db["slot"].as_str(), db["confidence"].as_str()), (Some("Main database"), Some("main-db"), Some("high")), "{db}");
        assert_eq!((db["source"].as_str(), db["picked"].as_bool()), (Some("ask"), Some(true)), "{db}");
        assert_eq!(db["service"], "api");
        assert_eq!(db["usedIn"], json!(["src/db.ts:12"]));
        let ev = db["evidence"].to_string();
        assert!(ev.contains("the agent found it: Main database; used in src/db.ts:12") && ev.contains("dependencies use pg"), "{db}");
        // A connection whose names an earlier one took: no row of its own, its label in that one's evidence.
        assert!(ev.contains("the agent also lists it as: Reporting reads"), "{db}");
        assert!(!ids.contains(&"conn:reader"), "{ids:?}");
        // No names and nothing hard-coded: no row.
        assert!(!ids.contains(&"conn:ghost"), "{ids:?}");
        // Half or more of a store need's names: its id (and pick) stay; a new name is missing.
        let cache = row(&v, "store:REDIS");
        assert_eq!((cache["slot"].as_str(), cache["kind"].as_str(), cache["service"].as_str()), (Some("cache"), Some("redis"), Some("worker")), "{cache}");
        assert_eq!((cache["source"].as_str(), cache["picked"].as_bool()), (Some("ask"), Some(true)), "{cache}");
        assert_eq!(cache["missing"], json!(["REDIS_URL", "CACHE_TTL"]), "{cache}");
        // Other names: conn:<id>; a pick saved under the key's old id still counts.
        let st = row(&v, "conn:stripe");
        assert_eq!((st["kind"].as_str(), st["source"].as_str(), st["picked"].as_bool()), (Some("api"), Some("leave"), Some(true)), "{st}");
        assert!(!ids.contains(&"key:STRIPE_SECRET_KEY"), "{ids:?}");
        // Hard-coded: shows, with only `leave`, and doesn't count as something to set up.
        let se = row(&v, "conn:search");
        assert_eq!((se["status"].as_str(), se["source"].as_str(), se["names"].as_array().map(|a| a.len())), (Some("missing"), Some("leave"), Some(0)), "{se}");
        assert_eq!(se["options"].as_array().unwrap().len(), 1, "{se}");
        assert!(se["options"][0]["words"].as_str().unwrap().starts_with("hard-coded in the code"));
        assert_eq!(se["hardcoded"], json!(["src/search.ts:8 localhost:9200"]));
        assert!(!unmapped(&e, &p, "local").iter().any(|w| w.contains("search")));
        let counted = v["needs"].as_array().unwrap().iter().filter(|x| x["kind"] != "config" && x["status"] != "ready" && !x["names"].as_array().unwrap().is_empty()).count();
        assert_eq!(v["toSetUp"], counted, "{v}");
        // The person corrects a conn: need's kind and picks a source for it.
        save(&e, &p, "local", Some(&json!({"conn:payments": "leave"})), Some(&json!({"conn:payments": "api"}))).unwrap();
        assert_eq!(row(&plan(&e, &p, "local", &BTreeMap::new()).to_json(), "conn:payments")["kind"], "api");
        // Its name turns up as a plain setting: the need now takes the setting's id; the kind and pick saved under
        // conn:payments still count.
        e.vault.set("project:storefront", "sandbox", "PAYMENTS_URL", CANARY).unwrap();
        let v = plan(&e, &p, "local", &BTreeMap::new()).to_json();
        let pay = row(&v, "setting:PAYMENTS_URL");
        assert_eq!((pay["slot"].as_str(), pay["kind"].as_str(), pay["source"].as_str(), pay["picked"].as_bool()), (Some("payments"), Some("api"), Some("leave"), Some(true)), "{pay}");
        // The GET route: the map with each kind's words.
        let m = crate::ext::envplus::route(&e, &tiny_http::Method::Get, &seg, &BTreeMap::new(), &json!({})).unwrap().unwrap();
        assert_eq!((m["connections"][1]["kind"].as_str(), m["connections"][1]["what"].as_str()), (Some("redis"), Some("Redis")), "{m}");
        assert_eq!(m["connections"][1]["services"], json!(["worker"]), "unknown services dropped: {m}");
        for x in [&v, &m] {
            assert!(!x.to_string().contains(CANARY));
        }
        done(e, tmp);
    }

    #[cfg(unix)]
    #[test]
    fn a_partial_overlap_keeps_the_store_id() {
        let (e, _f, tmp) = storefront("resmap-partial");
        let p = e.project("storefront").unwrap();
        save(&e, &p, "local", Some(&json!({"store:DB": "ask"})), None).unwrap();
        let rep = json!({"projectId": "storefront", "connections": [{"id": "db", "label": "Main database", "kind": "postgres", "names": ["DB_HOST", "DB_PORT", "DB_USER"]}]});
        crate::mcp::call(&e, "report_connections", &rep).unwrap();
        let v = plan(&e, &p, "local", &BTreeMap::new()).to_json();
        let db = row(&v, "store:DB");
        assert_eq!((db["slot"].as_str(), db["source"].as_str()), (Some("db"), Some("ask")), "{db}");
        // The names it left: the same store under another id, its pick read through the old one.
        let rest = row(&v, "store:DB-more");
        assert_eq!(rest["names"].as_array().unwrap().len(), 2, "{rest}");
        assert_eq!((rest["source"].as_str(), rest["picked"].as_bool()), (Some("ask"), Some(true)), "{rest}");
        // Under half: conn:<id>.
        let rep = json!({"projectId": "storefront", "connections": [{"id": "db", "label": "Main database", "kind": "postgres", "names": ["DB_HOST", "READER_URL", "ANALYTICS_URL"]}]});
        crate::mcp::call(&e, "report_connections", &rep).unwrap();
        let v = plan(&e, &p, "local", &BTreeMap::new()).to_json();
        assert_eq!(row(&v, "conn:db")["slot"], "db");
        assert!(row(&v, "store:DB")["slot"].is_null());
        done(e, tmp);
    }

    #[test]
    fn what_a_link_may_fill() {
        let n = |kind, names: &[(&str, Part)]| Need::new("x".into(), kind, names.iter().map(|(a, b)| (a.to_string(), *b)).collect(), None, "high", vec![]);
        assert!(n(Kind::Config, &[("API_URL", Part::Other)]).linkable());
        assert!(n(Kind::Config, &[("BILLING_ENDPOINT", Part::Other)]).linkable());
        assert!(!n(Kind::Config, &[("SEARCH_HOST", Part::Other)]).linkable(), "a host-only name never gets a URL");
        assert!(n(Kind::Service, &[("PAY_URL", Part::Url), ("PAY_TOKEN", Part::Token)]).linkable());
        assert!(!n(Kind::Service, &[("PAY_HOST", Part::Host), ("PAY_PORT", Part::Port)]).linkable());
        assert_eq!(legacy_ids("conn:x", &[("DB_HOST".into(), Part::Host)], Some("x")), vec!["store:DB", "key:DB_HOST", "setting:DB_HOST"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_service_links_in_local_environments_only() {
        let (e, _f, tmp) = storefront("resmap-link");
        let p = e.project("storefront").unwrap();
        crate::authority::with_caller(crate::authority::Caller::Window, || e.add_service("storefront", "billing", "sleep 30", ".", Some(4100))).unwrap();
        crate::mcp::call(&e, "report_connections", &storefront_report()).unwrap();
        // A link of the same name from another service (worker) doesn't fill the api's need.
        crate::mcp::call(&e, "link_services", &json!({"fromProjectId": "storefront", "fromService": "worker", "toProjectId": "storefront", "toService": "billing", "envName": "PAYMENTS_URL", "envs": ["test"]})).unwrap();
        assert_eq!(e.store.links()[0].envs, vec!["test".to_string()]);
        let v = plan(&e, &p, "local", &BTreeMap::new()).to_json();
        let pay = row(&v, "conn:payments");
        assert_eq!((pay["kind"].as_str(), pay["what"].as_str(), pay["status"].as_str()), (Some("service"), Some("Another service"), Some("missing")), "{pay}");
        let link = pay["options"].as_array().unwrap().iter().find(|o| o["source"] == "link:storefront/billing").unwrap_or_else(|| panic!("{pay}"));
        assert_eq!(link["words"], "storefront · billing on this computer (port 4100)");
        assert!(!pay["options"].to_string().contains("link:storefront/api"), "not its own service: {pay}");
        let sb = plan(&e, &p, "sandbox", &BTreeMap::new()).to_json();
        assert!(!row(&sb, "conn:payments")["options"].to_string().contains("link:"), "local only");
        // An agent applies it in local: the link is made for local only and the row is ready, from Forge.
        let r = crate::mcp::call(&e, "environment_map", &json!({"projectId": "storefront", "environment": "local", "action": "apply", "choices": {"conn:payments": "link:storefront/billing", "store:DB": "leave", "store:REDIS": "leave", "conn:stripe": "leave"}})).unwrap();
        assert_eq!(r["failed"], json!([]), "{r}");
        let api = e.store.services(Some("storefront")).into_iter().find(|s| s.name == "api").unwrap();
        let l = e.store.links().into_iter().find(|l| l.from_service_id == api.id && l.env_name == "PAYMENTS_URL").unwrap();
        assert_eq!(l.envs, vec!["local".to_string()]);
        let v = plan(&e, &p, "local", &BTreeMap::new()).to_json();
        let pay = row(&v, "conn:payments");
        assert_eq!((pay["status"].as_str(), pay["where"].as_str(), pay["from"].as_str()), (Some("ready"), Some("Forge links it to storefront · billing"), Some("forge")), "{pay}");
        // Nowhere else: shared environments keep their own value, and the app there gets no localhost URL.
        assert_eq!(row(&plan(&e, &p, "sandbox", &BTreeMap::new()).to_json(), "conn:payments")["status"], "missing");
        assert_eq!(e.env_for(&p, &api, "local").unwrap().get("PAYMENTS_URL").map(String::as_str), Some("http://localhost:4100"));
        assert!(!e.env_for(&p, &api, "sandbox").unwrap().contains_key("PAYMENTS_URL"));
        // A set URL never gets a link offered over it (partly set: only the token is missing).
        e.vault.set("project:storefront", "test", "REFUND_URL", CANARY).unwrap();
        let rep = json!({"projectId": "storefront", "connections": [{"id": "refunds", "label": "Refunds", "kind": "service", "names": [{"name": "REFUND_URL", "part": "url"}, {"name": "REFUND_TOKEN", "part": "token"}], "services": ["api"]}]});
        crate::mcp::call(&e, "report_connections", &rep).unwrap();
        profiles::pin_safety(&e, "storefront", "test", Safety::Local).unwrap();
        let rf = row(&plan(&e, &p, "test", &BTreeMap::new()).to_json(), "conn:refunds").clone();
        assert_eq!(rf["status"], "partly", "{rf}");
        assert!(!rf["options"].to_string().contains("link:"), "{rf}");
        done(e, tmp);
    }
}
