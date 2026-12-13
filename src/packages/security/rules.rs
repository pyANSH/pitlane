//! The secret rules: gitleaks-style, written here (no regex crate). Three kinds of rule:
//!
//! - **Known shapes**: a fixed prefix and a body of known characters and length (`ghp_` + 36, `AKIA` + 16, ...).
//! - **Blocks and URLs**: private key blocks (a `-----BEGIN ... PRIVATE KEY-----` line followed by key text), JWTs,
//!   `scheme://user:password@host` URLs.
//! - **Assignments**: `NAME = "value"` / `name: value` where the name says secret (`password`, `api_key`, `token`...)
//!   and the value is not a placeholder, an env reference or a word: long and random enough (Shannon entropy).
//!
//! A line with `forge:allow` or `gitleaks:allow` is skipped. A finding never carries the value: only its rule, where
//! it is, a masked preview (a few leading characters and the length) and a fingerprint (a hash of rule, path and
//! value) that the ignore list keeps.

use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn parse(s: &str) -> Option<Severity> {
        Some(match s {
            "low" => Severity::Low,
            "medium" => Severity::Medium,
            "high" => Severity::High,
            "critical" => Severity::Critical,
            _ => return None,
        })
    }
}

/// One thing a check found. Never a secret value.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Finding {
    /// The check: `secrets`, `history`, `dotenv`, `config`, `dependencies`, `ports`, `images`.
    pub check: String,
    /// The rule inside the check (`github-token`, `bound-to-all`, `GHSA-...`).
    pub rule: String,
    pub severity: Severity,
    /// What it is, in words.
    pub title: String,
    /// Where: a path in the project (`src/app.ts`, `src/app.ts@1a2b3c4` in history), a service, a container.
    pub path: String,
    /// 1-based line, 0 for the whole file or thing.
    pub line: usize,
    /// More words: the masked preview, the version that fixes it, the address it listens on.
    pub detail: String,
    /// Stable id of this finding (rule, path, value): what the ignore list keeps.
    pub fingerprint: String,
    /// What the window offers for it (`move-to-vault`), if anything.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl Finding {
    /// `key`: what makes it this finding beyond check, rule and path (a hash of the value, a package version).
    #[allow(clippy::too_many_arguments)]
    pub fn new(check: &str, rule: &str, severity: Severity, title: impl Into<String>, path: &str, line: usize, detail: impl Into<String>, key: &str) -> Finding {
        Finding { check: check.into(), rule: rule.into(), severity, title: title.into(), path: path.into(), line, detail: detail.into(), fingerprint: fingerprint(&[check, rule, path, key]), fix: None }
    }
    pub fn with_fix(mut self, fix: &str) -> Finding {
        self.fix = Some(fix.into());
        self
    }
}

/// 16 hex characters of SHA-256 over the parts.
pub fn fingerprint(parts: &[&str]) -> String {
    let joined = parts.join("\u{1f}");
    hex(&crate::hash::sha256(joined.as_bytes()))[..16].to_string()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A preview that shows what kind of value it is, never the value: a few leading characters and the length.
pub fn mask(v: &str) -> String {
    let n = v.chars().count();
    let show = (n / 5).min(4);
    let head: String = v.chars().take(show).collect();
    format!("{head}… ({n} characters)")
}

/// Shannon entropy in bits per character.
pub fn entropy(s: &str) -> f64 {
    if s.is_empty() {
        return 0.0;
    }
    let mut counts = std::collections::HashMap::new();
    for c in s.chars() {
        *counts.entry(c).or_insert(0usize) += 1;
    }
    let n = s.chars().count() as f64;
    counts
        .values()
        .map(|&k| {
            let p = k as f64 / n;
            -p * p.log2()
        })
        .sum()
}

// known shapes ---------------------------------------------------------------------------------------------------------

struct Shape {
    id: &'static str,
    title: &'static str,
    prefixes: &'static [&'static str],
    body: fn(u8) -> bool,
    min: usize,
    max: usize,
    severity: Severity,
}

fn alnum(c: u8) -> bool {
    c.is_ascii_alphanumeric()
}
fn alnum_us(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}
fn alnum_dash(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-' || c == b'_'
}
fn upper_digit(c: u8) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}
fn hexdig(c: u8) -> bool {
    c.is_ascii_hexdigit()
}
fn sendgrid(c: u8) -> bool {
    alnum_dash(c) || c == b'.'
}
fn path_chars(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'/'
}

const SHAPES: &[Shape] = &[
    Shape { id: "aws-access-key", title: "AWS access key", prefixes: &["AKIA", "ASIA", "ABIA", "ACCA"], body: upper_digit, min: 16, max: 16, severity: Severity::Critical },
    Shape { id: "github-token", title: "GitHub token", prefixes: &["ghp_", "gho_", "ghu_", "ghs_", "ghr_"], body: alnum, min: 36, max: 255, severity: Severity::High },
    Shape { id: "github-fine-grained-token", title: "GitHub fine-grained token", prefixes: &["github_pat_"], body: alnum_us, min: 60, max: 255, severity: Severity::High },
    Shape { id: "gitlab-token", title: "GitLab token", prefixes: &["glpat-", "glptt-", "gldt-"], body: alnum_dash, min: 20, max: 64, severity: Severity::High },
    Shape { id: "slack-token", title: "Slack token", prefixes: &["xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-", "xapp-"], body: alnum_dash, min: 10, max: 255, severity: Severity::High },
    Shape { id: "slack-webhook", title: "Slack webhook", prefixes: &["https://hooks.slack.com/services/"], body: path_chars, min: 20, max: 255, severity: Severity::High },
    Shape { id: "stripe-live-key", title: "Stripe live key", prefixes: &["sk_live_", "rk_live_"], body: alnum, min: 20, max: 255, severity: Severity::Critical },
    Shape { id: "stripe-test-key", title: "Stripe test key", prefixes: &["sk_test_", "rk_test_"], body: alnum, min: 20, max: 255, severity: Severity::Low },
    Shape { id: "google-api-key", title: "Google API key", prefixes: &["AIza"], body: alnum_dash, min: 35, max: 35, severity: Severity::High },
    Shape { id: "openai-key", title: "OpenAI key", prefixes: &["sk-proj-", "sk-svcacct-", "sk-admin-"], body: alnum_dash, min: 40, max: 255, severity: Severity::High },
    Shape { id: "anthropic-key", title: "Anthropic key", prefixes: &["sk-ant-"], body: alnum_dash, min: 40, max: 255, severity: Severity::High },
    Shape { id: "npm-token", title: "npm token", prefixes: &["npm_"], body: alnum, min: 36, max: 36, severity: Severity::High },
    Shape { id: "pypi-token", title: "PyPI token", prefixes: &["pypi-AgEIcHlwaS5vcmc"], body: alnum_dash, min: 50, max: 255, severity: Severity::High },
    Shape { id: "sendgrid-key", title: "SendGrid key", prefixes: &["SG."], body: sendgrid, min: 66, max: 66, severity: Severity::High },
    Shape { id: "huggingface-token", title: "Hugging Face token", prefixes: &["hf_"], body: alnum, min: 34, max: 34, severity: Severity::High },
    Shape { id: "digitalocean-token", title: "DigitalOcean token", prefixes: &["dop_v1_", "doo_v1_", "dor_v1_"], body: hexdig, min: 64, max: 64, severity: Severity::High },
    Shape { id: "shopify-token", title: "Shopify token", prefixes: &["shpat_", "shpss_", "shpca_", "shppa_"], body: hexdig, min: 32, max: 32, severity: Severity::High },
    Shape { id: "databricks-token", title: "Databricks token", prefixes: &["dapi"], body: hexdig, min: 32, max: 32, severity: Severity::High },
    Shape { id: "age-secret-key", title: "age secret key", prefixes: &["AGE-SECRET-KEY-1"], body: upper_digit, min: 58, max: 58, severity: Severity::Critical },
];

/// Every rule id.
#[cfg(test)]
pub fn rule_ids() -> Vec<&'static str> {
    let mut v: Vec<&str> = SHAPES.iter().map(|s| s.id).collect();
    v.extend(["private-key", "jwt", "url-password", "generic-secret"]);
    v
}

/// A rule id as a `&'static str` (for findings that keep it so: the git package's commit hook).
pub fn static_id(id: &str) -> &'static str {
    SHAPES.iter().map(|s| s.id).chain(["private-key", "jwt", "url-password", "generic-secret"]).find(|x| *x == id).unwrap_or("secret")
}

fn word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Known shapes in one line: (rule, value, column).
fn shapes_in(line: &str) -> Vec<(&'static Shape, String)> {
    let b = line.as_bytes();
    let mut out = vec![];
    for sh in SHAPES {
        for pre in sh.prefixes {
            let mut from = 0;
            while let Some(i) = line[from..].find(pre) {
                let at = from + i;
                from = at + pre.len();
                // A prefix inside a longer word is not the start of a token (`mAKIA...`).
                if at > 0 && word_byte(b[at - 1]) && !pre.starts_with("https://") {
                    continue;
                }
                let mut end = at + pre.len();
                while end < b.len() && (sh.body)(b[end]) && end - at - pre.len() < sh.max {
                    end += 1;
                }
                let len = end - at - pre.len();
                if len < sh.min {
                    continue;
                }
                // Fixed-length shapes: a longer run of the same characters is something else.
                if sh.min == sh.max && end < b.len() && (sh.body)(b[end]) {
                    continue;
                }
                let v = &line[at..end];
                // `AKIAIOSFODNN7EXAMPLE` and friends.
                if placeholder(v) {
                    continue;
                }
                out.push((sh, v.to_string()));
            }
        }
    }
    out
}

// placeholders -----------------------------------------------------------------------------------------------------------

/// A value that is obviously not a real secret: an example, a template, an env reference, a repeated character.
pub fn placeholder(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    const WORDS: &[&str] = &["example", "changeme", "change-me", "change_me", "placeholder", "your_", "your-", "<your", "xxxx", "****", "dummy", "redacted", "replace", "insert", "todo", "sample", "fake", "notreal", "not-real", "secret-here", "000000", "123456", "abcdef"];
    if WORDS.iter().any(|w| l.contains(w)) {
        return true;
    }
    if v.contains("${") || v.contains("{{") || v.contains("%(") || v.starts_with('$') || v.starts_with('<') || v.starts_with('%') {
        return true;
    }
    let mut cs = v.chars();
    let first = cs.next();
    first.is_some() && v.chars().all(|c| Some(c) == first)
}

/// An env reference in code (`process.env.X`, `os.environ["X"]`, `env("X")`, `ENV.fetch`): the value is elsewhere.
fn env_reference(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    ["process.env", "os.environ", "os.getenv", "getenv(", "env(", "env.", "env[", "environ", "import.meta.env", "std::env", "config(", "settings.", "vault"].iter().any(|w| l.contains(w))
}

// assignments --------------------------------------------------------------------------------------------------------------

/// Name parts that say "this holds a secret".
const SECRET_WORDS: &[&str] = &["secret", "token", "password", "passwd", "pwd", "apikey", "api_key", "api-key", "access_key", "accesskey", "private_key", "privatekey", "client_secret", "auth_key", "credential", "signing_key", "encryption_key"];
/// Name endings that say "this is about a secret, not one" (`token_url`, `password_field`, `secret_name`).
const NOT_SECRET_ENDINGS: &[&str] = &["url", "uri", "endpoint", "field", "name", "names", "path", "file", "env", "length", "len", "header", "type", "id", "ids", "label", "prefix", "count", "min", "max", "regex", "pattern", "key_id", "keyid", "policy", "hint", "placeholder", "expires", "expiry", "ttl", "at", "store", "manager", "provider", "kind", "mode"];

fn secret_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase().replace('-', "_");
    if !SECRET_WORDS.iter().any(|w| l.contains(&w.replace('-', "_"))) {
        return false;
    }
    let last = l.rsplit(['_', '.']).next().unwrap_or(&l);
    !NOT_SECRET_ENDINGS.contains(&last) && !NOT_SECRET_ENDINGS.iter().any(|e| e.contains('_') && l.ends_with(e))
}

fn token_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'+' | b'/' | b'=' | b'.' | b'~' | b'!' | b'@' | b'#' | b'%' | b'^' | b'&' | b'*')
}

/// `NAME = "value"`, `name: 'value'`, `"name": "value"`, `name := "value"`, `name => "value"`: (name, value, quoted).
fn assignment(line: &str) -> Option<(String, String, bool)> {
    let b = line.as_bytes();
    // The first separator outside quotes.
    let mut i = 0;
    let mut q: Option<u8> = None;
    let sep = loop {
        if i >= b.len() {
            return None;
        }
        let c = b[i];
        match q {
            Some(x) if c == x => q = None,
            Some(_) => {}
            None if c == b'"' || c == b'\'' || c == b'`' => q = Some(c),
            None if c == b'=' || c == b':' => break i,
            None => {}
        }
        i += 1;
    };
    // `==`, `!=`, `<=`, `>=`: comparisons, not assignments.
    if b.get(sep + 1) == Some(&b'=') && b[sep] == b'=' || sep > 0 && matches!(b[sep - 1], b'!' | b'<' | b'>' | b'=') {
        return None;
    }
    let left = line[..sep].trim_end().trim_end_matches(':').trim_end();
    let name: String = {
        let l = left.trim_end_matches(['"', '\'', '`']);
        let start = l.rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')).map(|x| x + 1).unwrap_or(0);
        l[start..].to_string()
    };
    if name.is_empty() {
        return None;
    }
    let mut rest = line[sep + 1..].trim_start();
    rest = rest.strip_prefix('=').or_else(|| rest.strip_prefix('>')).unwrap_or(rest).trim_start();
    let rb = rest.as_bytes();
    let (value, quoted) = match rb.first() {
        Some(&qc) if qc == b'"' || qc == b'\'' || qc == b'`' => {
            let end = rest[1..].find(qc as char)? + 1;
            (rest[1..end].to_string(), true)
        }
        Some(_) => {
            let end = rb.iter().position(|c| !token_byte(*c)).unwrap_or(rb.len());
            // `password = get_password()`: a call or an expression, not a value.
            if end < rb.len() && matches!(rb[end], b'(' | b'[' | b'{') {
                return None;
            }
            (rest[..end].trim_end_matches([',', ';']).to_string(), false)
        }
        None => return None,
    };
    Some((name, value, quoted))
}

fn generic(line: &str) -> Option<String> {
    let (name, value, quoted) = assignment(line)?;
    if !secret_name(&name) {
        return None;
    }
    let v = value.trim();
    if v.len() < 8 || v.len() > 400 || placeholder(v) || env_reference(v) || v.contains(' ') {
        return None;
    }
    // An env var's name (`STRIPE_KEY`) or a constant's: the value lives elsewhere.
    if v.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_') {
        return None;
    }
    let lower = v.to_ascii_lowercase();
    if matches!(lower.as_str(), "true" | "false" | "null" | "none" | "undefined" | "required" | "optional" | "string" | "password" | "secret" | "token") {
        return None;
    }
    // A path or a URL is not the secret (URLs with a password have their own rule).
    if v.starts_with('/') || v.starts_with("./") || v.contains("://") {
        return None;
    }
    let digits = v.bytes().any(|c| c.is_ascii_digit());
    let e = entropy(v);
    let ok = if quoted { e >= 3.0 && (digits || v.len() >= 12) } else { v.len() >= 16 && digits && e >= 3.5 };
    ok.then(|| v.to_string())
}

// URLs with a password -----------------------------------------------------------------------------------------------------

const DEFAULT_PASSWORDS: &[&str] = &["password", "pass", "postgres", "root", "secret", "admin", "mysql", "guest", "user", "test", "dev", "local", "pw", "changeme", "example", "minioadmin", "rabbitmq", "redis", "mongo"];

/// `scheme://user:password@host`: (password, host).
fn url_passwords(line: &str) -> Vec<(String, String)> {
    let mut out = vec![];
    let mut from = 0;
    while let Some(i) = line[from..].find("://") {
        let at = from + i;
        from = at + 3;
        let scheme_ok = line[..at].chars().rev().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')).count() > 0;
        if !scheme_ok {
            continue;
        }
        let rest = &line[at + 3..];
        let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '/' | '?' | '#' | ')' | ',' | ';' | '>')).unwrap_or(rest.len());
        let auth_host = &rest[..end];
        let Some((auth, host)) = auth_host.rsplit_once('@') else { continue };
        let Some((_, pw)) = auth.split_once(':') else { continue };
        if pw.is_empty() || placeholder(pw) || pw.starts_with('{') || DEFAULT_PASSWORDS.contains(&pw.to_ascii_lowercase().as_str()) {
            continue;
        }
        out.push((pw.to_string(), host.to_string()));
    }
    out
}

fn local_host(host: &str) -> bool {
    let h = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
    h == "localhost" || h.starts_with("127.") || h == "[::1]" || h == "host.docker.internal" || h.ends_with(".localhost") || !h.contains('.')
}

// JWTs ---------------------------------------------------------------------------------------------------------------------

fn jwts(line: &str) -> Vec<String> {
    let b = line.as_bytes();
    let mut out = vec![];
    let mut from = 0;
    while let Some(i) = line[from..].find("eyJ") {
        let at = from + i;
        from = at + 3;
        if at > 0 && (b[at - 1].is_ascii_alphanumeric() || b[at - 1] == b'-' || b[at - 1] == b'_') {
            continue;
        }
        let end = at + b[at..].iter().position(|c| !(c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))).unwrap_or(b.len() - at);
        let tok = &line[at..end];
        let parts: Vec<&str> = tok.split('.').collect();
        if parts.len() == 3 && parts[0].len() >= 10 && parts[1].len() >= 10 && parts[2].len() >= 16 && parts[1].starts_with("eyJ") {
            out.push(tok.to_string());
            from = end;
        }
    }
    out
}

// private keys -------------------------------------------------------------------------------------------------------------

/// `-----BEGIN ... PRIVATE KEY-----` (or a PGP private key block) followed by key text on the next line: a quoted
/// header in a parser's source (this file) has none.
fn private_key_at(lines: &[&str], i: usize) -> bool {
    let l = lines[i];
    let Some(p) = l.find("-----BEGIN ") else { return false };
    let head = &l[p..];
    if !(head.contains("PRIVATE KEY-----") || head.contains("PRIVATE KEY BLOCK-----")) {
        return false;
    }
    // The key text: on the next non-empty line (`Proc-Type:` headers of an encrypted PEM come first), or on this
    // line after the header (a key pasted into one line with `\n`).
    let after = &head[head.find("-----").map(|x| x + 5).unwrap_or(0)..];
    let after = &after[after.find("-----").map(|x| x + 5).unwrap_or(after.len())..];
    let base64ish = |s: &str| {
        let t = s.trim().trim_start_matches("\\n").trim_matches(['"', '\'', ',']);
        t.len() >= 40 && t.bytes().filter(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'=')).count() * 10 >= t.len() * 9
    };
    if base64ish(after.split("\\n").find(|s| !s.trim().is_empty()).unwrap_or("")) {
        return true;
    }
    lines.iter().skip(i + 1).take(4).filter(|x| !x.trim().is_empty() && !x.contains(':')).take(1).any(|x| base64ish(x))
}

// the scan ---------------------------------------------------------------------------------------------------------------

/// Lines with one of these are skipped (the person said it is fine).
pub const ALLOW_MARKS: &[&str] = &["forge:allow", "gitleaks:allow"];

/// Every secret the rules find in one file's text. `path` is what the findings name (relative to the project).
/// Values never leave: each finding has a masked preview and a fingerprint.
pub fn scan_text(path: &str, text: &str) -> Vec<Finding> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out: Vec<Finding> = vec![];
    let mut push = |rule: &str, sev: Severity, title: &str, line: usize, value: &str| {
        let f = Finding::new("secrets", rule, sev, title, path, line, mask(value), &hex(&crate::hash::sha256(value.as_bytes())));
        if !out.iter().any(|x| x.fingerprint == f.fingerprint && x.line == f.line) {
            out.push(f);
        }
    };
    for (i, l) in lines.iter().enumerate() {
        let n = i + 1;
        if l.len() > 20_000 || ALLOW_MARKS.iter().any(|m| l.contains(m)) {
            continue;
        }
        if private_key_at(&lines, i) {
            push("private-key", Severity::Critical, "Private key", n, l.trim());
            continue;
        }
        let shaped = shapes_in(l);
        for (sh, v) in &shaped {
            push(sh.id, sh.severity, sh.title, n, v);
        }
        for t in jwts(l) {
            push("jwt", Severity::Medium, "JSON Web Token", n, &t);
        }
        for (pw, host) in url_passwords(l) {
            let sev = if local_host(&host) { Severity::Low } else { Severity::High };
            push("url-password", sev, "Password in a URL", n, &pw);
        }
        if shaped.is_empty()
            && let Some(v) = generic(l)
            && !v.starts_with("eyJ")
        {
            push("generic-secret", Severity::Medium, "Secret assigned in code", n, &v);
        }
    }
    out
}

/// Whether a file is worth reading: not binary (a NUL in its first 8 KB), not huge, not a lock file or minified
/// bundle (their hashes look random).
pub fn scannable(name: &str, bytes: &[u8]) -> bool {
    const SKIP: &[&str] = &["package-lock.json", "yarn.lock", "pnpm-lock.yaml", "Cargo.lock", "poetry.lock", "Pipfile.lock", "composer.lock", "go.sum", "Gemfile.lock", "bun.lockb", "uv.lock", "flake.lock"];
    let lower = name.to_ascii_lowercase();
    if SKIP.contains(&name) || lower.ends_with(".min.js") || lower.ends_with(".map") || lower.ends_with(".svg") || lower.ends_with(".lock") {
        return false;
    }
    bytes.len() <= 2 * 1024 * 1024 && !bytes[..bytes.len().min(8192)].contains(&0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(text: &str) -> Vec<String> {
        scan_text("f", text).into_iter().map(|f| f.rule).collect()
    }

    // Test values are built at run time, so this file itself holds no token-shaped strings.
    fn tok(prefix: &str, body: &str, n: usize) -> String {
        format!("{prefix}{}", &body.repeat(n / body.len() + 1)[..n])
    }

    #[test]
    fn known_shapes_are_found_with_their_rule_and_never_their_value() {
        let gh = tok("ghp_", "a1B2c3D4e5", 36);
        let aws = tok("AKIA", "Q3ZT7RWX", 16);
        let text = format!("const t = \"{gh}\";\nkey = {aws}\nnothing here\n");
        let f = scan_text("src/a.ts", &text);
        assert_eq!(f.iter().map(|x| (x.rule.as_str(), x.line)).collect::<Vec<_>>(), [("github-token", 1), ("aws-access-key", 2)]);
        for x in &f {
            assert!(!x.detail.contains(&gh) && !x.detail.contains(&aws), "{x:?}");
            assert_eq!(x.path, "src/a.ts");
            assert_eq!(x.fingerprint.len(), 16);
        }
        assert_eq!(f[1].severity, Severity::Critical);
        // Same value, same path: same fingerprint; another path: another.
        assert_eq!(scan_text("src/a.ts", &text)[0].fingerprint, f[0].fingerprint);
        assert_ne!(scan_text("src/b.ts", &text)[0].fingerprint, f[0].fingerprint);
    }

    #[test]
    fn shapes_need_their_length_and_a_word_boundary() {
        assert!(rules(&tok("ghp_", "ab12", 20)).is_empty(), "too short");
        assert!(rules(&format!("x{}", tok("AKIA", "Q3ZT7RWX", 16))).is_empty(), "inside a word");
        assert!(rules(&tok("AKIA", "Q3ZT7RWX", 18)).is_empty(), "fixed length, longer run");
        assert!(rules("AKIAIOSFODNN7EXAMPLE").is_empty(), "AWS's documented example");
        assert_eq!(rules(&tok("sk_live_", "4eC39HqLyjWDarjtT1zdp7dc", 24)), ["stripe-live-key"]);
        assert_eq!(rules(&tok("glpat-", "x9Y8z7W6v5", 20)), ["gitlab-token"]);
        assert_eq!(rules(&tok("xoxb-", "1234-5678-abcd", 30)), ["slack-token"]);
    }

    #[test]
    fn private_keys_need_key_text_after_the_header() {
        let begin = format!("-----BEGIN {}PRIVATE KEY-----", "RSA ");
        let body = tok("", "MIIEowIBAAKCAQEA7bq+", 64);
        assert_eq!(rules(&format!("{begin}\n{body}\n-----END RSA PRIVATE KEY-----\n")), ["private-key"]);
        // One-line form in JSON (a service account file).
        assert_eq!(rules(&format!("\"private_key\": \"{begin}\\n{body}\\n-----END...\"")), ["private-key"]);
        // A parser that names the header: no key text.
        assert!(rules(&format!("if l.starts_with(\"{begin}\") {{\n    return true;\n}}")).is_empty());
    }

    #[test]
    fn generic_assignments_need_a_secret_name_and_a_random_value() {
        assert_eq!(rules("API_KEY=\"Zx81kQp02LmN7tRv\""), ["generic-secret"]);
        assert_eq!(rules("  client_secret: 9fK2mQ7xLp4Rz8Wv3Nb6"), ["generic-secret"]);
        assert_eq!(rules("{\"password\": \"Tr0ub4dor&3x\"}"), ["generic-secret"]);
        for ok in [
            "API_KEY=",
            "API_KEY=${API_KEY}",
            "password = get_password()",
            "token = process.env.TOKEN",
            "SECRET_KEY = os.environ[\"SECRET_KEY\"]",
            "secret: STRIPE_SECRET_KEY",
            "password: \"changeme\"",
            "token_url = \"https://example.com/oauth/token\"",
            "password_field: \"pw1234567890abc\"",
            "if password == \"x7Hk29qLmn3\" {",
            "api_key: <your-api-key-here>",
            "token: true",
            "let secret = secret.trim();",
        ] {
            assert!(rules(ok).is_empty(), "{ok}: {:?}", rules(ok));
        }
    }

    #[test]
    fn urls_with_passwords_jwts_and_allow_marks() {
        assert_eq!(rules("DATABASE_URL=postgres://app:Xk29fLq8Zr@db.prod.example.net:5432/app"), ["url-password"]);
        assert_eq!(scan_text("f", "postgres://app:Xk29fLq8Zr@localhost:5432/app")[0].severity, Severity::Low);
        assert!(rules("postgres://postgres:postgres@localhost:5432/app").is_empty(), "a default password");
        assert!(rules("redis://localhost:6379").is_empty());
        let jwt = format!("eyJhbGciOiJIUzI1NiJ9.{}.{}", tok("eyJ", "zdWIiOiIxMjM0", 30), tok("", "SflKxwRJSMeKKF2QT4", 43));
        assert_eq!(rules(&format!("const anon = \"{jwt}\"")), ["jwt"]);
        let gh = tok("ghp_", "a1B2c3D4e5", 36);
        assert!(rules(&format!("t = \"{gh}\" // forge:allow")).is_empty());
        assert!(rules(&format!("t = \"{gh}\" # gitleaks:allow")).is_empty());
    }

    #[test]
    fn mask_entropy_and_files() {
        assert_eq!(mask("abcdefghijklmnopqrst"), "abcd… (20 characters)");
        assert_eq!(mask("short"), "s… (5 characters)");
        assert!(entropy("aaaaaaaa") < 0.1 && entropy("aZ3$kQ9!xP") > 3.0);
        assert!(!scannable("package-lock.json", b"{}"));
        assert!(!scannable("a.png", b"\x89PNG\0\0"));
        assert!(scannable("a.ts", b"const a = 1"));
        assert!(rule_ids().contains(&"github-token") && rule_ids().contains(&"generic-secret"));
    }
}
