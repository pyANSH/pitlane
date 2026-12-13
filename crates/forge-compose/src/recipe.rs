//! Built-in recipes: what image runs, on which port, where its data lives, how Forge knows it is up, and what
//! connection values it gives. Rendered into a Compose service block by [`service_block`].

use crate::{Error, Keep, ResourceSpec};
use std::collections::BTreeMap;

/// One built-in recipe. `{password}`, `{user}`, `{database}` and `{host_port}` in `env` and `command` are filled in
/// when the block is written; `{password}` and `{host_port}` become `${FORGE_<RESOURCE>_PASSWORD}` /
/// `${FORGE_<RESOURCE>_PORT}` references, never values.
#[derive(Debug, Clone, Copy)]
pub struct Recipe {
    pub kind: &'static str,
    /// Image with a `{tag}` slot, like `pgvector/pgvector:pg{tag}`.
    pub image: &'static str,
    pub default_tag: &'static str,
    /// Port inside the container (the main one). 0 for sqlite.
    pub port: u16,
    /// A second port with a web page (mailpit, rabbitmq), published too.
    pub ui_port: Option<u16>,
    /// Where the data lives in the container (the named volume is mounted here).
    pub data: &'static str,
    pub env: &'static [(&'static str, &'static str)],
    pub command: &'static [&'static str],
    /// Shell line run inside the container; `$$` is a literal `$` in Compose.
    pub health: &'static str,
    /// User name in connection values ("" when the kind has none).
    pub user: &'static str,
    /// Fixed password in connection values for kinds that accept any (LocalStack); "" otherwise.
    pub fixed_password: &'static str,
    /// Needs `FORGE_<RESOURCE>_PASSWORD` from the caller.
    pub needs_password: bool,
    /// Creates a database named after the project.
    pub has_database: bool,
    /// The `{url}` template.
    pub url: &'static str,
    /// What `forge add` suggests for `gives`.
    pub gives: &'static [(&'static str, &'static str)],
    pub shm_size: Option<&'static str>,
    pub nofile: Option<u32>,
    /// The container must know its own host port (kafka advertises it): Forge always picks one.
    pub needs_host_port: bool,
}

const fn base(kind: &'static str, image: &'static str, default_tag: &'static str, port: u16, data: &'static str, url: &'static str) -> Recipe {
    Recipe {
        kind,
        image,
        default_tag,
        port,
        ui_port: None,
        data,
        env: &[],
        command: &[],
        health: "",
        user: "",
        fixed_password: "",
        needs_password: false,
        has_database: false,
        url,
        gives: &[],
        shm_size: None,
        nofile: None,
        needs_host_port: false,
    }
}

pub const RECIPES: &[Recipe] = &[
    Recipe {
        env: &[("POSTGRES_USER", "{user}"), ("POSTGRES_PASSWORD", "{password}"), ("POSTGRES_DB", "{database}")],
        health: "pg_isready -U \"$$POSTGRES_USER\" -d \"$$POSTGRES_DB\"",
        user: "forge",
        needs_password: true,
        has_database: true,
        gives: &[("DATABASE_URL", "{url}")],
        // Docker's default 64 MB /dev/shm breaks parallel queries on big tables.
        shm_size: Some("1g"),
        // pgvector's image: the official one plus the `vector` extension (storefront needs it).
        ..base("postgres", "pgvector/pgvector:pg{tag}", "17", 5432, "/var/lib/postgresql/data", "postgres://{user}:{password}@{host}:{port}/{database}")
    },
    Recipe {
        env: &[("MYSQL_ROOT_PASSWORD", "{password}"), ("MYSQL_USER", "{user}"), ("MYSQL_PASSWORD", "{password}"), ("MYSQL_DATABASE", "{database}")],
        health: "MYSQL_PWD=\"$$MYSQL_ROOT_PASSWORD\" mysqladmin ping -h 127.0.0.1 -uroot --silent",
        user: "forge",
        needs_password: true,
        has_database: true,
        gives: &[("DATABASE_URL", "{url}")],
        ..base("mysql", "mysql:{tag}", "8.4", 3306, "/var/lib/mysql", "mysql://{user}:{password}@{host}:{port}/{database}")
    },
    Recipe {
        env: &[("MONGO_INITDB_ROOT_USERNAME", "{user}"), ("MONGO_INITDB_ROOT_PASSWORD", "{password}"), ("MONGO_INITDB_DATABASE", "{database}")],
        health: "mongosh --quiet --eval 'db.runCommand({ping:1}).ok' | grep -q 1",
        user: "forge",
        needs_password: true,
        has_database: true,
        gives: &[("MONGODB_URI", "{url}")],
        ..base("mongo", "mongo:{tag}", "8", 27017, "/data/db", "mongodb://{user}:{password}@{host}:{port}/{database}?authSource=admin")
    },
    Recipe {
        env: &[("VALKEY_PASSWORD", "{password}")],
        // Through a shell so the password is read from the environment, not written in the command.
        command: &["sh", "-c", "exec valkey-server --appendonly yes --requirepass \"$$VALKEY_PASSWORD\""],
        health: "REDISCLI_AUTH=\"$$VALKEY_PASSWORD\" valkey-cli ping | grep -q PONG",
        user: "default",
        needs_password: true,
        gives: &[("REDIS_URL", "{url}")],
        ..base("valkey", "valkey/valkey:{tag}", "8.1-alpine", 6379, "/data", "redis://{user}:{password}@{host}:{port}")
    },
    // Single node, security plugin off (local only, published on 127.0.0.1), 512 MB heap.
    Recipe {
        env: &[
            ("discovery.type", "single-node"),
            ("DISABLE_SECURITY_PLUGIN", "true"),
            ("DISABLE_INSTALL_DEMO_CONFIG", "true"),
            ("OPENSEARCH_JAVA_OPTS", "-Xms512m -Xmx512m"),
        ],
        health: "curl -sf http://127.0.0.1:9200/_cluster/health >/dev/null",
        gives: &[("OPENSEARCH_URL", "{url}")],
        nofile: Some(65536),
        ..base("opensearch", "opensearchproject/opensearch:{tag}", "2.19.1", 9200, "/usr/share/opensearch/data", "http://{host}:{port}")
    },
    // LocalStack with S3 only: it accepts any credentials ("test"/"test"), so a real AWS sign-in keeps working for
    // everything else. Pinned: newer LocalStack images ask for an account token.
    Recipe {
        env: &[("SERVICES", "s3"), ("EAGER_SERVICE_LOADING", "1")],
        health: "curl -sf http://127.0.0.1:4566/_localstack/health | grep -Eq '\"s3\": \"(available|running)\"'",
        user: "test",
        fixed_password: "test",
        gives: &[("AWS_ENDPOINT_URL", "{url}"), ("AWS_ACCESS_KEY_ID", "{user}"), ("AWS_SECRET_ACCESS_KEY", "{password}")],
        ..base("s3", "localstack/localstack:{tag}", "4.9", 4566, "/var/lib/localstack", "http://{host}:{port}")
    },
    Recipe {
        ui_port: Some(8025),
        env: &[("MP_DATABASE", "/data/mailpit.db"), ("MP_SMTP_AUTH_ACCEPT_ANY", "true"), ("MP_SMTP_AUTH_ALLOW_INSECURE", "true")],
        health: "/mailpit readyz",
        gives: &[("SMTP_URL", "{url}")],
        ..base("mailpit", "axllent/mailpit:{tag}", "v1.31", 1025, "/data", "smtp://{host}:{port}")
    },
    Recipe {
        env: &[
            ("KAFKA_NODE_ID", "1"),
            ("KAFKA_PROCESS_ROLES", "broker,controller"),
            ("KAFKA_LISTENERS", "INTERNAL://:19092,EXTERNAL://:9092,CONTROLLER://:9093"),
            ("KAFKA_ADVERTISED_LISTENERS", "INTERNAL://localhost:19092,EXTERNAL://127.0.0.1:{host_port}"),
            ("KAFKA_LISTENER_SECURITY_PROTOCOL_MAP", "INTERNAL:PLAINTEXT,EXTERNAL:PLAINTEXT,CONTROLLER:PLAINTEXT"),
            ("KAFKA_INTER_BROKER_LISTENER_NAME", "INTERNAL"),
            ("KAFKA_CONTROLLER_LISTENER_NAMES", "CONTROLLER"),
            ("KAFKA_CONTROLLER_QUORUM_VOTERS", "1@localhost:9093"),
            ("KAFKA_OFFSETS_TOPIC_REPLICATION_FACTOR", "1"),
            ("KAFKA_TRANSACTION_STATE_LOG_REPLICATION_FACTOR", "1"),
            ("KAFKA_TRANSACTION_STATE_LOG_MIN_ISR", "1"),
            ("KAFKA_AUTO_CREATE_TOPICS_ENABLE", "true"),
            ("KAFKA_LOG_DIRS", "/var/lib/kafka/data"),
            ("KAFKA_HEAP_OPTS", "-Xmx512m -Xms256m"),
        ],
        health: "/opt/kafka/bin/kafka-broker-api-versions.sh --bootstrap-server localhost:19092 >/dev/null 2>&1",
        gives: &[("KAFKA_BROKERS", "{url}")],
        needs_host_port: true,
        ..base("kafka", "apache/kafka:{tag}", "4.1.0", 9092, "/var/lib/kafka/data", "{host}:{port}")
    },
    Recipe {
        ui_port: Some(15672),
        env: &[("RABBITMQ_DEFAULT_USER", "{user}"), ("RABBITMQ_DEFAULT_PASS", "{password}")],
        health: "rabbitmq-diagnostics -q ping",
        user: "forge",
        needs_password: true,
        gives: &[("AMQP_URL", "{url}")],
        ..base("rabbitmq", "rabbitmq:{tag}", "4-management-alpine", 5672, "/var/lib/rabbitmq", "amqp://{user}:{password}@{host}:{port}")
    },
    Recipe {
        command: &["-js", "-sd", "/data", "-m", "8222"],
        health: "wget -q -O /dev/null http://127.0.0.1:8222/healthz",
        gives: &[("NATS_URL", "{url}")],
        ..base("nats", "nats:{tag}", "2-alpine", 4222, "/data", "nats://{host}:{port}")
    },
    Recipe {
        env: &[("MEILI_MASTER_KEY", "{password}"), ("MEILI_ENV", "development"), ("MEILI_NO_ANALYTICS", "true")],
        health: "wget -q -O /dev/null http://127.0.0.1:7700/health",
        needs_password: true,
        gives: &[("MEILI_URL", "{url}"), ("MEILI_MASTER_KEY", "{password}")],
        ..base("meilisearch", "getmeili/meilisearch:{tag}", "v1.15", 7700, "/meili_data", "http://{host}:{port}")
    },
    Recipe {
        env: &[("CLICKHOUSE_USER", "{user}"), ("CLICKHOUSE_PASSWORD", "{password}"), ("CLICKHOUSE_DB", "{database}"), ("CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT", "1")],
        health: "wget -q -O /dev/null http://127.0.0.1:8123/ping",
        user: "forge",
        needs_password: true,
        has_database: true,
        gives: &[("CLICKHOUSE_URL", "{url}")],
        nofile: Some(262144),
        ..base("clickhouse", "clickhouse/clickhouse-server:{tag}", "25.8-alpine", 8123, "/var/lib/clickhouse", "http://{user}:{password}@{host}:{port}")
    },
    // No container: a file under `.forge/data/<env>/`.
    Recipe { gives: &[("DATABASE_URL", "{url}")], ..base("sqlite", "", "", 0, "", "file:{database}") },
];

/// The recipe for a kind (`redis` is valkey).
pub fn recipe(kind: &str) -> Option<&'static Recipe> {
    let kind = if kind == "redis" { "valkey" } else { kind };
    RECIPES.iter().find(|r| r.kind == kind)
}

/// `"postgres@16"` -> `("postgres", Some("16"))`.
pub fn parse_use(s: &str) -> Result<(String, Option<String>), Error> {
    let (k, v) = match s.split_once('@') {
        Some((k, v)) => (k, Some(v)),
        None => (s, None),
    };
    let r = recipe(k).ok_or_else(|| Error::refused(format!("Forge has no recipe called `{k}`. Recipes: {}.", RECIPES.iter().map(|r| r.kind).collect::<Vec<_>>().join(", "))))?;
    if let Some(v) = v {
        check_tag(v)?;
    }
    Ok((r.kind.to_string(), v.map(str::to_string)))
}

/// A version Forge accepts: `[A-Za-z0-9._-]{1,40}`.
pub fn check_tag(t: &str) -> Result<(), Error> {
    if (1..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')) {
        Ok(())
    } else {
        Err(Error::refused(format!("`{t}` isn't a version Forge can pin: use letters, digits, dots and dashes.")))
    }
}

/// A resource, service or environment name: lower-case letters, digits, `-` and `_`, starting with a letter or digit.
pub fn check_slug(what: &str, s: &str) -> Result<(), Error> {
    let ok = (1..=40).contains(&s.len())
        && s.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if ok { Ok(()) } else { Err(Error::refused(format!("The {what} name `{s}` can only use lower-case letters, digits, `-` and `_` (up to 40)."))) }
}

/// `FORGE_<RESOURCE>_<what>`: `db-main`, `PASSWORD` -> `FORGE_DB_MAIN_PASSWORD`.
pub fn var_name(resource: &str, what: &str) -> String {
    let r: String = resource.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("FORGE_{r}_{what}")
}

/// The database name a recipe creates: the project name with `-` as `_`.
pub fn database_name(project: &str) -> String {
    project.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect()
}

/// The image a resource runs: its `image` override, or the recipe's image at the pinned or default tag.
pub fn image_of(spec: &ResourceSpec) -> Option<String> {
    if let Some(i) = &spec.image {
        return Some(i.clone());
    }
    let (kind, tag) = spec.recipe.as_ref()?;
    let r = recipe(kind)?;
    if r.image.is_empty() {
        return None;
    }
    Some(r.image.replace("{tag}", tag.as_deref().unwrap_or(r.default_tag)))
}

/// Where the volume mounts. Postgres 18 and later keep data one level up (`/var/lib/postgresql`).
fn data_path(r: &Recipe, tag: Option<&str>) -> &'static str {
    if r.kind == "postgres" && tag.and_then(|t| t.split(['.', '-']).next()).and_then(|m| m.parse::<u32>().ok()).is_some_and(|m| m >= 18) {
        return "/var/lib/postgresql";
    }
    r.data
}

/// A YAML scalar in double quotes when it needs them.
pub(crate) fn q(s: &str) -> String {
    let plain = !s.is_empty()
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '/' | '_' | '-' | ':' | '$' | '{' | '}'))
        && !matches!(s.to_ascii_lowercase().as_str(), "true" | "false" | "yes" | "no" | "on" | "off" | "null" | "~")
        && s.parse::<f64>().is_err()
        && !s.starts_with([':', '-', '{', '}'])
        && !s.contains(": ");
    if plain { s.to_string() } else { format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")) }
}

/// The two blocks Forge writes for a resource: the service (4 levels: `name:` at indent 0, keys at one unit) and
/// its named volume. Indentation is applied by the file editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocks {
    pub service: Vec<String>,
    pub volume: Vec<String>,
}

/// Renders the Compose blocks for a recipe resource. `project` fills the `forge.project` label default and the
/// database name. Errors for a resource without a recipe, or for sqlite (no container).
pub fn service_block(project: &str, spec: &ResourceSpec) -> Result<Blocks, Error> {
    // The project name is written into a label line: a quote or a line break in it would write YAML.
    check_slug("project", project)?;
    check_slug("resource", &spec.name)?;
    let (kind, tag) = spec.recipe.as_ref().ok_or_else(|| Error::refused(format!("{} has no recipe: it points at your own service.", spec.name)))?;
    let r = recipe(kind).ok_or_else(|| Error::refused(format!("Forge has no recipe called `{kind}`.")))?;
    if r.port == 0 {
        return Err(Error::refused(format!("{} is a {} file: it has no container.", spec.name, r.kind)));
    }
    if let Some(t) = tag {
        check_tag(t)?;
    }
    let image = image_of(spec).unwrap_or_default();
    let name = &spec.name;
    let pw = format!("${{{}}}", var_name(name, "PASSWORD"));
    let port_var = var_name(name, "PORT");
    let fill = |v: &str| v.replace("{password}", &pw).replace("{user}", r.user).replace("{database}", &database_name(project)).replace("{host_port}", &format!("${{{port_var}}}"));
    let mut s = vec![format!("{name}:"), format!("  image: {}", q(&image)), "  restart: \"no\"".to_string()];
    if !r.env.is_empty() {
        s.push("  environment:".into());
        for (k, v) in r.env {
            s.push(format!("    {k}: {}", q(&fill(v))));
        }
    }
    if !r.command.is_empty() {
        let parts: Vec<String> = r.command.iter().map(|c| format!("\"{}\"", fill(c).replace('\\', "\\\\").replace('"', "\\\""))).collect();
        s.push(format!("  command: [{}]", parts.join(", ")));
    }
    s.push("  ports:".into());
    // An empty host port (`127.0.0.1::5432`) lets Docker pick one; Forge reads it back.
    s.push(format!("    - \"127.0.0.1:${{{port_var}:-}}:{}\"", r.port));
    if let Some(ui) = r.ui_port {
        s.push(format!("    - \"127.0.0.1:${{{}:-}}:{ui}\"", var_name(name, "UI_PORT")));
    }
    s.push("  volumes:".into());
    s.push(format!("    - {name}-data:{}", data_path(r, tag.as_deref())));
    if let Some(shm) = r.shm_size {
        s.push(format!("  shm_size: {shm}"));
    }
    if let Some(n) = r.nofile {
        s.extend(["  ulimits:".into(), "    nofile:".into(), format!("      soft: {n}"), format!("      hard: {n}")]);
    }
    if !r.health.is_empty() {
        s.push("  healthcheck:".into());
        s.push(format!("    test: [\"CMD-SHELL\", \"{}\"]", r.health.replace('\\', "\\\\").replace('"', "\\\"")));
        s.extend(["    interval: 3s".into(), "    timeout: 5s".into(), "    retries: 60".into(), "    start_period: 5s".into()]);
    }
    s.push("  labels:".into());
    s.push(format!("    forge.project: \"${{FORGE_PROJECT:-{project}}}\""));
    s.push("    forge.env: \"${FORGE_ENV:-local}\"".into());
    s.push("    forge.instance: \"${FORGE_INSTANCE:-}\"".into());
    s.push(format!("    forge.resource: {}", q(name)));
    s.push(format!("    forge.keep: {}", if spec.keep == Keep::Session { "session" } else { "persistent" }));
    s.extend(["  logging:".into(), "    options:".into(), "      max-size: 20m".into()]);
    let volume = vec![format!("{name}-data:"), "  labels:".into(), format!("    forge.resource: {}", q(name))];
    Ok(Blocks { service: s, volume })
}

/// The `gives` a recipe suggests (for `forge add`).
pub fn default_gives(kind: &str) -> BTreeMap<String, String> {
    recipe(kind).map(|r| r.gives.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()).unwrap_or_default()
}

/// The variable names the caller must set before `up` for these resources (`FORGE_<RESOURCE>_PASSWORD`).
pub fn required_values(resources: &[ResourceSpec]) -> Vec<String> {
    resources
        .iter()
        .filter(|s| s.recipe.as_ref().and_then(|(k, _)| recipe(k)).is_some_and(|r| r.needs_password))
        .map(|s| var_name(&s.name, "PASSWORD"))
        .collect()
}

/// A random password of letters and digits (safe in URLs and shells). Seeded by the OS through `RandomState`.
pub fn generate_password(len: usize) -> String {
    use std::hash::{BuildHasher, Hasher};
    const A: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnpqrstuvwxyz23456789";
    let mut out = String::with_capacity(len);
    let mut i = 0u64;
    while out.len() < len {
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u64(i);
        let mut x = h.finish();
        for _ in 0..8 {
            if out.len() == len {
                break;
            }
            // 56 symbols; 256 % 56 = 32, so skip bytes >= 224 to stay uniform.
            let b = (x & 0xff) as u8;
            x >>= 8;
            if b < 224 {
                out.push(A[(b % 56) as usize] as char);
            }
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg(tag: Option<&str>) -> ResourceSpec {
        ResourceSpec::recipe("db", "postgres", tag)
    }

    #[test]
    fn every_kind_named_in_the_plan_has_a_recipe() {
        for k in ["postgres", "mysql", "mongo", "valkey", "opensearch", "s3", "mailpit", "kafka", "rabbitmq", "nats", "meilisearch", "clickhouse", "sqlite", "redis"] {
            assert!(recipe(k).is_some(), "{k}");
        }
        assert!(recipe("oracle").is_none());
    }

    #[test]
    fn postgres_block_has_no_password_and_binds_loopback() {
        let b = service_block("storefront", &pg(None)).unwrap();
        let text = b.service.join("\n");
        assert!(text.contains("image: pgvector/pgvector:pg17"));
        assert!(text.contains("POSTGRES_PASSWORD: ${FORGE_DB_PASSWORD}"), "{text}");
        assert!(text.contains("POSTGRES_DB: storefront"));
        assert!(text.contains("\"127.0.0.1:${FORGE_DB_PORT:-}:5432\""));
        assert!(text.contains("- db-data:/var/lib/postgresql/data"));
        assert!(text.contains("forge.resource: db"));
        assert!(text.contains("forge.env: \"${FORGE_ENV:-local}\""));
        assert!(text.contains("pg_isready -U \\\"$$POSTGRES_USER\\\""), "{text}");
        assert_eq!(b.volume[0], "db-data:");
        assert!(crate::lint(&text).iter().all(|f| f.severity != crate::Severity::Error), "{:?}", crate::lint(&text));
    }

    #[test]
    fn pins_change_the_image_and_postgres_18_moves_its_data() {
        let b = service_block("p", &pg(Some("16"))).unwrap().service.join("\n");
        assert!(b.contains("pgvector/pgvector:pg16"));
        let b = service_block("p", &pg(Some("18"))).unwrap().service.join("\n");
        assert!(b.contains("- db-data:/var/lib/postgresql\n") || b.contains("- db-data:/var/lib/postgresql\n  "), "{b}");
        let os = service_block("p", &ResourceSpec::recipe("search", "opensearch", Some("2.19.1"))).unwrap().service.join("\n");
        assert!(os.contains("opensearchproject/opensearch:2.19.1"));
        assert!(os.contains("soft: 65536"));
        assert!(parse_use("postgres@1; rm").is_err());
        assert_eq!(parse_use("redis@7").unwrap(), ("valkey".into(), Some("7".into())));
        assert!(parse_use("oracle").is_err());
    }

    #[test]
    fn project_name_cannot_write_yaml() {
        let evil = "x}\"\n    privileged: true\n    y: \"";
        assert!(service_block(evil, &pg(None)).is_err());
        assert!(crate::add_to_text("", evil, &pg(None)).is_err());
    }

    #[test]
    fn image_override_wins() {
        let mut s = pg(None);
        s.image = Some("postgres:17.11-alpine".into());
        assert!(service_block("p", &s).unwrap().service.join("\n").contains("image: postgres:17.11-alpine"));
    }

    #[test]
    fn every_recipe_renders_lint_clean() {
        for r in RECIPES.iter().filter(|r| r.port != 0) {
            let b = service_block("shop", &ResourceSpec::recipe("x", r.kind, None)).unwrap();
            let text = format!("services:\n{}\nvolumes:\n{}\n", b.service.iter().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n"), b.volume.iter().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n"));
            let f = crate::lint(&text);
            assert!(f.is_empty(), "{}: {f:?}\n{text}", r.kind);
            yaml_rust2::YamlLoader::load_from_str(&text).unwrap_or_else(|e| panic!("{}: {e}\n{text}", r.kind));
        }
        assert!(service_block("shop", &ResourceSpec::recipe("x", "sqlite", None)).is_err());
    }

    #[test]
    fn kafka_advertises_its_host_port() {
        let b = service_block("p", &ResourceSpec::recipe("events", "kafka", None)).unwrap().service.join("\n");
        assert!(b.contains("EXTERNAL://127.0.0.1:${FORGE_EVENTS_PORT}"), "{b}");
    }

    #[test]
    fn names_and_passwords() {
        assert_eq!(var_name("db-main", "PASSWORD"), "FORGE_DB_MAIN_PASSWORD");
        assert_eq!(database_name("ai-workflow"), "ai_workflow");
        assert!(check_slug("resource", "Bad Name").is_err());
        assert!(check_slug("resource", "db_1").is_ok());
        let a = generate_password(24);
        assert_eq!(a.len(), 24);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric()));
        assert_ne!(a, generate_password(24));
        let req = required_values(&[pg(None), ResourceSpec::recipe("mail", "mailpit", None)]);
        assert_eq!(req, vec!["FORGE_DB_PASSWORD".to_string()]);
    }

    #[test]
    fn quoting() {
        assert_eq!(q("single-node"), "single-node");
        assert_eq!(q("true"), "\"true\"");
        assert_eq!(q("1"), "\"1\"");
        assert_eq!(q("-Xms512m -Xmx512m"), "\"-Xms512m -Xmx512m\"");
        assert_eq!(q("${FORGE_DB_PASSWORD}"), "${FORGE_DB_PASSWORD}");
    }
}
