//! connmap: everything a project's code connects to (databases, caches, search, queues, storage, mail, other services,
//! outside APIs), as an agent read it from the code and labelled it (`report_connections`), stored under
//! `connmap:<projectId>`. resmap reads it as its strongest evidence (`needs_of`'s overlay).
//!
//! Names, paths and words only. Every string an agent sends is refused when it looks like a value (a password in a
//! URL, a value Forge holds, a long token), and the refusal names the field, never the text.

use super::resmap::{Kind, KINDS, Part, read_name};
use crate::engine::Engine;
use crate::mcp::req;
use crate::store::Project;
use serde_json::{Value, json};

type R<T> = Result<T, String>;

/// At most this many connections in one report.
pub const MAX: usize = 100;
/// `usedIn` and `hardcoded` keep this many places each.
const MAX_PLACES: usize = 12;
/// A place, a note: at most this many characters.
const MAX_LINE: usize = 160;

/// One thing the code connects to.
#[derive(Clone, Debug, PartialEq)]
pub struct Conn {
    pub id: String,
    pub label: String,
    pub kind: Kind,
    /// Env var names with the part each holds; empty when the code has it hard-coded.
    pub names: Vec<(String, Part)>,
    pub services: Vec<String>,
    pub used_in: Vec<String>,
    pub hardcoded: Vec<String>,
    pub note: Option<String>,
}

/// The stored map.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// Milliseconds.
    pub at: u64,
    /// `claude`, `t3` or `agent`.
    pub by: String,
    pub summary: String,
    pub connections: Vec<Conn>,
}

impl Report {
    /// Who made it, as the window says it.
    pub fn who(&self) -> &'static str {
        match self.by.as_str() {
            "claude" => "Claude Code",
            _ => "the agent",
        }
    }
}

fn setting(pid: &str) -> String {
    format!("connmap:{pid}")
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// The stored map of a project (entries that no longer read are skipped).
pub fn load(e: &Engine, pid: &str) -> Option<Report> {
    let v = e.store.setting(&setting(pid)).filter(|v| v.is_object())?;
    let connections = v["connections"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|c| {
                    let names = c["names"].as_array().map(|ns| ns.iter().filter_map(|n| Some((n["name"].as_str()?.to_string(), n["part"].as_str().and_then(Part::parse).unwrap_or(Part::Other)))).collect()).unwrap_or_default();
                    Some(Conn {
                        id: c["id"].as_str()?.to_string(),
                        label: c["label"].as_str()?.to_string(),
                        kind: c["kind"].as_str().and_then(Kind::parse)?,
                        names,
                        services: strs(&c["services"]),
                        used_in: strs(&c["usedIn"]),
                        hardcoded: strs(&c["hardcoded"]),
                        note: c["note"].as_str().map(String::from),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Report { at: v["at"].as_u64().unwrap_or(0), by: v["by"].as_str().unwrap_or("agent").to_string(), summary: v["summary"].as_str().unwrap_or("").to_string(), connections })
}

/// When the project was last mapped (ms), if ever.
pub fn mapped_at(e: &Engine, pid: &str) -> Option<u64> {
    load(e, pid).map(|r| r.at)
}

fn conn_json(c: &Conn) -> Value {
    json!({
        "id": c.id, "label": c.label, "kind": c.kind.as_str(),
        "names": c.names.iter().map(|(n, p)| json!({"name": n, "part": p.as_str()})).collect::<Vec<_>>(),
        "services": c.services, "usedIn": c.used_in, "hardcoded": c.hardcoded, "note": c.note,
    })
}

fn to_json(r: &Report) -> Value {
    json!({"at": r.at, "by": r.by, "summary": r.summary, "connections": r.connections.iter().map(conn_json).collect::<Vec<_>>()})
}

/// `GET /api/projects/:id/connections`: the stored map with each kind's words, or an empty one.
pub fn view(e: &Engine, p: &Project) -> Value {
    match load(e, &p.id) {
        None => json!({"project": p.id, "at": null, "by": null, "summary": null, "connections": []}),
        Some(r) => {
            let mut v = to_json(&r);
            for (c, x) in r.connections.iter().zip(v["connections"].as_array_mut().into_iter().flatten()) {
                x["what"] = json!(c.kind.word());
            }
            v["project"] = json!(p.id);
            v["who"] = json!(r.who());
            v
        }
    }
}

// what an agent may send -------------------------------------------------------------------------------------------

/// `password=...`, `token = ...` and the like (any case).
fn assigns_secret(s: &str) -> bool {
    let low = s.to_ascii_lowercase();
    ["password", "passwd", "pwd", "secret", "token", "apikey", "api_key"].iter().any(|k| {
        low.match_indices(k).any(|(i, _)| {
            let rest = low[i + k.len()..].trim_start();
            rest.strip_prefix('=').is_some_and(|v| v.trim_start().chars().next().is_some_and(|c| !c.is_whitespace()))
        })
    })
}

/// `user:pass@host` without a scheme: the word before an `@` (up to a space) has a `:` in it.
fn credentials_at(s: &str) -> bool {
    s.match_indices('@').any(|(i, _)| {
        let before = s[..i].rsplit(char::is_whitespace).next().unwrap_or("");
        let after = s[i + 1..].chars().next();
        before.contains(':') && after.is_some_and(|c| !c.is_whitespace())
    })
}

/// A password in a URL (`scheme://user:pass@`) or without one (`user:pass@host`), a `password=...`, anything Forge
/// holds as a value, or a long token-like run.
pub fn looks_like_value(s: &str, held: &[String]) -> bool {
    if assigns_secret(s) || credentials_at(s) {
        return true;
    }
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let after = &rest[i + 3..];
        let auth = &after[..after.find(['/', ' ', '?', '#']).unwrap_or(after.len())];
        if let Some(at) = auth.rfind('@')
            && auth[..at].contains(':')
        {
            return true;
        }
        rest = after;
    }
    if held.iter().any(|v| !v.is_empty() && s.contains(v.as_str())) {
        return true;
    }
    // 32+ characters of a token's alphabet with letters and digits mixed in (a path's words rarely carry digits).
    let tokenish = |c: char| c.is_ascii_alphanumeric() || "+/=_-".contains(c);
    s.split(|c: char| !tokenish(c)).any(|run| {
        run.len() >= 32 && run.chars().filter(|c| c.is_ascii_digit()).count() >= 3 && run.chars().filter(|c| c.is_ascii_alphabetic()).count() >= 3
    })
}

fn valid_id(s: &str) -> bool {
    (1..=40).contains(&s.len()) && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// A kind as an agent says it; unknown: an error naming the allowed ones.
pub fn kind_of(s: &str) -> R<Kind> {
    Kind::parse(s).ok_or_else(|| format!("not a kind Forge knows; use one of: {KINDS}"))
}

/// Checks a report (`connections`, `summary`) against the project: the stored form, or what is wrong (naming the
/// field, never echoing a value).
pub fn check(services: &[String], held: &[String], a: &Value) -> R<(Vec<Conn>, String)> {
    let list = a.get("connections").and_then(|v| v.as_array()).ok_or("`connections` is required: the whole list (an empty list says the code connects to nothing)")?;
    if list.len() > MAX {
        return Err(format!("{} connections is too many: at most {MAX} (group alike ones)", list.len()));
    }
    // One string from the request, checked for values; `field` names it in errors.
    let text = |v: &Value, field: &str, max: usize| -> R<String> {
        let s = v.as_str().ok_or_else(|| format!("{field} must be text"))?.trim().to_string();
        if looks_like_value(&s, held) {
            return Err(format!("{field} looks like a value (a password in a URL, a key or a token). Forge never stores values: give names, paths and words only."));
        }
        if s.chars().count() > max {
            return Err(format!("{field} is longer than {max} characters"));
        }
        Ok(s)
    };
    let places = |c: &Value, k: &str, at: &str| -> R<Vec<String>> {
        let mut out = vec![];
        if let Some(arr) = c.get(k).filter(|v| !v.is_null()) {
            let arr = arr.as_array().ok_or_else(|| format!("{at}.{k} must be a list"))?;
            for (j, x) in arr.iter().enumerate() {
                let s = text(x, &format!("{at}.{k}[{j}]"), MAX_LINE)?;
                if !s.is_empty() && out.len() < MAX_PLACES && !out.contains(&s) {
                    out.push(s);
                }
            }
        }
        Ok(out)
    };
    let summary = match a.get("summary").filter(|v| !v.is_null()) {
        Some(v) => text(v, "summary", 400)?,
        None => String::new(),
    };
    let mut out: Vec<Conn> = vec![];
    for (i, c) in list.iter().enumerate() {
        let at = format!("connections[{i}]");
        if !c.is_object() {
            return Err(format!("{at} must be an object"));
        }
        let id = text(&c["id"], &format!("{at}.id"), 40)?;
        if !valid_id(&id) {
            return Err(format!("{at}.id must be a lowercase slug: a-z, 0-9 and -, 1 to 40 characters"));
        }
        if out.iter().any(|x| x.id == id) {
            return Err(format!("{at}.id `{id}` is used twice"));
        }
        let label = text(&c["label"], &format!("{at}.label"), 80)?;
        if label.is_empty() {
            return Err(format!("{at}.label is required (like Main database)"));
        }
        let kind = kind_of(&text(&c["kind"], &format!("{at}.kind"), 40)?).map_err(|m| format!("{at}.kind: {m}"))?;
        let mut names: Vec<(String, Part)> = vec![];
        if let Some(arr) = c.get("names").filter(|v| !v.is_null()) {
            let arr = arr.as_array().ok_or_else(|| format!("{at}.names must be a list"))?;
            for (j, n) in arr.iter().enumerate() {
                let f = format!("{at}.names[{j}]");
                // `{"name", "part"}`, or just the name.
                let (name, part) = match n {
                    Value::String(_) => (text(n, &f, 128)?, None),
                    Value::Object(_) => (text(&n["name"], &format!("{f}.name"), 128)?, n.get("part").filter(|v| !v.is_null()).map(|v| text(v, &format!("{f}.part"), 40)).transpose()?),
                    _ => return Err(format!("{f} must be {{name, part}}")),
                };
                // Not a name, or one Forge sets itself: left out.
                if !crate::vault::valid_name(&name) || name.to_ascii_uppercase().starts_with("FORGE_") {
                    continue;
                }
                let part = match part.filter(|x| !x.is_empty()) {
                    Some(x) => Part::parse(&x).ok_or_else(|| format!("{f}.part: one of url, host, address, port, user, password, database, bucket, region, key id, secret, token, profile, other"))?,
                    None => read_name(&name).part,
                };
                if !names.iter().any(|(x, _)| *x == name) {
                    names.push((name, part));
                }
            }
        }
        let mut svcs: Vec<String> = vec![];
        if let Some(arr) = c.get("services").filter(|v| !v.is_null()) {
            let arr = arr.as_array().ok_or_else(|| format!("{at}.services must be a list"))?;
            for (j, x) in arr.iter().enumerate() {
                let s = text(x, &format!("{at}.services[{j}]"), 128)?;
                // Names of this project's services only; others are dropped.
                if services.contains(&s) && !svcs.contains(&s) {
                    svcs.push(s);
                }
            }
        }
        let used_in = places(c, "usedIn", &at)?;
        let hardcoded = places(c, "hardcoded", &at)?;
        let note = match c.get("note").filter(|v| !v.is_null()) {
            Some(v) => Some(text(v, &format!("{at}.note"), MAX_LINE)?).filter(|x| !x.is_empty()),
            None => None,
        };
        out.push(Conn { id, label, kind, names, services: svcs, used_in, hardcoded, note });
    }
    Ok((out, summary))
}

/// Every value Forge holds that is worth hiding (what `check` refuses to store).
fn held(e: &Engine) -> Vec<String> {
    crate::redact::known_secrets(e).into_iter().map(|x| x.1).collect()
}

/// `report_connections`: checks, stores (replacing the old map whole), marks the agent's map job done and says what
/// the current environment still needs.
pub fn report(e: &Engine, a: &Value) -> R<Value> {
    let p = e.project(req(a, "projectId")?)?;
    let services: Vec<String> = e.store.services(Some(&p.id)).into_iter().map(|s| s.name).collect();
    let (connections, summary) = check(&services, &held(e), a)?;
    let key = format!("map:{}", p.id);
    // Who: the agent of a map job still waiting for this report; anyone else is "the agent".
    let by = match crate::ext::setup::agent::job(&key).filter(|j| crate::ext::setup::agent::pending(&j.state)).map(|j| j.agent) {
        Some(crate::ext::setup::agent::Agent::Claude) => "claude",
        _ => "agent",
    };
    let r = Report { at: crate::logs::now_ms(), by: by.into(), summary, connections };
    e.store.set_setting(&setting(&p.id), &to_json(&r))?;
    let n = r.connections.len();
    let hard = r.connections.iter().filter(|c| c.names.is_empty()).count();
    e.store.add_event("env.connections", Some(&p.id), None, &format!("{}: {} labelled {n} connection{}", p.name, r.who(), if n == 1 { "" } else { "s" }));
    crate::ext::setup::agent::mapped(e, &p.id);
    e.bump();
    let env = super::find_env(e, &p, &p.run_env).unwrap_or_else(|| p.run_env.clone());
    let pl = super::resmap::plan(e, &p, &env, &Default::default()).to_json();
    let mut next = format!(
        "Read environment_map (projectId \"{}\") for the environments the person uses (now {}) and tell them in a few lines what is mapped. Then offer, don't do: set up the local environment (action apply in a local one), or point a connection at another server (source ask: the person types it in Forge).",
        p.id, pl["name"].as_str().unwrap_or(&env)
    );
    if hard > 0 {
        next.push_str(&format!(" {hard} {} hard-coded: propose the smallest change that reads an env var instead, and ask before making it.", if hard == 1 { "is" } else { "are" }));
    }
    Ok(json!({"stored": n, "environment": env, "needs": pl["summary"], "next": next}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_refused_and_never_echoed() {
        let held = vec!["CanaryConnMap7Qz9".to_string()];
        assert!(looks_like_value("postgres://admin:hunter2@db:5432/app", &held));
        assert!(looks_like_value("redis://:s3cret@cache:6379", &held));
        assert!(looks_like_value("src/a.ts:3 uses CanaryConnMap7Qz9", &held));
        assert!(looks_like_value(concat!("sk_", "live_FAKEQz2eZvKYlo2C0aBcDeFgHiJkLmNoPq"), &held));
        for ok in ["src/db.ts:12", "src/search.ts:8 localhost:9200", "https://api.stripe.com", "postgres://db:5432/app", "apps/api/src/services/notifications/email-sender.ts:12", "Main database"] {
            assert!(!looks_like_value(ok, &held), "{ok}");
        }
        let svcs = vec!["api".to_string(), "worker".to_string()];
        let bad = |c: Value| check(&svcs, &held, &json!({"connections": [c]})).unwrap_err();
        let m = bad(json!({"id": "db", "label": "DB", "kind": "postgres", "hardcoded": ["src/db.ts:3 postgres://u:hunter2@x/db"]}));
        assert!(m.contains("connections[0].hardcoded[0]") && !m.contains("hunter2"), "{m}");
        let m = bad(json!({"id": "db", "label": "DB", "kind": "postgres", "note": "the key is CanaryConnMap7Qz9"}));
        assert!(m.contains("connections[0].note") && !m.contains("Canary"), "{m}");
        assert!(bad(json!({"id": "Main DB", "label": "DB", "kind": "postgres"})).contains("slug"));
        assert!(bad(json!({"id": "", "label": "DB", "kind": "postgres"})).contains("slug"));
        assert!(bad(json!({"id": "db", "label": "", "kind": "postgres"})).contains("label"));
        let m = bad(json!({"id": "db", "label": "DB", "kind": "warehouse"}));
        assert!(m.contains("kafka") && m.contains("clickhouse") && m.contains("other"), "{m}");
        for v in ["src/cfg.ts:4 password = hunter2", "TOKEN=abc", "api_key: x, apikey=1", "admin:hunter2@db.internal:5432", "redis://:pw@cache"] {
            assert!(looks_like_value(v, &held), "{v}");
        }
        for v in ["git@github.com:org/repo", "token is read from TOKEN_FILE", "password: set it in Forge", "mail ops@example.com", "src/a.ts:12"] {
            assert!(!looks_like_value(v, &held), "{v}");
        }
        let m = bad(json!({"id": "db", "label": "DB", "kind": "postgres", "usedIn": ["src/db.ts:3 password=hunter2"]}));
        assert!(m.contains("connections[0].usedIn[0]") && !m.contains("hunter2"), "{m}");
        assert!(bad(json!({"id": "db", "label": "DB", "kind": "postgres", "names": [{"name": "DB_URL", "part": "colour"}]})).contains("part"));
        let two = json!({"connections": [{"id": "db", "label": "A", "kind": "pg"}, {"id": "db", "label": "B", "kind": "pg"}]});
        assert!(check(&svcs, &held, &two).unwrap_err().contains("twice"));
        let many: Vec<Value> = (0..=MAX).map(|i| json!({"id": format!("c{i}"), "label": "x", "kind": "other"})).collect();
        assert!(check(&svcs, &held, &json!({"connections": many})).unwrap_err().contains("too many"));
        assert!(check(&svcs, &held, &json!({})).is_err());
        // Aliases, parts read from the name, unknown services dropped, places capped.
        let places: Vec<String> = (0..20).map(|i| format!("src/f{i}.ts:1")).collect();
        let (c, _) = check(
            &svcs,
            &held,
            &json!({"connections": [{"id": "search", "label": "Search", "kind": "elasticsearch", "names": ["ES_HOST", {"name": "ES_PORT"}, "FORGE_ENV", "1BAD"], "services": ["api", "nope"], "usedIn": places}, {"id": "jobs", "label": "Jobs", "kind": "amqp"}, {"id": "billing", "label": "Billing", "kind": "third-party"}, {"id": "users", "label": "Users", "kind": "grpc"}]}),
        )
        .unwrap();
        assert_eq!(c[0].kind, Kind::Search);
        assert_eq!(c[0].names, vec![("ES_HOST".to_string(), Part::Host), ("ES_PORT".to_string(), Part::Port)]);
        assert_eq!(c[0].services, vec!["api".to_string()]);
        assert_eq!(c[0].used_in.len(), MAX_PLACES);
        assert_eq!((c[1].kind, c[2].kind, c[3].kind), (Kind::Rabbitmq, Kind::Api, Kind::Service));
    }
}
