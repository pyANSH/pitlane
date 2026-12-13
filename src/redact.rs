//! Anything an app printed goes through here before an agent sees it (MCP logs, diagnose, make_it_work).
//! 1. Every value in the vault (all projects and groups, every environment) is replaced by `[NAME]`.
//! 2. Shapes that are secrets wherever they come from: private keys, `scheme://user:PASSWORD@`, bearer tokens and
//!    well-known token prefixes (sk-ant-, ghp_, github_pat_, AKIA, xox?-, sk_live_, JWTs ...), `name=value` pairs
//!    whose name says secret, `mysql -pPASSWORD`, webhook URLs.
//!
//! What this is: a guard against accidents. Each vault value is hidden in the forms a program commonly prints it
//! (as is, upper and lower case, base64, base64url, hex, URL-encoded). It does NOT stop code an agent wrote from
//! encoding a value in a way nobody listed; the command and start gates are what stand in the way of that.

use crate::engine::Engine;

const COMMON: &[&str] = &[
    "postgres", "postgresql", "mongodb", "redis", "valkey", "mysql", "mariadb", "sqlite", "public", "default", "http",
    "https", "development", "production", "staging", "testing", "localhost", "127.0.0.1", "0.0.0.0", "true", "false",
    "null", "none",
];

pub fn worth_hiding(v: &str) -> bool {
    v.len() >= 6 && !v.chars().all(|c| c.is_ascii_digit()) && !COMMON.iter().any(|c| c.eq_ignore_ascii_case(v))
}

/// Does a variable's NAME say its value is a secret (`DB_PASS`, `API_TOKEN`, `PIN`, `pwd`)?
pub fn secret_name(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    ["pass", "secret", "token", "key", "pwd"].iter().any(|x| l.contains(x)) || l == "pin" || l.ends_with("_pin") || l.ends_with("-pin")
}

/// `worth_hiding`, but a short value (4 or 5 characters, digits too: a PIN) is hidden when its name looks secret.
pub fn worth_hiding_named(name: &str, v: &str) -> bool {
    worth_hiding(v) || (secret_name(name) && v.len() >= 4 && !COMMON.iter().any(|c| c.eq_ignore_ascii_case(v)))
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(b: &[u8], url: bool, pad: bool) -> String {
    let mut out = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            let ch = B64[(n >> (18 - 6 * i) & 63) as usize] as char;
            out.push(if url { ch.replace_with_url() } else { ch });
        }
        if pad {
            out.extend(std::iter::repeat_n('=', 3 - c.len()));
        }
    }
    out
}

trait UrlSafe {
    fn replace_with_url(self) -> char;
}

impl UrlSafe for char {
    fn replace_with_url(self) -> char {
        match self {
            '+' => '-',
            '/' => '_',
            c => c,
        }
    }
}

fn pct_encode(v: &str, upper_hex: bool, plus: bool) -> String {
    let mut out = String::new();
    for b in v.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            b' ' if plus => out.push('+'),
            _ if upper_hex => out.push_str(&format!("%{b:02X}")),
            _ => out.push_str(&format!("%{b:02x}")),
        }
    }
    out
}

/// The other shapes one value turns up in: upper and lower case, base64 and base64url (with and without padding), hex
/// (both cases) and URL-encoded (both cases of the hex digits, and `+` for spaces). The value itself is not in the list.
pub fn forms(v: &str) -> Vec<String> {
    if v.len() > 16 * 1024 {
        return vec![];
    }
    let b = v.as_bytes();
    let hex = crate::vault::hex(b);
    let mut all = vec![
        v.to_uppercase(),
        v.to_lowercase(),
        base64(b, false, true),
        base64(b, false, false),
        base64(b, true, true),
        base64(b, true, false),
        hex.to_uppercase(),
        hex,
        pct_encode(v, true, false),
        pct_encode(v, false, false),
    ];
    if v.contains(' ') {
        all.push(pct_encode(v, true, true));
    }
    // As a JSON string (quotes, backslashes, line breaks, control characters escaped), plain and with the characters
    // Go-style encoders also escape (`<`, `>`, `&`).
    if let Ok(j) = serde_json::to_string(v) {
        let j = j[1..j.len() - 1].to_string();
        if v.contains(['<', '>', '&']) {
            all.push(j.replace('<', "\\u003c").replace('>', "\\u003e").replace('&', "\\u0026"));
        }
        all.push(j);
    }
    // After a `user:` in HTTP Basic (`base64("user:" + value)`): the value starts one or two bytes into a base64
    // group, so what is left of the encoding is the base64 of the value without its first one or two bytes.
    for skip in 1..=2 {
        if b.len() >= skip + 6 && v.is_char_boundary(skip) {
            for (url, pad) in [(false, true), (false, false), (true, true), (true, false)] {
                all.push(base64(&b[skip..], url, pad));
            }
        }
    }
    all.retain(|f| f != v);
    all.sort();
    all.dedup();
    all
}

/// Every (name, value) Forge holds, longest values first so a value containing another is replaced whole.
pub fn known_secrets(e: &Engine) -> Vec<(String, String)> {
    known_secrets_by(e, worth_hiding_named)
}

fn known_secrets_by(e: &Engine, keep: fn(&str, &str) -> bool) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    let hide = |(n, v): &(String, String)| keep(n, v);
    let mut owners: Vec<String> = e.store.projects().iter().map(|p| format!("project:{}", p.id)).collect();
    owners.extend(e.store.groups().iter().map(|g| format!("group:{}", g.id)));
    owners.extend(e.store.services(None).iter().map(|s| format!("service:{}", s.id)));
    // A worktree instance's own values (its connection URLs) live under `instance:<id>` (`instances::vault_owner`).
    owners.extend(crate::instances::all(e).iter().map(|i| format!("instance:{}", i.id)));
    for o in owners {
        for env in e.vault.envs(&o) {
            if let Ok(m) = e.vault.values(&o, &env) {
                out.extend(m.into_iter().filter(hide));
            }
        }
    }
    // Values only kept in env files Forge holds (never imported, or Forge's value kept on a move).
    out.extend(crate::ext::envplus::files::blob_values(e).into_iter().filter(hide));
    // The password inside a connection URL on its own: an app gets it alone through a derived name (`{password}`).
    let pws: Vec<(String, String)> = out
        .iter()
        .filter(|(_, v)| v.contains("://") && v.contains('@'))
        .filter_map(|(n, v)| crate::containers::url_parts(v).map(|u| (n.clone(), u.password)))
        .filter(|(_, p)| worth_hiding(p))
        .collect();
    out.extend(pws);
    with_lines(&mut out);
    out.extend(derived(&out));
    out.sort_by_key(|(_, v)| std::cmp::Reverse(v.len()));
    let mut seen = std::collections::HashSet::new();
    out.retain(|(_, v)| seen.insert(v.clone()));
    out
}

/// Each value's other forms (`forms`), under the same name. A form is only kept when it is as long as the shortest
/// value this module hides (a 4-character PIN's base64 is longer; its upper-case form is not worth hiding).
fn derived(values: &[(String, String)]) -> Vec<(String, String)> {
    values
        .iter()
        .flat_map(|(n, v)| {
            let min = if worth_hiding(v) { 6 } else { 4 };
            forms(v).into_iter().filter(move |f| f.len() >= min && !COMMON.iter().any(|c| c.eq_ignore_ascii_case(f))).map(move |f| (n.clone(), f))
        })
        .collect()
}

/// Multi-line values (PEM keys, JSON) usually reach a log one line at a time: each line worth hiding is hidden on its
/// own too, after the whole value (longest first).
fn with_lines(out: &mut Vec<(String, String)>) {
    let mut extra = vec![];
    for (n, v) in out.iter() {
        if v.contains('\n') {
            for l in v.split('\n').map(|l| l.trim_end_matches('\r').trim()) {
                if worth_hiding(l) && !l.starts_with("-----") {
                    extra.push((n.clone(), l.to_string()));
                }
            }
        }
    }
    out.extend(extra);
}

pub fn redact(text: &str, secrets: &[(String, String)]) -> String {
    let mut s = text.to_string();
    for (n, v) in secrets {
        if s.contains(v.as_str()) {
            s = s.replace(v.as_str(), &format!("[{n}]"));
        }
    }
    scrub(&s)
}

fn is_tok(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '~' | '+' | '/' | '=')
}

/// Pattern-based scrubbing (no regex engine).
pub fn scrub(text: &str) -> String {
    let mut s = text.to_string();
    // private key blocks
    while let Some(a) = s.find("-----BEGIN ") {
        let Some(k) = s[a..].find("PRIVATE KEY-----") else { break };
        let end = s[a + k..].find("-----END ").and_then(|e| s[a + k + e..].find("PRIVATE KEY-----").map(|x| a + k + e + x + 16)).unwrap_or(s.len());
        s.replace_range(a..end, "[private key]");
    }
    // scheme://user:password@host
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let token_end = tail.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '<' | '>')).unwrap_or(tail.len());
        let std_end = tail[..token_end].find(['/', '?', '#']).unwrap_or(token_end);
        // The password may hold a `/` (common in base64): the userinfo then ends at the LAST `@` of the whole word, as
        // long as what sits between the colon and that `@` isn't a query string (an e-mail address in a URL).
        let wide = tail[..token_end].rfind('@').filter(|at| *at > std_end && tail[..std_end].find(':').is_some_and(|c| !tail[c..*at].contains(['?', '#', '=', '&'])));
        let (at, auth_end) = match wide {
            Some(at) => (Some(at), tail[at..token_end].find(['/', '?', '#']).map_or(token_end, |x| at + x)),
            None => (tail[..std_end].rfind('@'), std_end),
        };
        let auth = &tail[..auth_end];
        if let Some(at) = at
            && let Some(colon) = auth[..at].find(':')
            && !auth[colon + 1..at].starts_with('[')
        {
            out.push_str(&auth[..colon + 1]);
            out.push_str("[redacted]");
            out.push_str(&auth[at..]);
            rest = &tail[auth_end..];
        } else {
            rest = tail;
        }
    }
    out.push_str(rest);
    s = out;
    // bearer/basic/token <long>
    for (kw, min) in [("bearer ", 8), ("basic ", 16), ("token ", 16)] {
        let mut from = 0;
        // Any case (`BEARER`, `Bearer`): ASCII lower-casing keeps every byte position.
        while let Some(i) = s.to_ascii_lowercase()[from..].find(kw) {
            let st = from + i + kw.len();
            let len = s[st..].chars().take_while(|c| is_tok(*c)).map(|c| c.len_utf8()).sum::<usize>();
            if len >= min && !s[st..].starts_with('[') {
                s.replace_range(st..st + len, "[redacted]");
            }
            from = st;
        }
    }
    s = webhooks(&s);
    s = assignments(&s);
    s = password_flags(&s);
    // well-known prefixes
    for (pfx, min) in [
        ("sk-ant-", 8), ("sk-proj-", 20), ("sk-", 20), ("ghp_", 20), ("gho_", 20), ("ghu_", 20), ("ghs_", 20), ("ghr_", 20),
        ("github_pat_", 20), ("glpat-", 20), ("xoxb-", 10), ("xoxp-", 10), ("xoxa-", 10), ("xoxr-", 10), ("xoxs-", 10),
        ("tskey-", 10), ("AKIA", 16), ("ASIA", 16), ("AIza", 35), ("sk_live_", 16), ("sk_test_", 16), ("rk_live_", 16),
        ("rk_test_", 16), ("eyJ", 30), ("whsec_", 16), ("npm_", 20), ("SG.", 20), ("ya29.", 20), ("GOCSPX-", 16),
        ("shpat_", 20), ("shpca_", 20), ("shpss_", 20), ("dop_v1_", 20), ("hf_", 20), ("pypi-", 20), ("dckr_pat_", 16),
        ("glsa_", 20), ("sq0csp-", 20), ("fo1_", 20), ("lin_api_", 20),
    ] {
        let mut from = 0;
        while let Some(i) = s[from..].find(pfx) {
            let st = from + i;
            let boundary = st == 0 || !s[..st].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric());
            let len = s[st + pfx.len()..].chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')).count();
            if boundary && len >= min && (pfx != "eyJ" || matches!(s[st..st + pfx.len() + len].matches('.').count(), 2 | 4)) {
                s.replace_range(st..st + pfx.len() + len, "[token]");
                from = st + 7;
            } else {
                from = st + pfx.len();
            }
        }
    }
    s
}

/// Chat webhook URLs are the secret: everything after the fixed part.
fn webhooks(s: &str) -> String {
    let mut s = s.to_string();
    for marker in ["hooks.slack.com/services/", "discord.com/api/webhooks/", "discordapp.com/api/webhooks/", "outlook.office.com/webhook/"] {
        let mut from = 0;
        while let Some(i) = s[from..].find(marker) {
            let st = from + i + marker.len();
            let len = s[st..].bytes().take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'@' | b'.')).count();
            if len >= 8 && !s[st..].starts_with('[') {
                s.replace_range(st..st + len, "[redacted]");
            }
            from = st;
        }
    }
    s
}

fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')
}

/// `password=hunter22`, `--token abc` is not caught (no separator) but `--token=abc`, `?api_key=abc&x=1`,
/// `"secret": "abc"` and `AccountKey=abc` are: a name that says secret (`pass|secret|token|key|pwd`) followed by `=`,
/// or by `:` when the name is quoted or written like a variable (`API_KEY: abc`). The value runs to the next space,
/// `&`, `;`, `,` or quote and is replaced; values that are already a `[NAME]`, a `$VAR`, a `<placeholder>` or
/// shorter than 4 characters are left.
fn assignments(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let (mut last, mut i) = (0, 0);
    while i < b.len() {
        if !matches!(b[i], b'=' | b':') {
            i += 1;
            continue;
        }
        let mut name_end = i;
        let quoted = i > 0 && matches!(b[i - 1], b'"' | b'\'');
        if quoted {
            name_end -= 1;
        }
        let mut name_start = name_end;
        while name_start > 0 && name_byte(b[name_start - 1]) {
            name_start -= 1;
        }
        let name = &s[name_start..name_end];
        let sep_ok = b[i] == b'=' || quoted || name.contains(['_', '-', '.']);
        if name.is_empty() || !secret_name(name) || !sep_ok {
            i += 1;
            continue;
        }
        let mut k = i + 1;
        while k < b.len() && b[k] == b' ' {
            k += 1;
        }
        let (start, end) = match b.get(k) {
            Some(q @ (b'"' | b'\'')) => {
                let st = k + 1;
                (st, s[st..].find(*q as char).map_or(s.len(), |x| st + x))
            }
            Some(_) => (k, s[k..].find(|c: char| c.is_whitespace() || matches!(c, '&' | ';' | ',' | '"' | '\'' | '`' | ')' | '}')).map_or(s.len(), |x| k + x)),
            None => break,
        };
        let v = &s[start..end];
        let skip = v.len() < 4
            || v.starts_with(['[', '$', '{', '<', '*', '%', '#'])
            || v.starts_with("//")
            || ["true", "false", "null", "none", "undefined", "string", "required", "optional", "string,"].iter().any(|x| v.eq_ignore_ascii_case(x));
        if skip {
            i += 1;
            continue;
        }
        out.push_str(&s[last..start]);
        out.push_str("[redacted]");
        last = end;
        i = end;
    }
    out.push_str(&s[last..]);
    out
}

/// `mysql -uroot -pHunter99`: the attached password of a database or ssh client (a detached `-p 3000` is a port).
fn password_flags(s: &str) -> String {
    const CLIENTS: [&str; 6] = ["mysql", "mariadb", "mysqldump", "mysqladmin", "sshpass", "mysqlpump"];
    let mut out = String::with_capacity(s.len());
    for line in s.split_inclusive('\n') {
        let low = line.to_ascii_lowercase();
        if !CLIENTS.iter().any(|c| low.contains(c)) {
            out.push_str(line);
            continue;
        }
        let mut first = true;
        for word in line.split_inclusive(' ') {
            let bare = word.trim_end_matches([' ', '\n', '\r']);
            let tail = &word[bare.len()..];
            match bare.strip_prefix("-p") {
                Some(pw) if !first && pw.trim_matches(['"', '\'']).len() >= 4 && !pw.chars().all(|c| c.is_ascii_digit()) && !pw.starts_with(['[', '-']) => {
                    out.push_str("-p[redacted]");
                    out.push_str(tail);
                }
                _ => out.push_str(word),
            }
            first = false;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_escaped_and_basic_auth_forms_of_a_canary_are_hidden() {
        let canary = "can\"ary\\pa55\nword<&>9137";
        let sec = vec![("DB_PASS".to_string(), canary.to_string())];
        let list: Vec<(String, String)> = sec.iter().cloned().chain(derived(&sec)).collect();
        let json = serde_json::to_string(&serde_json::json!({"x": canary})).unwrap();
        assert!(!redact(&json, &list).contains("pa55"), "{}", redact(&json, &list));
        assert!(!redact(r#"{"x":"can\"ary\\pa55\nword\u003c\u0026\u003e9137"}"#, &list).contains("pa55"));
        // `Authorization: Basic base64("user:" + value)` for users of every length.
        let pw = "Zk9xQ2LmVb7Tt";
        let sec = vec![("PW".to_string(), pw.to_string())];
        let list: Vec<(String, String)> = sec.iter().cloned().chain(derived(&sec)).collect();
        for user in ["a", "ab", "abc", "admin", "postgres"] {
            let header = format!("Authorization: Basic {}", base64(format!("{user}:{pw}").as_bytes(), false, true));
            let out = redact(&header, &list);
            assert!(out.contains("[PW]"), "{user}: {out}");
        }
    }

    #[test]
    fn every_encoded_form_of_a_canary_is_hidden() {
        let canary = "Canary Pa55/word+9137";
        let sec = vec![("DB_PASS".to_string(), canary.to_string())];
        let mut all = forms(canary);
        all.push(canary.to_string());
        assert!(all.len() >= 10, "{all:?}");
        // known_secrets would hold the value and each form; the redaction here is what it does with that list.
        let list: Vec<(String, String)> = sec.iter().cloned().chain(derived(&sec)).collect();
        for f in &all {
            let out = redact(&format!("line one {f} line two"), &list);
            assert!(!out.contains(f.as_str()) && out.contains("[DB_PASS]"), "{f} -> {out}");
        }
        assert!(all.contains(&"Q2FuYXJ5IFBhNTUvd29yZCs5MTM3".to_string()), "base64");
        assert!(all.iter().any(|f| f == "Canary%20Pa55%2Fword%2B9137"), "url-encoded");
        assert!(all.contains(&canary.to_uppercase()) && all.contains(&canary.to_lowercase()));
        assert!(all.iter().any(|f| f == &crate::vault::hex(canary.as_bytes())), "hex");
        // base64url of bytes that need the url alphabet.
        assert_eq!(base64(&[0xfb, 0xff, 0xfe], true, true), "-__-");
        assert_eq!(base64(&[0xfb, 0xff, 0xfe], false, true), "+//+");
        assert_eq!(base64(b"ab", false, true), "YWI=");
        assert_eq!(base64(b"ab", true, false), "YWI");
    }

    #[test]
    fn short_values_are_hidden_when_the_name_says_secret() {
        assert!(worth_hiding_named("CARD_PIN", "4821"));
        assert!(worth_hiding_named("DB_PASS", "ab12"));
        assert!(!worth_hiding_named("PORT", "4821"));
        assert!(!worth_hiding_named("DB_PASS", "ab"));
        let sec = vec![("CARD_PIN".to_string(), "4821".to_string())];
        let list: Vec<(String, String)> = sec.iter().cloned().chain(derived(&sec)).collect();
        assert_eq!(redact("pin 4821 ok", &list), "pin [CARD_PIN] ok");
    }

    #[test]
    fn common_secret_shapes_are_scrubbed() {
        let c = "CanaryValue99xyz";
        for (text, gone) in [
            (format!("connect password={c}&x=1"), c),
            (format!("GET /x?api_key={c} 200"), c),
            (format!("{{\"client_secret\": \"{c}\"}}"), c),
            (format!("DefaultEndpointsProtocol=https;AccountKey={c};x=1"), c),
            (format!("--password={c} --port 5432"), c),
            (format!("API_TOKEN: {c}"), c),
            (format!("mysql -uroot -p{c} -h db"), c),
            (format!("Authorization: BEARER {c}"), c),
            (format!("postgres://app:ab/cd{c}@db/x"), c),
            (format!("postgres://app:p@ss{c}@db:5432/x"), c),
            (format!("post https://hooks.slack.com/services/T0000/B0000/{c} done"), c),
            (format!("npm_{c}0000"), c),
            (format!("whsec_{c}"), c),
            (format!("hf_{c}{c}"), c),
            (format!("SG.{c}.{c}"), c),
            (format!("eyJhbGciOiJSUzI1NiJ9.{c}.{c}.{c}.{c}"), c),
        ] {
            let out = scrub(&text);
            assert!(!out.contains(gone), "{text} -> {out}");
        }
        // What is not a secret stays readable.
        for text in ["keyboard=us layout", "port=5432 host=db", "key=[API_KEY]", "token=$TOKEN", "password=<your password>", "pwd=/home/a", "Total: 12:30:15", "https://host:8080/path?email=a@b.com", "run -p 3000", "mysql -p 3306 -h x"] {
            let want = if text == "pwd=/home/a" { scrub(text) } else { text.to_string() };
            assert_eq!(scrub(text), want, "{text}");
        }
        assert_eq!(scrub("pwd=/home/a"), "pwd=[redacted]", "the name says secret: a value is a value");
        assert_eq!(scrub("postgres://app:ab/cdEFgh12xy@db/x"), "postgres://app:[redacted]@db/x");
    }

    #[test]
    fn scrubs() {
        let sec = vec![("DB_PASS".to_string(), "s3cretValue".to_string())];
        assert_eq!(redact("pw=s3cretValue ok", &sec), "pw=[DB_PASS] ok");
        assert_eq!(scrub("url postgres://app:hunter22@127.0.0.1:5432/db"), "url postgres://app:[redacted]@127.0.0.1:5432/db");
        assert_eq!(scrub("Authorization: Bearer abcdefghijklmnopqrstuvwxyz"), "Authorization: Bearer [redacted]");
        assert_eq!(scrub("key sk-ant-api03-AAAAAAAAAAAA end"), "key [token] end");
        assert_eq!(scrub("AKIAABCDEFGHIJKLMNOP"), "[token]");
        assert_eq!(scrub("-----BEGIN RSA PRIVATE KEY-----\nMIIE\n-----END RSA PRIVATE KEY-----\nafter"), "[private key]\nafter");
        assert_eq!(scrub("http://localhost:3000/x"), "http://localhost:3000/x");
        assert!(!worth_hiding("postgres"));
        assert!(!worth_hiding("12345678"));
    }


}
