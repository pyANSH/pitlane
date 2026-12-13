//! Secret rules (PLAN-v5 §11 "Keys safe"): what the pre-commit hook blocks, in plain Rust: `scan_text` for text,
//! `secret_file` for a path. The hook also applies the `security` package's rules (`security::rules`, severity high
//! and up) to each added line, so one set of token shapes stops a commit and shows in a security scan.
//!
//! A line is allowed when it carries `forge:allow-secret` (or `pragma: allowlist secret`). Findings never carry the
//! value itself: a preview with the secret part masked.

use serde::Serialize;

/// One thing that looks like a secret.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub path: String,
    /// 1-based; 0 for a whole file (a dotenv file, a private key file).
    pub line: usize,
    /// What rule matched (`github-token`, `dotenv-file`...).
    pub rule: &'static str,
    /// The line with the secret masked (never the value).
    pub preview: String,
}

/// Token prefixes that are a secret wherever they appear: (prefix, rule, minimum length after the prefix).
const PREFIXES: &[(&str, &str, usize)] = &[
    ("ghp_", "github-token", 30),
    ("gho_", "github-token", 30),
    ("ghu_", "github-token", 30),
    ("ghs_", "github-token", 30),
    ("ghr_", "github-token", 30),
    ("github_pat_", "github-token", 40),
    ("glpat-", "gitlab-token", 20),
    ("gldt-", "gitlab-token", 20),
    ("ATBB", "bitbucket-app-password", 28),
    ("xoxb-", "slack-token", 20),
    ("xoxp-", "slack-token", 20),
    ("xapp-", "slack-token", 20),
    ("sk_live_", "stripe-key", 16),
    ("rk_live_", "stripe-key", 16),
    ("whsec_", "stripe-webhook-secret", 20),
    ("sk-ant-", "anthropic-key", 30),
    ("sk-proj-", "openai-key", 30),
    ("AKIA", "aws-access-key", 16),
    ("ASIA", "aws-access-key", 16),
    ("AIza", "google-api-key", 35),
    ("npm_", "npm-token", 36),
    ("pypi-", "pypi-token", 50),
    ("hf_", "huggingface-token", 30),
    ("SG.", "sendgrid-key", 60),
    ("dop_v1_", "digitalocean-token", 60),
];

fn tok_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | '/' | '=')
}

/// Whether a file, by its name alone, should never be committed: dotenv files (not `.env.example` and friends),
/// private keys, keystores and cloud credential files.
pub fn secret_file(path: &str) -> Option<&'static str> {
    let base = path.replace('\\', "/").rsplit('/').next().unwrap_or("").to_string();
    let l = base.to_ascii_lowercase();
    let is_env = l == ".env" || (l.starts_with(".env.") && l.len() > 5) || l.ends_with(".env") && !l.starts_with('.') && l.len() > 4 && l != "env";
    let example = ["example", "sample", "template", "dist", "default", "defaults", "schema", "test", "ci"].iter().any(|x| l.ends_with(&format!(".{x}")) || l.ends_with(&format!(".{x}.env")) || l.starts_with(&format!("{x}.")));
    if is_env && !example {
        return Some("dotenv-file");
    }
    if ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"].contains(&l.as_str()) {
        return Some("private-key-file");
    }
    if [".pem", ".p12", ".pfx", ".key", ".keystore", ".jks"].iter().any(|x| l.ends_with(x)) && !l.ends_with(".pub.pem") {
        return Some("private-key-file");
    }
    if ["credentials.json", ".netrc", "_netrc", ".git-credentials", ".pgpass"].contains(&l.as_str()) || (l.starts_with("service-account") && l.ends_with(".json")) {
        return Some("credentials-file");
    }
    None
}

/// A value that is plainly not a real secret: empty, a placeholder, a reference to somewhere else.
fn placeholder(v: &str) -> bool {
    let l = v.to_ascii_lowercase();
    v.len() < 8
        || v.starts_with("${")
        || v.starts_with('$')
        || v.starts_with('<')
        || v.starts_with('{')
        || v.starts_with('%')
        || ["xxx", "your", "example", "changeme", "change_me", "placeholder", "dummy", "redacted", "process.env", "os.environ", "getenv", "env(", "env.", "secrets.", "vault:", "todo", "replace", "****", "...", "test", "fake", "sample", "<", "none", "null", "true", "false"]
            .iter()
            .any(|x| l.contains(x))
}

/// The secret-named key and its literal value on a line (`API_KEY=abc`, `password: "abc"`, `"token": "abc"`,
/// `secret = 'abc'`), when the value is a literal.
fn assignment(line: &str) -> Option<(String, String)> {
    let t = line.trim().trim_start_matches("export ").trim();
    let i = t.find(['=', ':'])?;
    // `==`, `:=`, `=>` and `::` are code, not assignments of literals we can judge.
    let after = &t[i + 1..];
    if after.starts_with(['=', '>', ':']) {
        return None;
    }
    let key = t[..i].trim().trim_end_matches(['?', '!']).trim().trim_matches(['"', '\'', '`']);
    let key = key.rsplit(|c: char| c.is_whitespace() || c == '.' || c == '[').next().unwrap_or(key).trim_matches(['"', '\'']);
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return None;
    }
    let raw = after.trim().trim_end_matches([',', ';']).trim();
    let quoted = raw.len() >= 2 && (raw.starts_with('"') && raw.ends_with('"') || raw.starts_with('\'') && raw.ends_with('\''));
    let value = if quoted { &raw[1..raw.len() - 1] } else { raw };
    // Unquoted values only count in dotenv / YAML shape (a bare word that is not an identifier call).
    if !quoted && (value.contains(['(', ')', ' ', '[', '{']) || value.is_empty()) {
        return None;
    }
    Some((key.to_string(), value.to_string()))
}

fn mask(line: &str, at: usize, len: usize) -> String {
    let keep = 4.min(len);
    let mut s = String::new();
    s.push_str(&line[..at]);
    s.push_str(&line[at..at + keep]);
    s.push_str("[hidden]");
    s.push_str(&line[at + len..]);
    s.chars().take(160).collect()
}

/// One line: the rule that matched and the masked line, or None.
pub fn scan_line(line: &str) -> Option<(&'static str, String)> {
    if line.contains("forge:allow-secret") || line.contains("pragma: allowlist secret") {
        return None;
    }
    if line.contains("PRIVATE KEY-----") && line.contains("-----BEGIN") {
        return Some(("private-key", "-----BEGIN [hidden] PRIVATE KEY-----".into()));
    }
    // Known prefixes, at a token boundary.
    for (p, rule, min) in PREFIXES {
        let mut from = 0;
        while let Some(i) = line[from..].find(p) {
            let at = from + i;
            from = at + p.len();
            if at > 0 && line[..at].chars().last().is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            let len = line[at..].chars().take_while(|c| tok_char(*c)).map(|c| c.len_utf8()).sum::<usize>();
            let body = &line[at + p.len()..at + len];
            let digits = body.chars().filter(|c| c.is_ascii_digit()).count();
            let uppercase_only = matches!(*rule, "aws-access-key") && body.chars().take(16).all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
            if body.len() >= *min && (digits > 0 || uppercase_only) && !placeholder(body) {
                return Some((rule, mask(line, at, len)));
            }
        }
    }
    // JWTs: three base64url parts, the first a JSON header.
    if let Some(i) = line.find("eyJ") {
        let len = line[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).count();
        let w = &line[i..i + len];
        if w.split('.').count() == 3 && w.split('.').all(|p| p.len() >= 10) {
            return Some(("jwt", mask(line, i, len)));
        }
    }
    // scheme://user:password@host
    if let Some(i) = line.find("://") {
        let rest = &line[i + 3..];
        let end = rest.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '/' | '<' | '>')).unwrap_or(rest.len());
        let auth = &rest[..end];
        if let Some(at) = auth.rfind('@')
            && let Some(c) = auth[..at].find(':')
        {
            let pw = &auth[c + 1..at];
            if pw.len() >= 4 && !placeholder(pw) && !pw.chars().all(|ch| ch.is_ascii_digit()) {
                let start = i + 3 + c + 1;
                return Some(("password-in-url", mask(line, start, pw.len())));
            }
        }
    }
    // A secret-named key with a literal, real-looking value.
    if let Some((k, v)) = assignment(line)
        && crate::redact::secret_name(&k)
        && !placeholder(&v)
        && !v.contains(char::is_whitespace)
        && v.chars().any(|c| c.is_ascii_digit())
        && v.chars().any(|c| c.is_ascii_alphabetic())
        && v.len() >= 12
        && let Some(at) = line.find(v.as_str())
    {
        return Some(("secret-assignment", mask(line, at, v.len())));
    }
    None
}

/// Every line of `text` (a file's content as committed) that looks like a secret. `path` only labels the findings.
/// The API the `security` package scans files with.
#[allow(dead_code)]
pub fn scan_text(path: &str, text: &str) -> Vec<Finding> {
    if text.contains('\0') {
        return vec![];
    }
    text.lines()
        .enumerate()
        .filter_map(|(i, l)| scan_line(l).map(|(rule, preview)| Finding { path: path.to_string(), line: i + 1, rule, preview }))
        .collect()
}

/// The added lines of a unified diff with zero context (`git diff --cached -U0`), by file: (path, new line number,
/// text). Deleted files and binary files give nothing.
pub fn added_lines(diff: &str) -> Vec<(String, usize, String)> {
    let mut out = vec![];
    let mut path: Option<String> = None;
    let mut n = 0usize;
    for l in diff.lines() {
        if let Some(p) = l.strip_prefix("+++ ") {
            path = if p == "/dev/null" { None } else { Some(p.strip_prefix("b/").unwrap_or(p).to_string()) };
            continue;
        }
        if l.starts_with("--- ") || l.starts_with("diff --git") {
            continue;
        }
        if let Some(h) = l.strip_prefix("@@ ") {
            // @@ -a,b +c,d @@
            n = h.split_whitespace().find_map(|w| w.strip_prefix('+')).and_then(|w| w.split(',').next()).and_then(|w| w.parse().ok()).unwrap_or(1);
            continue;
        }
        if let (Some(p), Some(text)) = (&path, l.strip_prefix('+')) {
            out.push((p.clone(), n, text.to_string()));
            n += 1;
        }
    }
    out
}

/// Findings in what is staged: secret files by name, secret lines among the added lines. `allow` are path globs the
/// person allowed (config `secret_hook_allow`).
pub fn scan_staged(names: &[String], diff: &str, allow: &[String]) -> Vec<Finding> {
    let allowed = |p: &str| allow.iter().any(|g| crate::ext::git::rules::glob(g, p) || crate::ext::git::rules::glob(&format!("**/{g}"), p));
    let mut v: Vec<Finding> = names.iter().filter(|p| !allowed(p)).filter_map(|p| secret_file(p).map(|rule| Finding { path: p.clone(), line: 0, rule, preview: String::new() })).collect();
    for (p, n, text) in added_lines(diff) {
        if allowed(&p) || v.iter().any(|f| f.path == p && f.line == 0) {
            continue;
        }
        if let Some((rule, preview)) = scan_line(&text) {
            v.push(Finding { path: p, line: n, rule, preview });
        } else if !text.contains("forge:allow-secret") && !text.contains("pragma: allowlist secret") {
            use crate::packages::security::rules;
            if let Some(f) = rules::scan_text(&p, &text).into_iter().find(|f| f.severity >= rules::Severity::High) {
                v.push(Finding { path: p, line: n, rule: rules::static_id(&f.rule), preview: f.detail });
            }
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_files_by_name() {
        for p in [".env", "app/.env.local", ".env.production", "id_ed25519", "certs/server.key", "prod.pem", "credentials.json", "service-account-prod.json", "dev.env"] {
            assert!(secret_file(p).is_some(), "{p}");
        }
        for p in [".env.example", ".env.sample", "app/.env.template", "README.md", "id_ed25519.pub", "env", "src/env.rs", "keys.ts", "example.env"] {
            assert!(secret_file(p).is_none(), "{p}");
        }
    }

    #[test]
    fn lines_with_secrets() {
        let hits = [
            ("token = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789\"", "github-token"),
            ("GITLAB=glpat-AbC123dEf456GhI789jKl", "gitlab-token"),
            (concat!("const k = 'sk_", "live_51HqABCDEFGH12345678abcd';"), "stripe-key"),
            ("aws_access_key_id = AKIAZ3XQ7PLM4RTY2BWN", "aws-access-key"),
            ("-----BEGIN OPENSSH PRIVATE KEY-----", "private-key"),
            ("DATABASE_URL=postgres://app:s3cretPassw0rd@db.internal:5432/app", "password-in-url"),
            ("STRIPE_SECRET=Zx81kQ0pLm29vB7nC4", "secret-assignment"),
            ("  \"apiKey\": \"a8f3k29dk20slw8\",", "secret-assignment"),
            ("auth: eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U", "jwt"),
        ];
        for (l, rule) in hits {
            let r = scan_line(l);
            assert_eq!(r.as_ref().map(|x| x.0), Some(rule), "{l}");
            // The preview never holds the value.
            let p = r.unwrap().1;
            assert!(p.contains("[hidden]"), "{p}");
            assert!(!p.contains("abcdefghijklmnopqrstuvwxyz0123456789") && !p.contains("s3cretPassw0rd") && !p.contains("Zx81kQ0pLm29vB7nC4"), "{p}");
        }
    }

    #[test]
    fn ordinary_code_passes() {
        for l in [
            "let password = read_password()?;",
            "API_KEY=${API_KEY}",
            "token: process.env.GITHUB_TOKEN,",
            "password = \"changeme\"",
            "if token == expected {",
            "SECRET_KEY=your-secret-here",
            "https://github.com/acme/app.git",
            "url = \"postgres://localhost:5432/app\"",
            "const KEY_PREFIX: &str = \"ghp_\";",
            concat!("STRIPE_KEY=sk_", "live_abcdefghijklmnop # forge:allow-secret"),
            "sha = 3f786850e387550fdab836ed7e6dc881de23001b",
            "let task = Task { id: 4, name: \"build\" };",
        ] {
            assert_eq!(scan_line(l), None, "{l}");
        }
    }

    #[test]
    fn staged_diff_findings() {
        let diff = "diff --git a/src/config.ts b/src/config.ts\nindex 1..2 100644\n--- a/src/config.ts\n+++ b/src/config.ts\n@@ -3,0 +4,2 @@\n+export const a = 1;\n+const gh = \"ghp_abcdefghijklmnopqrstuvwxyz0123456789\";\n--- a/old.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-ghp_abcdefghijklmnopqrstuvwxyz0123456789\n";
        let names = vec!["src/config.ts".to_string(), ".env".to_string(), "fixtures/.env.local".to_string()];
        let f = scan_staged(&names, diff, &["fixtures/*".to_string()]);
        assert_eq!(f.len(), 2, "{f:?}");
        assert_eq!((f[0].path.as_str(), f[0].line, f[0].rule), (".env", 0, "dotenv-file"));
        assert_eq!((f[1].path.as_str(), f[1].line, f[1].rule), ("src/config.ts", 5, "github-token"));
        assert_eq!(scan_text("a.txt", "x\nAWS=AKIAZ3XQ7PLM4RTY2BWN\n")[0].line, 2);
    }

    /// The hook also stops what the security package's rules know (a Shopify token: not one of this file's prefixes).
    #[test]
    fn staged_lines_use_the_security_rules_too() {
        let line = concat!("const s = \"shp", "at_9f3a7c1e5b2d8a4f6e0c3b7a9d1f5e2c\";");
        assert!(scan_line(line).is_none());
        let diff = format!("+++ b/a.ts\n@@ -0,0 +1,2 @@\n+{line}\n+{line} // forge:allow-secret\n");
        let f = scan_staged(&["a.ts".to_string()], &diff, &[]);
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!((f[0].line, f[0].rule), (1, "shopify-token"));
        assert!(!f[0].preview.contains("9f3a7c1e5b2d8a4f6e0c"), "{}", f[0].preview);
    }
}
