//! What each resource `gives` the apps: templates over `{url} {host} {port} {user} {password} {database}
//! {ui_port}`, filled from the running containers.

use crate::recipe::{database_name, recipe, var_name};
use crate::{Error, ResourceSpec, ServiceStatus, Target};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The fill-ins for one resource.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fill {
    pub host: String,
    pub port: Option<u16>,
    pub ui_port: Option<u16>,
    pub user: String,
    pub password: String,
    pub database: String,
    pub url: Option<String>,
}

/// Percent-encodes a URL user or password part.
pub fn encode_userinfo(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

/// Replaces `{name}` slots. An unknown slot, or one with no value here, is an error naming it.
pub fn render(template: &str, slots: &BTreeMap<&str, Option<String>>) -> Result<String, Error> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let Some(j) = after.find('}') else {
            out.push_str(&rest[i..]);
            return Ok(out);
        };
        let name = &after[..j];
        match slots.get(name) {
            Some(Some(v)) => out.push_str(v),
            Some(None) => return Err(Error::refused(format!("`{{{name}}}` has no value for this resource: write the address with {{host}} and {{port}} instead."))),
            None if name.chars().all(|c| c.is_ascii_lowercase() || c == '_') && !name.is_empty() => {
                return Err(Error::refused(format!("`{{{name}}}` isn't something Forge knows. Use {{url}}, {{host}}, {{port}}, {{user}}, {{password}}, {{database}} or {{ui_port}}.")));
            }
            None => out.push_str(&rest[i..i + 2 + j]),
        }
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// The sqlite file of a resource in an environment: `<root>/.forge/data/<env>[-<instance>]/<name>.sqlite`.
pub fn sqlite_path(root: &Path, target: &Target, name: &str) -> PathBuf {
    let env = match &target.instance {
        Some(i) => format!("{}-{i}", target.env),
        None => target.env.clone(),
    };
    root.join(".forge").join("data").join(env).join(format!("{name}.sqlite"))
}

/// The fill-ins for a resource from its container status (`None` for sqlite) and the values passed to `up`.
pub fn fill(target: &Target, root: &Path, spec: &ResourceSpec, status: Option<&ServiceStatus>, values: &BTreeMap<String, String>) -> Result<Fill, Error> {
    let r = spec.recipe.as_ref().and_then(|(k, _)| recipe(k));
    if let Some(r) = r
        && r.port == 0
    {
        let path = sqlite_path(root, target, &spec.name).to_string_lossy().replace('\\', "/");
        return Ok(Fill { database: path.clone(), url: Some(r.url.replace("{database}", &path)), ..Fill::default() });
    }
    let st = status.ok_or_else(|| Error::failed(format!("{} isn't running, so Forge can't tell its address.", spec.name)))?;
    let main = r.map(|r| r.port);
    let published = |cport: Option<u16>| -> Option<u16> {
        match cport {
            Some(c) => st.ports.iter().find(|p| p.container_port == c).map(|p| p.host_port),
            None => st.ports.first().map(|p| p.host_port),
        }
    };
    let port = published(main).or_else(|| published(None));
    let ui_port = r.and_then(|r| r.ui_port).and_then(|u| published(Some(u)));
    let mut f = Fill { host: "127.0.0.1".into(), port, ui_port, ..Fill::default() };
    if let Some(r) = r {
        f.user = r.user.to_string();
        f.password = if r.needs_password { values.get(&var_name(&spec.name, "PASSWORD")).cloned().unwrap_or_default() } else { r.fixed_password.to_string() };
        if r.has_database {
            f.database = database_name(&target.project);
        }
        let p = port.ok_or_else(|| Error::failed(format!("{} has no published port.", spec.name)))?;
        let slots: BTreeMap<&str, Option<String>> = [
            ("host", Some(f.host.clone())),
            ("port", Some(p.to_string())),
            ("user", Some(encode_userinfo(&f.user))),
            ("password", Some(encode_userinfo(&f.password))),
            ("database", Some(f.database.clone())),
        ]
        .into();
        f.url = Some(render(r.url, &slots)?);
    }
    Ok(f)
}

/// Renders a resource's `gives` map.
pub fn gives(spec: &ResourceSpec, f: &Fill) -> Result<BTreeMap<String, String>, Error> {
    let opt = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let slots: BTreeMap<&str, Option<String>> = [
        ("url", f.url.clone()),
        ("host", Some(f.host.clone()).filter(|h| !h.is_empty())),
        ("port", f.port.map(|p| p.to_string())),
        ("ui_port", f.ui_port.map(|p| p.to_string())),
        ("user", opt(&f.user)),
        ("password", opt(&f.password)),
        ("database", opt(&f.database)),
    ]
    .into();
    spec.gives.iter().map(|(k, t)| render(t, &slots).map(|v| (k.clone(), v)).map_err(|e| Error::refused(format!("{} gives {k}: {}", spec.name, e.message)))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Published;

    fn target() -> Target {
        Target::new("shop", "local", None)
    }
    fn status(ports: &[(u16, u16)]) -> ServiceStatus {
        ServiceStatus {
            service: "db".into(),
            resource: None,
            container: "c".into(),
            state: "running".into(),
            health: "healthy".into(),
            ports: ports.iter().map(|(c, h)| Published { host_ip: "127.0.0.1".into(), host_port: *h, container_port: *c }).collect(),
        }
    }

    #[test]
    fn postgres_url_and_gives() {
        let mut spec = ResourceSpec::recipe("db", "postgres", None);
        spec.gives = [("DATABASE_URL".to_string(), "{url}".to_string()), ("PGPORT".into(), "{port}".into()), ("X".into(), "jdbc:postgresql://{host}:{port}/{database}".into())].into();
        let values = [("FORGE_DB_PASSWORD".to_string(), "p@ss:w".to_string())].into();
        let f = fill(&target(), Path::new("/p"), &spec, Some(&status(&[(5432, 49001)])), &values).unwrap();
        assert_eq!(f.url.as_deref(), Some("postgres://forge:p%40ss%3Aw@127.0.0.1:49001/shop"));
        let g = gives(&spec, &f).unwrap();
        assert_eq!(g["PGPORT"], "49001");
        assert_eq!(g["X"], "jdbc:postgresql://127.0.0.1:49001/shop");
    }

    #[test]
    fn urls_per_kind() {
        let v: BTreeMap<String, String> = [("FORGE_X_PASSWORD".to_string(), "pw".to_string())].into();
        let url = |kind: &str, cport: u16| fill(&target(), Path::new("/p"), &ResourceSpec::recipe("x", kind, None), Some(&status(&[(cport, 40000)])), &v).unwrap().url.unwrap();
        assert_eq!(url("valkey", 6379), "redis://default:pw@127.0.0.1:40000");
        assert_eq!(url("mongo", 27017), "mongodb://forge:pw@127.0.0.1:40000/shop?authSource=admin");
        assert_eq!(url("mysql", 3306), "mysql://forge:pw@127.0.0.1:40000/shop");
        assert_eq!(url("s3", 4566), "http://127.0.0.1:40000");
        assert_eq!(url("kafka", 9092), "127.0.0.1:40000");
        assert_eq!(url("nats", 4222), "nats://127.0.0.1:40000");
        assert_eq!(url("rabbitmq", 5672), "amqp://forge:pw@127.0.0.1:40000");
    }

    #[test]
    fn s3_gives_test_credentials_and_mailpit_its_page() {
        let s3 = ResourceSpec { gives: crate::default_gives("s3"), ..ResourceSpec::recipe("files", "s3", None) };
        let f = fill(&target(), Path::new("/p"), &s3, Some(&status(&[(4566, 4100)])), &BTreeMap::new()).unwrap();
        let g = gives(&s3, &f).unwrap();
        assert_eq!(g["AWS_ACCESS_KEY_ID"], "test");
        assert_eq!(g["AWS_ENDPOINT_URL"], "http://127.0.0.1:4100");
        let mut mail = ResourceSpec::recipe("mail", "mailpit", None);
        mail.gives = [("MAIL_UI".to_string(), "http://{host}:{ui_port}".to_string())].into();
        let f = fill(&target(), Path::new("/p"), &mail, Some(&status(&[(1025, 41025), (8025, 48025)])), &BTreeMap::new()).unwrap();
        assert_eq!(gives(&mail, &f).unwrap()["MAIL_UI"], "http://127.0.0.1:48025");
    }

    #[test]
    fn own_service_has_host_and_port_but_no_url() {
        let mut spec = ResourceSpec::service("search", "opensearch");
        spec.gives = [("ES".to_string(), "http://{host}:{port}".to_string())].into();
        let f = fill(&target(), Path::new("/p"), &spec, Some(&status(&[(9200, 19202)])), &BTreeMap::new()).unwrap();
        assert_eq!(gives(&spec, &f).unwrap()["ES"], "http://127.0.0.1:19202");
        spec.gives = [("ES".to_string(), "{url}".to_string())].into();
        assert!(gives(&spec, &f).unwrap_err().message.contains("{host} and {port}"));
        spec.gives = [("ES".to_string(), "{nope}".to_string())].into();
        assert!(gives(&spec, &f).unwrap_err().message.contains("isn't something Forge knows"));
        // JSON-ish braces that are not slots stay.
        spec.gives = [("J".to_string(), "{\"a\": 1}".to_string())].into();
        assert_eq!(gives(&spec, &f).unwrap()["J"], "{\"a\": 1}");
    }

    #[test]
    fn sqlite_is_a_file_per_environment() {
        let spec = ResourceSpec { gives: crate::default_gives("sqlite"), ..ResourceSpec::recipe("local", "sqlite", None) };
        let f = fill(&Target::new("shop", "test", Some("b2")), Path::new("/p"), &spec, None, &BTreeMap::new()).unwrap();
        assert_eq!(gives(&spec, &f).unwrap()["DATABASE_URL"], "file:/p/.forge/data/test-b2/local.sqlite");
    }

    #[test]
    fn not_running_is_a_plain_error() {
        let e = fill(&target(), Path::new("/p"), &ResourceSpec::recipe("db", "postgres", None), None, &BTreeMap::new()).unwrap_err();
        assert!(e.message.contains("isn't running"));
    }
}
