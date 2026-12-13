//! Checks a Compose file for secrets written in it (refused) and ports open to the network (warned). Line based,
//! so it reports line numbers and works on files with comments and anchors.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    /// Forge refuses to start with this.
    Error,
    /// Allowed, but worth fixing.
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// 1-based line number.
    pub line: usize,
    pub severity: Severity,
    /// What is wrong and the one thing to do, in plain words.
    pub message: String,
}

/// Words that make a key secret.
const SECRET_WORDS: &[&str] = &["PASSWORD", "PASSWD", "PWD", "PASS", "SECRET", "TOKEN", "KEY", "APIKEY", "CREDENTIAL", "CREDENTIALS", "PRIVATE"];
/// Last words that make it a pointer to a secret, not the secret (`POSTGRES_PASSWORD_FILE`, `AWS_ACCESS_KEY_ID`).
const POINTER_WORDS: &[&str] = &["FILE", "PATH", "DIR", "ID", "NAME", "USER", "USERNAME", "HEADER", "LENGTH", "TTL", "METHOD", "TYPE"];

fn is_secret_key(key: &str) -> bool {
    let up = key.trim().trim_matches(['"', '\'']).to_ascii_uppercase();
    let words: Vec<&str> = up.split(|c: char| !c.is_ascii_alphanumeric()).filter(|w| !w.is_empty()).collect();
    match words.last() {
        Some(last) if POINTER_WORDS.contains(last) => false,
        _ => words.iter().any(|w| SECRET_WORDS.contains(w)),
    }
}

/// Strips `${...}` and `$NAME` references and quotes; what is left is written in the file.
fn literal_part(value: &str) -> String {
    let v = value.trim().trim_matches(['"', '\'']);
    let mut out = String::new();
    let b: Vec<char> = v.chars().collect();
    let mut i = 0;
    while i < b.len() {
        if b[i] == '$' && i + 1 < b.len() && b[i + 1] == '$' {
            // `$$NAME` is a shell reference inside the container: skip one `$` and read it as `$NAME`.
            i += 1;
        } else if b[i] == '$' && i + 1 < b.len() && b[i + 1] == '{' {
            let mut depth = 0;
            while i < b.len() {
                if b[i] == '{' {
                    depth += 1;
                } else if b[i] == '}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                i += 1;
            }
            i += 1;
        } else if b[i] == '$' && i + 1 < b.len() && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == '_') {
            i += 1;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == '_') {
                i += 1;
            }
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

fn harmless(lit: &str) -> bool {
    lit.is_empty() || matches!(lit.to_ascii_lowercase().as_str(), "true" | "false" | "yes" | "no" | "on" | "off" | "0" | "1" | "null" | "~" | "{}" | "[]" | "|" | ">" | "|-" | ">-")
}

/// Removes a trailing ` # comment` outside quotes.
fn strip_comment(line: &str) -> &str {
    let (mut sq, mut dq) = (false, false);
    let bytes = line.as_bytes();
    for (i, &c) in bytes.iter().enumerate() {
        match c {
            b'\'' if !dq => sq = !sq,
            b'"' if !sq => dq = !dq,
            b'#' if !sq && !dq && (i == 0 || bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') => return &line[..i],
            _ => {}
        }
    }
    line
}

/// A credential written in a URL: `scheme://user:password@`, where the password is not a reference.
fn url_with_password(text: &str) -> bool {
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let after = &rest[i + 3..];
        let end = after.find(['/', ' ', '"', '\'', ',', ']']).unwrap_or(after.len());
        let authority = &after[..end];
        if let Some(at) = authority.rfind('@')
            && let Some((_, pw)) = authority[..at].split_once(':')
            && !harmless(&literal_part(pw))
        {
            return true;
        }
        rest = after;
    }
    false
}

fn port_is_open(entry: &str) -> bool {
    let e = entry.trim().trim_matches(['"', '\'']);
    if e.is_empty() {
        return false;
    }
    let local = ["127.0.0.1:", "localhost:", "[::1]:", "::1:"];
    if local.iter().any(|p| e.starts_with(p)) {
        return false;
    }
    // `${HOST_IP:-127.0.0.1}:...` is the caller's choice; Forge can't tell.
    if e.starts_with("${") {
        return false;
    }
    true
}

const SECRET_FIX: &str = "write a reference like ${NAME} instead and set NAME in Forge's keys and settings";

/// Lints Compose text. Errors: secret values written in the file. Warnings: ports open to the network, fixed
/// container names (two environments can't both run them).
pub fn lint(text: &str) -> Vec<Finding> {
    let mut out = vec![];
    // Indent of the `ports:` key we are under, if any.
    let mut ports_indent: Option<usize> = None;
    let mut in_block_scalar: Option<usize> = None;
    for (n, raw) in text.lines().enumerate() {
        let line_no = n + 1;
        let line = strip_comment(raw);
        let indent = line.len() - line.trim_start().len();
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if let Some(bi) = in_block_scalar {
            if indent > bi {
                if url_with_password(t) {
                    out.push(Finding { line: line_no, severity: Severity::Error, message: format!("A password is written in an address here: {SECRET_FIX}.") });
                }
                continue;
            }
            in_block_scalar = None;
        }
        if let Some(pi) = ports_indent
            && (indent < pi || (indent == pi && !t.starts_with('-')))
        {
            ports_indent = None;
        }
        // `- KEY=value` (list environment), `KEY: value` (map), `- "a:b"` (list item).
        let (key, value) = if let Some(item) = t.strip_prefix("- ").or_else(|| (t == "-").then_some("")) {
            let item = item.trim();
            let unq = item.trim_matches(['"', '\'']);
            match unq.split_once('=') {
                Some((k, v)) if !k.contains(' ') && !k.contains(':') => (Some(k.to_string()), v.to_string()),
                _ => match item.split_once(": ") {
                    Some((k, v)) if !k.starts_with(['"', '\'']) || k.ends_with(['"', '\'']) => (Some(k.to_string()), v.to_string()),
                    _ => (None, item.to_string()),
                },
            }
        } else if let Some((k, v)) = t.split_once(": ").or_else(|| t.strip_suffix(':').map(|k| (k, ""))) {
            (Some(k.to_string()), v.to_string())
        } else {
            (None, t.to_string())
        };
        let v = value.trim();
        if v.starts_with('|') || v.starts_with('>') {
            in_block_scalar = Some(indent);
        }
        if let Some(k) = &key {
            let kk = k.trim().trim_matches(['"', '\'']);
            if kk == "ports" {
                if v.starts_with('[') {
                    for entry in v.trim_matches(['[', ']']).split(',') {
                        if port_is_open(entry) {
                            out.push(open_port(line_no, entry.trim()));
                        }
                    }
                } else {
                    ports_indent = Some(indent);
                }
                continue;
            }
            if kk == "host_ip" && matches!(literal_part(v).as_str(), "0.0.0.0" | "::") {
                out.push(open_port(line_no, v));
            }
            if kk == "container_name" {
                out.push(Finding {
                    line: line_no,
                    severity: Severity::Warning,
                    message: "`container_name` fixes the container's name, so two environments can't run it at once: remove the line.".into(),
                });
            }
            if is_secret_key(kk) && !v.starts_with('&') && !v.starts_with('*') && !harmless(&literal_part(v)) {
                out.push(Finding { line: line_no, severity: Severity::Error, message: format!("`{kk}` has a secret value written in the file: {SECRET_FIX}.") });
                continue;
            }
        } else if let Some(pi) = ports_indent
            && indent >= pi
            && port_is_open(&value)
        {
            out.push(open_port(line_no, value.trim()));
            continue;
        }
        if secret_flag(t) {
            out.push(Finding { line: line_no, severity: Severity::Error, message: format!("A password is written in a command here: {SECRET_FIX}.") });
        } else if url_with_password(t) {
            out.push(Finding { line: line_no, severity: Severity::Error, message: format!("A password is written in an address here: {SECRET_FIX}.") });
        }
    }
    out
}

/// `--requirepass x`, `--password=x`, `-pXYZ`-like flags in a command line with a literal value.
fn secret_flag(t: &str) -> bool {
    let words: Vec<&str> = t.split([' ', ',', '[', ']', '"', '\'', '\\']).filter(|w| !w.is_empty()).collect();
    for (i, w) in words.iter().enumerate() {
        let lw = w.to_ascii_lowercase();
        for flag in ["--requirepass", "--password", "--masterauth", "--token", "--secret", "--api-key"] {
            if lw == flag {
                if let Some(next) = words.get(i + 1)
                    && !next.starts_with('-')
                    && !harmless(&literal_part(next))
                {
                    return true;
                }
            } else if let Some(v) = lw.strip_prefix(&format!("{flag}="))
                && !harmless(&literal_part(v))
            {
                return true;
            }
        }
    }
    false
}

fn open_port(line: usize, entry: &str) -> Finding {
    Finding {
        line,
        severity: Severity::Warning,
        message: format!("Port `{entry}` is open to your network, not only this computer: start it with 127.0.0.1: (like \"127.0.0.1:5432:5432\")."),
    }
}

/// Only the errors, as one message (for refusing).
pub fn errors_text(file: &str, findings: &[Finding]) -> Option<String> {
    let e: Vec<String> = findings.iter().filter(|f| f.severity == Severity::Error).map(|f| format!("{file} line {}: {}", f.line, f.message)).collect();
    (!e.is_empty()).then(|| e.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errs(t: &str) -> Vec<usize> {
        lint(t).into_iter().filter(|f| f.severity == Severity::Error).map(|f| f.line).collect()
    }
    fn warns(t: &str) -> Vec<usize> {
        lint(t).into_iter().filter(|f| f.severity == Severity::Warning).map(|f| f.line).collect()
    }

    #[test]
    fn literal_secrets_are_refused_with_line_numbers() {
        let t = "services:\n  db:\n    environment:\n      POSTGRES_PASSWORD: postgres\n      POSTGRES_USER: postgres\n      API_KEY: \"abc\"\n";
        assert_eq!(errs(t), vec![4, 6]);
        let t = "services:\n  db:\n    environment:\n      - POSTGRES_PASSWORD=hunter2\n      - JWT_SECRET=${JWT_SECRET}\n";
        assert_eq!(errs(t), vec![4]);
        let f = lint("x:\n  GITHUB_TOKEN: ghp_123\n");
        assert!(f[0].message.contains("${NAME}"), "{f:?}");
    }

    #[test]
    fn references_and_pointers_are_allowed() {
        let t = "services:\n  db:\n    environment:\n      POSTGRES_PASSWORD: ${FORGE_DB_PASSWORD}\n      POSTGRES_PASSWORD_FILE: /run/secrets/pg\n      AWS_ACCESS_KEY_ID: test\n      MYSQL_ALLOW_EMPTY_PASSWORD: \"yes\"\n      KEY: $KEY\n      MEILI_MASTER_KEY: \"${MEILI_KEY:-}\"\n    secrets:\n      - pg\nsecrets:\n  pg:\n    file: ./pg.txt\n";
        assert_eq!(errs(t), Vec::<usize>::new(), "{:?}", lint(t));
    }

    #[test]
    fn credentials_in_urls_and_flags() {
        assert_eq!(errs("x:\n  DATABASE_URL: postgres://u:pw@db:5432/x\n"), vec![2]);
        assert_eq!(errs("x:\n  DATABASE_URL: postgres://u:${PW}@db:5432/x\n"), Vec::<usize>::new());
        assert_eq!(errs("x:\n  DATABASE_URL: postgres://u@db:5432/x\n"), Vec::<usize>::new());
        assert_eq!(errs("x:\n  command: [\"redis-server\", \"--requirepass\", \"s3cret\"]\n"), vec![2]);
        assert_eq!(errs("x:\n  command: redis-server --requirepass \"$$REDIS_PASSWORD\"\n"), Vec::<usize>::new());
        assert_eq!(errs("x:\n  command: |\n    run --x\n    curl http://a:b@h/\n"), vec![4]);
        // A comment is not a value.
        assert_eq!(errs("x:\n  image: pg # PASSWORD: lol\n"), Vec::<usize>::new());
    }

    #[test]
    fn ports_open_to_the_network_are_warned() {
        let t = "services:\n  db:\n    ports:\n      - \"5432:5432\"\n      - \"127.0.0.1:6379:6379\"\n      - 0.0.0.0:80:80\n      - \"127.0.0.1:${P:-}:5432\"\n    image: x\n";
        assert_eq!(warns(t), vec![4, 6]);
        assert_eq!(warns("a:\n  ports: [\"80:80\", \"127.0.0.1:81:81\"]\n"), vec![2]);
        assert_eq!(warns("a:\n  ports:\n    - target: 80\n      host_ip: 0.0.0.0\n"), vec![4]);
        assert_eq!(warns("a:\n  container_name: pg\n"), vec![2]);
        assert!(errs("a:\n  ports:\n    - \"5432:5432\"\n").is_empty());
    }

    #[test]
    fn errors_text_joins_lines() {
        let f = lint("x:\n  SECRET: a\n");
        assert_eq!(errors_text("compose.yaml", &f).unwrap(), format!("compose.yaml line 2: `SECRET` has a secret value written in the file: {SECRET_FIX}."));
        assert!(errors_text("c", &lint("a:\n  ports: [\"80:80\"]\n")).is_none());
    }
}
