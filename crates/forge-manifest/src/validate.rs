//! Everything Forge refuses in a setup file (spec section 5), as plain-English problems.

use std::collections::{HashMap, HashSet};

use crate::model::{GIVES_PLACEHOLDERS, Manifest, Map, Override, RECIPES, Safety};
use crate::parse::Problem;
use crate::plan::list;
use crate::shell::{RunKind, classify};

const SECRET_FIX: &str = "Add the name to [secret], set its value in Forge (the window, the phone, or \
`forge env set NAME`), and write `$NAME` here instead.";

struct V<'a> {
    m: &'a Manifest,
    out: Vec<Problem>,
}

impl V<'_> {
    fn add(&mut self, path: &str, message: impl Into<String>, fix: impl Into<String>) {
        let line = self.m.spans.line(path);
        self.out.push(Problem::new(line, path, message, fix));
    }
}

impl Manifest {
    /// Every problem in the file, in file order. Empty when Forge can use it.
    pub fn validate(&self) -> Vec<Problem> {
        let mut v = V { m: self, out: Vec::new() };
        top(&mut v);
        apps_and_jobs(&mut v);
        circles(&mut v);
        resources(&mut v);
        envs(&mut v);
        tunnels(&mut v);
        secrets(&mut v);
        checks(&mut v);
        let mut out = v.out;
        out.sort_by_key(|p| p.line);
        out
    }
}

fn is_slug(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
        && !s.ends_with('-')
}

fn is_entry_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn top(v: &mut V) {
    let m = v.m;
    if !is_slug(&m.name) {
        v.add(
            "name",
            format!("The project name `{}` can only use lower-case letters, digits and dashes.", m.name),
            "Rename it, like `my-shop`.",
        );
    }
    let envs = m.env_names();
    if !envs.iter().any(|e| e == m.default_env()) {
        let msg = if m.default_env.is_some() {
            format!("`default_env` is `{}`, but there is no such environment.", m.default_env())
        } else {
            "There is no `local` environment, and `default_env` does not name another one.".to_string()
        };
        v.add("default_env", msg, format!("Use one of: {}.", list(envs.iter())));
    }
    let kinds: [(&str, Vec<&String>); 6] = [
        ("app", m.app.keys().collect()),
        ("job", m.job.keys().collect()),
        ("resource", m.resource.keys().collect()),
        ("env", m.env.keys().collect()),
        ("tunnel", m.tunnel.keys().collect()),
        ("check", m.check.keys().collect()),
    ];
    for (kind, names) in &kinds {
        for n in names {
            if !is_entry_name(n) {
                v.add(
                    &format!("{kind}.{n}"),
                    format!("The name `{n}` can only use lower-case letters, digits, dashes and underscores."),
                    "Rename it.",
                );
            }
        }
    }
    // An app, job and resource share one name space (`needs` and `[secret].apps` name them).
    let mut seen: HashMap<&str, &str> = HashMap::new();
    for (kind, names) in kinds.iter().take(3) {
        for n in names {
            if let Some(other) = seen.insert(n.as_str(), *kind) {
                v.add(
                    &format!("{kind}.{n}"),
                    format!("`{n}` is both a {other} and a {kind}."),
                    "Give one of them another name.",
                );
            }
        }
    }
}

fn run_line(v: &mut V, path: &str, run: &str) {
    if run.trim().is_empty() {
        v.add(path, "The command is empty.", "Write the command to run, like `npm run dev`.");
        return;
    }
    if let RunKind::NeedsBash(why) = classify(run) {
        v.add(
            path,
            format!("This line needs bash: {why}."),
            "Move it to a script in .forge/scripts/ (ending in .sh) and put the script's path here.",
        );
    }
    // NAME=value inside the line.
    let mut format_hit = false;
    for w in run.split_whitespace() {
        let w = w.trim_matches(|c| c == '"' || c == '\'');
        if let Some((k, val)) = w.split_once('=') {
            let val = val.trim_matches(|c| c == '"' || c == '\'');
            if is_env_name(k) && secret_setting(k) && is_literal_secret(val) {
                v.add(path, format!("This line writes the value of `{k}` into the file."), SECRET_FIX);
                continue;
            }
            format_hit |= looks_secret_value(val);
        }
        format_hit |= looks_secret_value(w);
    }
    if format_hit {
        v.add(path, "This line has what looks like a key or token in it.", SECRET_FIX);
    }
    if url_has_password(run) {
        v.add(path, "This line has an address with a password in it.", SECRET_FIX);
    }
}

fn is_env_name(k: &str) -> bool {
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && !k.as_bytes()[0].is_ascii_digit()
}

/// Names that usually hold something secret: a part like KEY, TOKEN, SECRET, PASSWORD.
pub fn looks_secret_name(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    up.split(['_', '-', '.']).any(|p| {
        matches!(
            p,
            "KEY" | "APIKEY" | "TOKEN" | "SECRET" | "PASSWORD" | "PASSWD" | "PASS" | "PW" | "PRIVATE" | "CREDENTIAL"
                | "CREDENTIALS" | "AUTH" | "DSN"
        )
    }) || up.ends_with("APIKEY")
        || up.ends_with("PASSWORD")
        || up.ends_with("SECRET")
        || up.ends_with("TOKEN")
}

/// Last name parts that say the setting is about a secret, not the secret itself
/// (`AUTH_URL`, `CACHE_KEY_PREFIX`, `POSTGRES_PASSWORD_FILE`, `DB_SECRET_NAME`).
const NOT_SECRET_ENDINGS: &[&str] = &[
    "URL", "URI", "HOST", "HOSTNAME", "PORT", "DOMAIN", "PATH", "FILE", "DIR", "PREFIX", "SUFFIX", "NAME", "REGION",
    "ENDPOINT", "ISSUER", "AUDIENCE", "ENABLED", "DISABLED", "MODE", "TYPE", "PROVIDER", "HEADER", "TTL", "TIMEOUT",
    "LENGTH", "SIZE", "VERSION", "ALGORITHM",
];

/// [`looks_secret_name`], minus names that end in a part like `_URL` or `_FILE`.
fn secret_setting(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    let last = up.rsplit(['_', '-', '.']).next().unwrap_or("");
    looks_secret_name(name) && !(up.contains(['_', '-', '.']) && NOT_SECRET_ENDINGS.contains(&last))
}

/// A value in a well-known key or token format, whatever the setting is called: AWS access keys,
/// Stripe, GitHub, GitLab, Slack, OpenAI-style `sk-` keys, Google API keys, JSON web tokens and
/// PEM private keys.
pub fn looks_secret_value(val: &str) -> bool {
    let t = val.trim();
    if t.contains("-----BEGIN") && t.contains("PRIVATE KEY") {
        return true;
    }
    let token_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    for (prefix, min) in [
        ("sk_live_", 16),
        ("rk_live_", 16),
        ("sk_test_", 16),
        ("sk-", 20),
        ("ghp_", 30),
        ("gho_", 30),
        ("ghs_", 30),
        ("ghu_", 30),
        ("github_pat_", 30),
        ("glpat-", 20),
        ("xoxb-", 20),
        ("xoxp-", 20),
        ("xoxa-", 20),
        ("AIza", 30),
        ("npm_", 30),
    ] {
        if t.len() >= min && t.starts_with(prefix) && t.chars().all(token_char) {
            return true;
        }
    }
    if t.len() == 20
        && (t.starts_with("AKIA") || t.starts_with("ASIA"))
        && t.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return true;
    }
    // JSON web token: three base64url parts, the first a JSON object (`eyJ`).
    let parts: Vec<&str> = t.split('.').collect();
    parts.len() == 3
        && t.len() >= 30
        && parts[0].starts_with("eyJ")
        && parts.iter().all(|p| !p.is_empty() && p.chars().all(token_char))
}

/// A value that is written out (not empty, not a `$NAME` / `${NAME}` reference, not a plain flag or number).
fn is_literal_secret(val: &str) -> bool {
    let t = val.trim();
    if t.is_empty() || t.starts_with('$') || t.starts_with('{') {
        return false;
    }
    if matches!(t.to_ascii_lowercase().as_str(), "true" | "false" | "yes" | "no" | "on" | "off" | "none" | "generate") {
        return false;
    }
    t.parse::<f64>().is_err()
}

/// `scheme://user:password@host` with the password written out. The password may hold `/`, `#`,
/// `?` or only digits; `host:port/path@x` (an `@` in the path) is not a password.
pub fn url_has_password(s: &str) -> bool {
    let mut rest = s;
    while let Some(i) = rest.find("://") {
        let after = &rest[i + 3..];
        let end = after.find([' ', '\t', '\n', '"', '\'']).unwrap_or(after.len());
        let token = &after[..end];
        if let Some(colon) = token.find(':')
            && let Some(at) = token.rfind('@')
            && colon < at
            && !token[..colon].contains(['/', '?', '#', '@'])
        {
            let pass = &token[colon + 1..at];
            let digits = pass.bytes().take_while(u8::is_ascii_digit).count();
            let port_then_path = digits > 0 && matches!(pass.as_bytes().get(digits), Some(b'/' | b'?' | b'#'));
            if !pass.is_empty() && !pass.starts_with('$') && !pass.starts_with('{') && !port_then_path {
                return true;
            }
        }
        rest = after;
    }
    false
}

fn values(v: &mut V, path: &str, vals: &Map<String>) {
    for (k, val) in vals {
        let p = format!("{path}.{k}");
        if v.m.secret.contains_key(k) {
            v.add(
                &p,
                format!("`{k}` is listed in [secret], so its value can't also be written here."),
                "Remove it from `values`; Forge gives the hidden value to the app.",
            );
        } else if secret_setting(k) && is_literal_secret(val) {
            v.add(&p, format!("`{k}` looks like a secret, and its value is written in the file."), SECRET_FIX);
        } else if url_has_password(val) {
            v.add(&p, format!("`{k}` is an address with a password in it."), SECRET_FIX);
        } else if looks_secret_value(val) {
            v.add(&p, format!("`{k}` holds what looks like a key or token."), SECRET_FIX);
        }
    }
}

fn limits(v: &mut V, path: &str, l: &Option<crate::model::Limits>) {
    let Some(l) = l else { return };
    if let Some(c) = l.cpus
        && c <= 0.0 {
            v.add(&format!("{path}.cpus"), "`cpus` must be more than 0.", "Use a number like 1 or 2.");
        }
    if let Some(mem) = &l.memory {
        let t = mem.trim().to_ascii_lowercase();
        let t = t.strip_suffix('b').unwrap_or(&t);
        let num = t.trim_end_matches(['k', 'm', 'g', 't']);
        let unit_ok = t.len() - num.len() <= 1;
        if num.is_empty() || num.parse::<f64>().is_err() || !unit_ok {
            v.add(
                &format!("{path}.memory"),
                format!("`memory = \"{mem}\"` is not a size Forge understands."),
                "Use a size like \"512m\" or \"4g\".",
            );
        }
    }
}

fn env_list(v: &mut V, path: &str, envs: &Option<Vec<String>>) {
    let Some(envs) = envs else { return };
    let known = v.m.env_names();
    for (i, e) in envs.iter().enumerate() {
        if !known.contains(e) {
            v.add(
                &format!("{path}[{i}]"),
                format!("There is no environment called `{e}`."),
                format!("Use one of: {}.", list(known.iter())),
            );
        }
    }
}

fn needs(v: &mut V, path: &str, owner: &str, needs: &[String]) {
    for (i, n) in needs.iter().enumerate() {
        let p = format!("{path}[{i}]");
        if n == owner {
            v.add(&p, format!("`{owner}` needs itself."), "Remove it from `needs`.");
        } else if v.m.job.contains_key(n) {
            v.add(
                &p,
                format!("`{n}` is a job; `needs` can only name apps and resources."),
                format!("Put `{n}` in an environment's `before` list instead."),
            );
        } else if !v.m.app.contains_key(n) && !v.m.resource.contains_key(n) {
            let mut all: Vec<&String> = v.m.app.keys().filter(|a| *a != owner).collect();
            all.extend(v.m.resource.keys());
            v.add(&p, format!("`{n}` is not an app or resource in this file."), format!("Use one of: {}.", list(all)));
        }
    }
}

fn apps_and_jobs(v: &mut V) {
    let m = v.m;
    let mut opens = 0;
    for (name, a) in &m.app {
        let base = format!("app.{name}");
        run_line(v, &format!("{base}.run"), &a.run);
        if a.port == Some(0) {
            v.add(&format!("{base}.port"), "Port 0 is not a port an app can listen on.", "Use a number from 1 to 65535.");
        }
        if a.open {
            opens += 1;
            if opens > 1 {
                v.add(
                    &format!("{base}.open"),
                    format!("More than one app has `open = true` (`{name}` and `{}`).", m.open_app().unwrap_or("")),
                    "Keep `open = true` on the one app a person opens in a browser.",
                );
            }
            if a.port.is_none() {
                v.add(&format!("{base}.open"), format!("`{name}` has `open = true` but no `port`."), "Add the port it listens on.");
            }
        }
        if let Some(h) = &a.health {
            if !h.starts_with('/') {
                v.add(&format!("{base}.health"), "`health` must be a path starting with `/`.", "Use a path like \"/health\".");
            }
            if a.port.is_none() {
                v.add(&format!("{base}.health"), format!("`{name}` has a `health` path but no `port`."), "Add the port it listens on.");
            }
        }
        needs(v, &format!("{base}.needs"), name, &a.needs);
        limits(v, &format!("{base}.limits"), &a.limits);
        container_keys(v, &base, a.runner, &a.image, &a.dockerfile);
        values(v, &format!("{base}.values"), &a.values);
        env_list(v, &format!("{base}.envs"), &a.envs);
    }
    for (name, j) in &m.job {
        let base = format!("job.{name}");
        run_line(v, &format!("{base}.run"), &j.run);
        needs(v, &format!("{base}.needs"), name, &j.needs);
        limits(v, &format!("{base}.limits"), &j.limits);
        container_keys(v, &base, j.runner, &j.image, &j.dockerfile);
        values(v, &format!("{base}.values"), &j.values);
        env_list(v, &format!("{base}.envs"), &j.envs);
        if j.timeout_seconds == Some(0) {
            v.add(&format!("{base}.timeout_seconds"), "`timeout_seconds` must be more than 0.", "Remove it, or use a number of seconds.");
        }
    }
}

fn container_keys(v: &mut V, base: &str, runner: crate::model::Runner, image: &Option<String>, dockerfile: &Option<String>) {
    if runner.is_host() {
        for (k, set) in [("image", image.is_some()), ("dockerfile", dockerfile.is_some())] {
            if set {
                v.add(
                    &format!("{base}.{k}"),
                    format!("`{k}` is only used when `runner = \"container\"`."),
                    "Add `runner = \"container\"`, or remove it.",
                );
            }
        }
    } else if image.is_some() && dockerfile.is_some() {
        v.add(&format!("{base}.dockerfile"), "Set `image` or `dockerfile`, not both.", "Remove one of them.");
    }
}

fn circles(v: &mut V) {
    // Depth-first search over app -> app needs. Report each circle once.
    let m = v.m;
    let mut state: HashMap<&str, u8> = HashMap::new(); // 1 = on path, 2 = done
    let mut reported: HashSet<Vec<String>> = HashSet::new();
    fn dfs<'a>(
        m: &'a Manifest,
        n: &'a str,
        path: &mut Vec<&'a str>,
        state: &mut HashMap<&'a str, u8>,
        found: &mut Vec<Vec<String>>,
    ) {
        state.insert(n, 1);
        path.push(n);
        for d in &m.app[n].needs {
            if !m.app.contains_key(d) || d == n {
                continue;
            }
            match state.get(d.as_str()) {
                Some(1) => {
                    let i = path.iter().position(|p| *p == d.as_str()).unwrap_or(0);
                    found.push(path[i..].iter().map(|s| s.to_string()).collect());
                }
                Some(_) => {}
                None => dfs(m, d, path, state, found),
            }
        }
        path.pop();
        state.insert(n, 2);
    }
    let mut found = Vec::new();
    for n in m.app.keys() {
        if !state.contains_key(n.as_str()) {
            dfs(m, n, &mut Vec::new(), &mut state, &mut found);
        }
    }
    for c in found {
        let mut key = c.clone();
        key.sort();
        if reported.insert(key) {
            let mut shown = c.clone();
            shown.push(c[0].clone());
            v.add(
                &format!("app.{}.needs", c[0]),
                format!("These apps need each other in a circle: {}.", shown.join(" → ")),
                "Remove one of the names from `needs` so one app can start first.",
            );
        }
    }
}

fn resources(v: &mut V) {
    for (name, r) in &v.m.resource {
        let base = format!("resource.{name}");
        match (&r.use_, &r.compose) {
            (Some(_), Some(_)) => v.add(&base, format!("`{name}` has both `use` and `compose`."), "Keep one: a built-in recipe (`use`) or your own service (`compose`)."),
            (None, None) => v.add(
                &base,
                format!("`{name}` says neither what to run (`use`) nor which service (`compose`)."),
                "Add `use = \"postgres@17\"` (a built-in recipe) or `compose = \"<service in .forge/compose.yaml>\"`.",
            ),
            _ => {}
        }
        if let Some((recipe, version)) = r.recipe() {
            if !RECIPES.contains(&recipe) {
                v.add(
                    &format!("{base}.use"),
                    format!("Forge has no recipe called `{recipe}`."),
                    format!("Use one of: {}; or run your own with `compose`.", RECIPES.join(", ")),
                );
            }
            if version == Some("") {
                v.add(&format!("{base}.use"), "The version after `@` is empty.", "Write a version like `postgres@17`, or leave out `@`.");
            }
            if !r.buckets.is_empty() && recipe != "s3" {
                v.add(&format!("{base}.buckets"), "`buckets` only works with the `s3` recipe.", "Remove `buckets`.");
            }
        }
        for (k, tmpl) in &r.gives {
            let p = format!("{base}.gives.{k}");
            let mut rest = tmpl.as_str();
            while let Some(i) = rest.find('{') {
                let after = &rest[i + 1..];
                let Some(j) = after.find('}') else { break };
                let ph = &after[..j];
                if !GIVES_PLACEHOLDERS.contains(&ph) {
                    v.add(
                        &p,
                        format!("`{{{ph}}}` is not something a resource can give."),
                        format!("Use {}.", GIVES_PLACEHOLDERS.iter().map(|x| format!("{{{x}}}")).collect::<Vec<_>>().join(" ")),
                    );
                }
                rest = &after[j + 1..];
            }
            if url_has_password(tmpl) {
                v.add(&p, format!("`{k}` has a password written in it."), "Use `{password}` (Forge fills it) or `$NAME`.");
            }
        }
    }
}

fn overrides(v: &mut V, env: &str, kind: &str, items: &Map<Override>) {
    for (name, o) in items {
        let base = format!("env.{env}.{kind}.{name}");
        let exists = if kind == "app" { v.m.app.contains_key(name) } else { v.m.job.contains_key(name) };
        if !exists {
            v.add(&base, format!("`{env}` changes the {kind} `{name}`, but there is no such {kind}."), "Fix the name or remove the line.");
            continue;
        }
        if let Some(r) = &o.run {
            run_line(v, &format!("{base}.run"), r);
        }
        if o.port == Some(0) {
            v.add(&format!("{base}.port"), "Port 0 is not a port an app can listen on.", "Use a number from 1 to 65535.");
        }
        if let Some(n) = &o.needs {
            needs(v, &format!("{base}.needs"), name, n);
        }
        limits(v, &format!("{base}.limits"), &o.limits);
        values(v, &format!("{base}.values"), &o.values);
    }
}

fn envs(v: &mut V) {
    let m = v.m;
    for (name, e) in &m.env {
        let base = format!("env.{name}");
        let safety = m.safety(name);
        if safety != Safety::Local {
            let label = safety.label();
            if !e.resources.is_empty() {
                v.add(
                    &format!("{base}.resources"),
                    format!("`{name}` is a {label} environment, so Forge can't run containers for it."),
                    "Reach the real services with [secret] names and tunnels, or set `safety = \"local\"` if it is only on this computer.",
                );
            }
            if !e.before.is_empty() {
                v.add(
                    &format!("{base}.before"),
                    format!("`{name}` is a {label} environment, so steps before start (like seeds) never run there."),
                    "Remove `before`, or run the job yourself with its Run button.",
                );
            }
        }
        for (i, r) in e.resources.iter().enumerate() {
            if !m.resource.contains_key(r) {
                v.add(&format!("{base}.resources[{i}]"), format!("There is no resource called `{r}`."), format!("Use one of: {}.", list(m.resource.keys())));
            }
        }
        for (i, j) in e.before.iter().enumerate() {
            let p = format!("{base}.before[{i}]");
            if !m.job.contains_key(j) {
                let fix = if m.app.contains_key(j) {
                    format!("`{j}` is an app; `before` only takes jobs.")
                } else {
                    format!("Use one of: {}.", list(m.job.keys()))
                };
                v.add(&p, format!("There is no job called `{j}`."), fix);
            } else if !m.job_in_env(j, name) {
                v.add(&p, format!("The job `{j}` is not part of `{name}` (see its `envs`)."), "Add the environment to the job's `envs`, or remove it here.");
            }
        }
        for (i, t) in e.tunnels.iter().enumerate() {
            if !m.tunnel.contains_key(t) {
                v.add(&format!("{base}.tunnels[{i}]"), format!("There is no tunnel called `{t}`."), format!("Use one of: {}.", list(m.tunnel.keys())));
            }
        }
        values(v, &format!("{base}.values"), &e.values);
        overrides(v, name, "app", &e.app);
        overrides(v, name, "job", &e.job);
    }
    // Per environment (including the implicit `local`): ports and resources apps need.
    for env in m.env_names() {
        let Some(e) = m.env_or_implicit(&env) else { continue };
        let safety = m.safety(&env);
        let mut ports: HashMap<u16, String> = HashMap::new();
        for (name, a) in &m.app {
            if !m.app_in_env(name, &env) {
                continue;
            }
            let o = e.app.get(name);
            let port = o.and_then(|o| o.port).or(a.port);
            let port_path = if o.and_then(|o| o.port).is_some() { format!("env.{env}.app.{name}.port") } else { format!("app.{name}.port") };
            if let Some(p) = port
                && let Some(other) = ports.insert(p, name.clone()) {
                    v.add(
                        &port_path,
                        format!("`{other}` and `{name}` both use port {p} in `{env}`."),
                        "Give one of them another port (or a per-environment `port`).",
                    );
                }
            let ns = o.and_then(|o| o.needs.clone()).unwrap_or_else(|| a.needs.clone());
            for n in &ns {
                if m.app.contains_key(n) && !m.app_in_env(n, &env) {
                    v.add(&format!("app.{name}.needs"), format!("`{name}` needs `{n}`, but `{n}` is not part of `{env}`."), format!("Add `{env}` to `{n}`'s `envs`."));
                }
                if safety == Safety::Local && m.resource.contains_key(n) && !e.resources.contains(n) {
                    v.add(
                        &format!("app.{name}.needs"),
                        format!("`{name}` needs `{n}`, but `{env}` does not start it."),
                        format!("Add `{n}` to `resources` in [env.{env}]."),
                    );
                }
            }
        }
        for t in &e.tunnels {
            if let Some(tun) = m.tunnel.get(t) {
                let p = tun.local_port();
                if let Some(other) = ports.insert(p, t.clone()) {
                    v.add(
                        &format!("tunnel.{t}"),
                        format!("`{other}` and the tunnel `{t}` both use port {p} in `{env}`."),
                        "Set another `local_port` on the tunnel.",
                    );
                }
            }
        }
    }
}

fn tunnels(v: &mut V) {
    for (name, t) in &v.m.tunnel {
        let base = format!("tunnel.{name}");
        if t.kind != "aws-ssm" {
            v.add(&format!("{base}.kind"), format!("Forge can't open a tunnel of kind `{}`.", t.kind), "Use `kind = \"aws-ssm\"`.");
        }
        if t.via.trim().is_empty() {
            v.add(&format!("{base}.via"), "`via` is empty.", "Name the server that can reach it (the window has a picker).");
        }
        if t.host.trim().is_empty() {
            v.add(&format!("{base}.host"), "`host` is empty.", "Write the address, or `$NAME` to take it from a setting.");
        }
        if t.port == 0 || t.local_port == Some(0) {
            v.add(&base, "Port 0 is not a port.", "Use a number from 1 to 65535.");
        }
    }
}

fn secrets(v: &mut V) {
    let m = v.m;
    for (name, s) in &m.secret {
        let base = format!("secret.{name}");
        if !is_env_name(name) {
            v.add(&base, format!("`{name}` can't be a setting name."), "Use letters, digits and underscores, like `OPENAI_API_KEY`.");
        }
        for (i, a) in s.apps.iter().enumerate() {
            if !m.app.contains_key(a) && !m.job.contains_key(a) {
                v.add(&format!("{base}.apps[{i}]"), format!("There is no app or job called `{a}`."), format!("Use one of: {}.", list(m.app.keys().chain(m.job.keys()))));
            }
        }
        if let Some(l) = &s.local
            && l != "generate" {
                v.add(&format!("{base}.local"), "`local` can only be \"generate\" (a value is never written in this file).", "Use `local = \"generate\"` or remove it.");
            }
    }
}

fn checks(v: &mut V) {
    let m = v.m;
    for (name, c) in &m.check {
        let base = format!("check.{name}");
        if c.needs_tool.is_none() && c.run.is_none() {
            v.add(&base, format!("The check `{name}` does nothing."), "Add `needs_tool = \"node>=20\"` or `run = \"...\"`.");
        }
        if let Some(r) = &c.run {
            run_line(v, &format!("{base}.run"), r);
        }
        if let Some(a) = &c.after {
            if !m.app.contains_key(a) {
                v.add(&format!("{base}.after"), format!("There is no app called `{a}`."), format!("Use one of: {}.", list(m.app.keys())));
            }
            if c.before {
                v.add(&base, "A check runs either `before = true` or `after` an app, not both.", "Remove one of them.");
            }
        }
        if let Some(t) = &c.needs_tool {
            let tool = t.split(['>', '<', '=', ' ']).next().unwrap_or("");
            if tool.is_empty() {
                v.add(&format!("{base}.needs_tool"), format!("`{t}` does not name a tool."), "Write it like \"node>=20\".");
            }
        }
    }
}
