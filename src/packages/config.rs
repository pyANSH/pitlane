//! Package config files (PLAN-v5 §0.4): Markdown with YAML front matter. Global at `<data>/packages/<name>.md`, per
//! project at `<repo>/.forge/<name>.md` (committable). The front matter is validated against the package's schema;
//! a value that looks like a secret is refused anywhere in it (only vault names, in `secrets:`). The body (setup
//! brief, log) is kept as written.

use super::frontmatter::{self, Doc};
use super::{Field, Kind, Package, STATUSES};
use crate::engine::Engine;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

pub fn global_path(e: &Engine, name: &str) -> PathBuf {
    e.data.join("packages").join(format!("{name}.md"))
}

pub fn project_path(repo: &Path, name: &str) -> PathBuf {
    repo.join(".forge").join(format!("{name}.md"))
}

/// The file, or None when there is none.
pub fn read(path: &Path) -> Result<Option<Doc>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => frontmatter::parse_doc(&t).map(Some).map_err(|x| format!("{}: {x}", path.display())),
        Err(x) if x.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(x) => Err(format!("{}: {x}", path.display())),
    }
}

/// Validates and writes (through a temporary file, so a crash never leaves half a file).
pub fn write(path: &Path, p: &dyn Package, doc: &Doc) -> Result<(), String> {
    validate(p, &doc.front).map_err(|x| x.join("; "))?;
    let mut doc = doc.clone();
    doc.front.retain(|k, _| !retired(p).contains(&k.as_str()));
    let doc = &doc;
    let order: Vec<&str> = p.config().iter().map(|f| f.key).collect();
    let text = frontmatter::write_doc(doc, &order);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|x| format!("{}: {x}", d.display()))?;
    }
    let tmp = path.with_extension("md.tmp");
    std::fs::write(&tmp, text).map_err(|x| format!("{}: {x}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|x| format!("{}: {x}", path.display()))
}

/// A new file: the defaults with `status`, and `body`.
pub fn write_new(path: &Path, p: &dyn Package, status: &str, body: &str) -> Result<(), String> {
    write(path, p, &Doc { front: defaults(p, status), body: body.to_string() })
}

/// `package`, `version`, `status` and every key's default.
pub fn defaults(p: &dyn Package, status: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("package".into(), json!(p.name()));
    m.insert("version".into(), json!(p.version()));
    m.insert("status".into(), json!(status));
    for f in p.config() {
        let v = if f.default.is_empty() { default_of(f.kind) } else { frontmatter::parse_inline(f.default).unwrap_or(Value::Null) };
        m.insert(f.key.into(), v);
    }
    m
}

fn default_of(k: Kind) -> Value {
    match k {
        Kind::List | Kind::Secrets => json!([]),
        Kind::Map => json!({}),
        _ => Value::Null,
    }
}

/// The body of a new config file: title, summary, the setup brief when `with_brief` (and the package has one), and
/// an empty log.
pub fn body_for(p: &dyn Package, with_brief: bool) -> String {
    let mut s = format!("# {}\n\n{}\n", p.title(), p.summary());
    if with_brief && !p.setup_brief().trim().is_empty() {
        s.push_str(&format!("\n## Setup brief\n\n{}\n", p.setup_brief().trim_end()));
    }
    s.push_str(&format!("\n## Log\n\n- {} installed by Forge.\n", today()));
    s
}

/// The setup brief as handed to an agent (or shown to the person): the package, where its config lives, the brief.
pub fn brief_text(p: &dyn Package, project: Option<&crate::store::Project>) -> String {
    let mut s = format!("Set up the Forge package `{}` ({}).\n\n", p.name(), p.title());
    if let Some(pr) = project {
        s.push_str(&format!("Project: {} ({}). Its config: {}.\n", pr.name, pr.id, project_path(Path::new(&pr.path), p.name()).display()));
    }
    s.push_str(&format!(
        "Read package_doc {{name: \"{}\"}} first. Ask the person for anything only they know; secrets go through set_env_from_user, never chat. Save what you set with package_config_set {{name: \"{}\", values, log}} and finish with done: true.\n\n",
        p.name(),
        p.name()
    ));
    s.push_str(p.setup_brief().trim_end());
    s.push('\n');
    s
}

/// Adds `- <date> <line>` under `## Log` (made at the end when missing).
/// The newest line of a config's `## Log` (without its "- " and date), e.g. what an agent stopped on.
pub fn last_log(doc: &Doc) -> Option<String> {
    let i = doc.body.find("\n## Log")?;
    let rest = &doc.body[i + 7..];
    let end = rest.find("\n## ").unwrap_or(rest.len());
    let line = rest[..end].lines().map(str::trim).rfind(|l| l.starts_with("- "))?;
    let t = line.trim_start_matches("- ");
    // "2026-12-13 text": drop the date.
    Some(match t.split_once(' ') {
        Some((d, r)) if d.len() == 10 && d.chars().filter(|c| *c == '-').count() == 2 => r.to_string(),
        _ => t.to_string(),
    })
}

pub fn log_line(doc: &mut Doc, line: &str) {
    let entry = format!("- {} {}\n", today(), line.trim());
    match doc.body.find("\n## Log") {
        Some(i) => {
            // The end of the Log section: the next `## ` heading, or the end.
            let after = i + 1;
            let end = doc.body[after + 6..].find("\n## ").map(|x| after + 6 + x + 1).unwrap_or(doc.body.len());
            let mut at = end;
            if !doc.body[..at].ends_with('\n') {
                doc.body.insert(at, '\n');
                at += 1;
            }
            doc.body.insert_str(at, &entry);
        }
        None => {
            if !doc.body.is_empty() && !doc.body.ends_with('\n') {
                doc.body.push('\n');
            }
            doc.body.push_str(&format!("\n## Log\n\n{entry}"));
        }
    }
}

/// Every problem with a front matter, as sentences; Ok when there is none.
/// Settings an older version of a package had and this one dropped: an old config file with them stays valid, and
/// the next write leaves them out.
pub fn retired(p: &dyn Package) -> &'static [&'static str] {
    match p.name() {
        "phone" => super::phone::RETIRED,
        _ => &[],
    }
}

pub fn validate(p: &dyn Package, front: &Map<String, Value>) -> Result<(), Vec<String>> {
    let mut bad = vec![];
    match front.get("package").and_then(|v| v.as_str()) {
        Some(n) if n == p.name() => {}
        _ => bad.push(format!("`package` must be {}", p.name())),
    }
    if !front.get("version").is_some_and(|v| v.is_u64()) {
        bad.push("`version` must be a whole number".into());
    }
    match front.get("status").and_then(|v| v.as_str()) {
        Some(s) if STATUSES.contains(&s) => {}
        _ => bad.push(format!("`status` must be one of {}", STATUSES.join(", "))),
    }
    for (k, v) in front {
        if matches!(k.as_str(), "package" | "version" | "status") || retired(p).contains(&k.as_str()) {
            continue;
        }
        let Some(f) = p.config().iter().find(|f| f.key == k) else {
            let known: Vec<&str> = p.config().iter().map(|f| f.key).collect();
            bad.push(format!("`{k}` is not a setting of {} (its settings: {}); notes go in the body", p.name(), if known.is_empty() { "none".into() } else { known.join(", ") }));
            continue;
        };
        if let Some(m) = type_problem(f, v) {
            bad.push(m);
        }
    }
    // Secret values, anywhere (the `secrets` list holds names, checked by its type).
    secret_scan("", &Value::Object(front.clone()), &mut bad);
    if bad.is_empty() { Ok(()) } else { Err(bad) }
}

fn type_problem(f: &Field, v: &Value) -> Option<String> {
    if v.is_null() {
        return None;
    }
    let k = f.key;
    let ok = match f.kind {
        Kind::Text => v.is_string(),
        Kind::Int => v.is_i64() || v.is_u64(),
        Kind::Bool => v.is_boolean(),
        Kind::List => v.as_array().is_some_and(|a| a.iter().all(|x| !x.is_array() && !x.is_object())),
        Kind::Map => v.is_object(),
        Kind::OneOf(words) => {
            if v.as_str().is_some_and(|s| words.contains(&s)) {
                true
            } else {
                return Some(format!("`{k}` must be one of {}", words.join(", ")));
            }
        }
        Kind::Secrets => {
            let Some(a) = v.as_array() else { return Some(format!("`{k}` must be a list of vault names")) };
            if let Some(x) = a.iter().find(|x| !x.as_str().is_some_and(vault_name)) {
                return Some(format!("`{k}` holds vault names only (like GITHUB_TOKEN), never values; `{}` is not a name", short(x)));
            }
            true
        }
    };
    (!ok).then(|| format!("`{k}` must be {}", kind_word(f.kind)))
}

pub fn kind_word(k: Kind) -> &'static str {
    match k {
        Kind::Text => "text",
        Kind::Int => "a whole number",
        Kind::Bool => "true or false",
        Kind::List => "a list",
        Kind::Map => "a map",
        Kind::OneOf(_) => "one of the listed words",
        Kind::Secrets => "a list of vault names",
    }
}

/// An env var / vault name: `GITHUB_TOKEN`, `stripe_key`.
pub fn vault_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn short(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    // Never echo what may be a secret in full.
    if s.chars().count() > 6 { format!("{}…", s.chars().take(4).collect::<String>()) } else { s }
}

fn secret_scan(key: &str, v: &Value, bad: &mut Vec<String>) {
    match v {
        Value::String(s) if looks_secret(key, s) => bad.push(format!("`{key}` looks like a secret value: config files hold vault names only (put the value in the vault with set_env_from_user, then name it in `secrets`)")),
        Value::Array(a) => a.iter().for_each(|x| secret_scan(key, x, bad)),
        Value::Object(m) => m.iter().for_each(|(k, x)| secret_scan(if key.is_empty() { k } else { key }, x, bad)),
        _ => {}
    }
}

/// Whether a value looks like a secret: a shape that is one wherever it appears (private keys, `user:password@`
/// URLs, known token prefixes, JWTs: what `redact::scrub` hides), a long random-looking token, or any non-name
/// value under a key whose name says secret (`password`, `token`, `api_key`).
pub fn looks_secret(key: &str, v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() {
        return false;
    }
    if crate::redact::scrub(v) != v {
        return true;
    }
    // Under a key that says secret, only a vault name in its usual upper-case form (`STRIPE_KEY`).
    if key != "secrets" && crate::redact::secret_name(key) && !(vault_name(v) && !v.chars().any(|c| c.is_ascii_lowercase())) {
        return true;
    }
    v.split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';')).any(random_token)
}

/// 24+ characters of letters and digits (and `-_+/=.`) with both, mixed case or many digits, and high entropy: an API
/// key or a password, not a word, a path or a version.
fn random_token(w: &str) -> bool {
    if w.len() < 24 || !w.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+' | '/' | '=' | '.')) {
        return false;
    }
    if w.contains("://") || w.starts_with('/') || w.split('/').count() > 3 {
        return false;
    }
    let digits = w.chars().filter(|c| c.is_ascii_digit()).count();
    let upper = w.chars().filter(|c| c.is_ascii_uppercase()).count();
    let lower = w.chars().filter(|c| c.is_ascii_lowercase()).count();
    if digits == 0 || (upper == 0 && lower == 0) {
        return false;
    }
    // A commit sha or a UUID (an id: a project, a workspace) is not a secret on its own.
    if w.len() == 40 && w.chars().all(|c| c.is_ascii_hexdigit()) {
        return false;
    }
    let groups: Vec<usize> = w.split('-').map(str::len).collect();
    if groups == [8, 4, 4, 4, 12] && w.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return false;
    }
    let mut counts = std::collections::HashMap::new();
    for c in w.chars() {
        *counts.entry(c).or_insert(0usize) += 1;
    }
    let n = w.len() as f64;
    let entropy: f64 = counts.values().map(|&k| {
        let p = k as f64 / n;
        -p * p.log2()
    }).sum();
    entropy >= 3.5 && (upper > 0 && lower > 0 || digits * 4 >= w.len())
}

/// The schema as JSON (package_doc, the window): `[{key, type, default, about}]`.
pub fn schema_json(p: &dyn Package) -> Value {
    json!(p.config().iter().map(|f| json!({
        "key": f.key,
        "type": match f.kind { Kind::OneOf(w) => format!("one of {}", w.join(" | ")), k => kind_word(k).to_string() },
        "default": if f.default.is_empty() { default_of(f.kind) } else { frontmatter::parse_inline(f.default).unwrap_or(Value::Null) },
        "about": f.about,
    })).collect::<Vec<_>>())
}

/// `YYYY-MM-DD` (UTC) for log lines.
pub fn today() -> String {
    let days = crate::store::now().div_euclid(86_400_000);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}
