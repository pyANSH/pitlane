//! Writing a tidy, commented `forge.toml` (for `forge init` and the importer).

use std::fmt::Write as _;

use crate::model::{Check, Env, Job, Keep, Limits, Manifest, Map, Override, Resource, Runner, Secret, Tunnel};

/// The setup file for `m`, with a short comment above each part. `parse(to_toml(m)) == m`.
pub fn to_toml(m: &Manifest) -> String {
    let mut o = String::new();
    o.push_str("# Forge setup file: what runs, what it needs, and where.\n");
    o.push_str("# Values of secrets are never written here: list their names under [secret].\n");
    kv(&mut o, "name", &s(&m.name));
    if let Some(d) = &m.default_env {
        kv(&mut o, "default_env", &s(d));
    }
    section(&mut o, "Apps: things that keep running.", "app", &m.app, app);
    section(&mut o, "Jobs: run once and end (seeds, migrations, tests). They never start by themselves.", "job", &m.job, job);
    section(&mut o, "Databases, search, file storage: Forge runs them for you in Docker.", "resource", &m.resource, resource);
    section(&mut o, "Where it runs. Safety is local, shared or production.", "env", &m.env, env);
    section(&mut o, "Private connections: a cloud address on a local port.", "tunnel", &m.tunnel, tunnel);
    if !m.secret.is_empty() {
        o.push_str("\n# Names of hidden values. Set the values in Forge, never here.\n[secret]\n");
        for (k, v) in &m.secret {
            kv(&mut o, &key(k), &secret(v));
        }
    }
    section(&mut o, "Checks before and after start.", "check", &m.check, check);
    o
}

fn section<T>(o: &mut String, comment: &str, kind: &str, items: &Map<T>, body: fn(&mut String, &T)) {
    if items.is_empty() {
        return;
    }
    let _ = write!(o, "\n# {comment}\n");
    for (i, (name, item)) in items.iter().enumerate() {
        if i > 0 {
            o.push('\n');
        }
        let _ = writeln!(o, "[{kind}.{}]", key(name));
        body(o, item);
    }
}

fn kv(o: &mut String, k: &str, v: &str) {
    let _ = writeln!(o, "{k} = {v}");
}

fn opt(o: &mut String, k: &str, v: &Option<String>) {
    if let Some(v) = v {
        kv(o, k, &s(v));
    }
}

fn app(o: &mut String, a: &crate::model::App) {
    opt(o, "dir", &a.dir);
    kv(o, "run", &s(&a.run));
    if let Some(p) = a.port {
        kv(o, "port", &p.to_string());
    }
    if a.open {
        kv(o, "open", "true");
    }
    opt(o, "health", &a.health);
    if !a.needs.is_empty() {
        kv(o, "needs", &arr(&a.needs));
    }
    common(o, &a.limits, a.runner, &a.image, &a.dockerfile, &a.values, &a.envs);
}

fn job(o: &mut String, j: &Job) {
    opt(o, "dir", &j.dir);
    kv(o, "run", &s(&j.run));
    if !j.needs.is_empty() {
        kv(o, "needs", &arr(&j.needs));
    }
    if let Some(t) = j.timeout_seconds {
        kv(o, "timeout_seconds", &t.to_string());
    }
    common(o, &j.limits, j.runner, &j.image, &j.dockerfile, &j.values, &j.envs);
}

fn common(
    o: &mut String,
    limits: &Option<Limits>,
    runner: Runner,
    image: &Option<String>,
    dockerfile: &Option<String>,
    values: &Map<String>,
    envs: &Option<Vec<String>>,
) {
    if let Some(l) = limits {
        kv(o, "limits", &lim(l));
    }
    if runner == Runner::Container {
        kv(o, "runner", "\"container\"");
    }
    opt(o, "image", image);
    opt(o, "dockerfile", dockerfile);
    if !values.is_empty() {
        kv(o, "values", &table(values));
    }
    if let Some(e) = envs {
        kv(o, "envs", &arr(e));
    }
}

fn resource(o: &mut String, r: &Resource) {
    opt(o, "use", &r.use_);
    opt(o, "compose", &r.compose);
    if !r.gives.is_empty() {
        kv(o, "gives", &table(&r.gives));
    }
    if r.keep == Keep::Session {
        kv(o, "keep", "\"session\"");
    }
    if !r.buckets.is_empty() {
        kv(o, "buckets", &arr(&r.buckets));
    }
}

fn env(o: &mut String, e: &Env) {
    if let Some(sf) = e.safety {
        kv(o, "safety", &s(sf.as_str()));
    }
    if !e.resources.is_empty() {
        kv(o, "resources", &arr(&e.resources));
    }
    if !e.before.is_empty() {
        kv(o, "before", &arr(&e.before));
    }
    if let Some(a) = &e.aws {
        let mut parts = Vec::new();
        if let Some(p) = &a.profile {
            parts.push(format!("profile = {}", s(p)));
        }
        if let Some(r) = &a.region {
            parts.push(format!("region = {}", s(r)));
        }
        kv(o, "aws", &format!("{{ {} }}", parts.join(", ")));
    }
    if !e.tunnels.is_empty() {
        kv(o, "tunnels", &arr(&e.tunnels));
    }
    if !e.values.is_empty() {
        kv(o, "values", &table(&e.values));
    }
    for (kind, items) in [("app", &e.app), ("job", &e.job)] {
        for (name, ov) in items {
            overrides(o, &format!("{kind}.{}", key(name)), ov);
        }
    }
}

fn overrides(o: &mut String, prefix: &str, ov: &Override) {
    let mut any = false;
    let mut put = |k: &str, v: String| {
        any = true;
        kv(o, &format!("{prefix}.{k}"), &v);
    };
    if let Some(v) = &ov.dir {
        put("dir", s(v));
    }
    if let Some(v) = &ov.run {
        put("run", s(v));
    }
    if let Some(v) = ov.port {
        put("port", v.to_string());
    }
    if let Some(v) = &ov.health {
        put("health", s(v));
    }
    if let Some(v) = &ov.needs {
        put("needs", arr(v));
    }
    if let Some(v) = &ov.limits {
        put("limits", lim(v));
    }
    if !ov.values.is_empty() {
        put("values", table(&ov.values));
    }
    if !any {
        // An empty change still names the app, so it round-trips.
        kv(o, prefix, "{}");
    }
}

fn tunnel(o: &mut String, t: &Tunnel) {
    kv(o, "kind", &s(&t.kind));
    kv(o, "via", &s(&t.via));
    kv(o, "host", &s(&t.host));
    kv(o, "port", &t.port.to_string());
    if let Some(p) = t.local_port {
        kv(o, "local_port", &p.to_string());
    }
}

fn secret(x: &Secret) -> String {
    let mut parts = Vec::new();
    if !x.apps.is_empty() {
        parts.push(format!("apps = {}", arr(&x.apps)));
    }
    if x.required {
        parts.push("required = true".to_string());
    }
    if let Some(n) = &x.note {
        parts.push(format!("note = {}", s(n)));
    }
    if let Some(l) = &x.local {
        parts.push(format!("local = {}", s(l)));
    }
    if parts.is_empty() { "{}".to_string() } else { format!("{{ {} }}", parts.join(", ")) }
}

fn check(o: &mut String, c: &Check) {
    if c.before {
        kv(o, "before", "true");
    }
    opt(o, "after", &c.after);
    opt(o, "needs_tool", &c.needs_tool);
    opt(o, "run", &c.run);
}

fn lim(l: &Limits) -> String {
    let mut parts = Vec::new();
    if let Some(c) = l.cpus {
        parts.push(format!("cpus = {}", num(c)));
    }
    if let Some(m) = &l.memory {
        parts.push(format!("memory = {}", s(m)));
    }
    if parts.is_empty() { "{}".to_string() } else { format!("{{ {} }}", parts.join(", ")) }
}

fn num(f: f64) -> String {
    if f.fract() == 0.0 && f.abs() < 1e15 { format!("{}", f as i64) } else { format!("{f}") }
}

fn table(m: &Map<String>) -> String {
    let parts: Vec<String> = m.iter().map(|(k, v)| format!("{} = {}", key(k), s(v))).collect();
    format!("{{ {} }}", parts.join(", "))
}

fn arr(v: &[String]) -> String {
    let parts: Vec<String> = v.iter().map(|x| s(x)).collect();
    format!("[{}]", parts.join(", "))
}

/// A bare key when TOML allows it, otherwise a quoted one.
fn key(k: &str) -> String {
    if !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { k.to_string() } else { s(k) }
}

/// A TOML basic string.
fn s(v: &str) -> String {
    let mut out = String::with_capacity(v.len() + 2);
    out.push('"');
    for c in v.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
