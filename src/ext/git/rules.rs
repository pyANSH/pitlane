//! Pure parts of git profiles: what Forge writes (includeIf rules, a profile's own gitconfig, SSH host aliases),
//! how it reads what is already there (gitconfig, ~/.ssh/config, gh's hosts.yml) and which profile a repo belongs to.
//! No I/O here, so every rule is unit-tested.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const BEGIN: &str = "# >>> forge (managed by Forge: edit in Forge's Git page, not here)";
pub const END: &str = "# <<< forge";

pub const KNOWN_HOSTS: &[(&str, &str)] = &[("github", "github.com"), ("bitbucket", "bitbucket.org"), ("gitlab", "gitlab.com")];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Host {
    /// `github`, `bitbucket`, `gitlab` or `custom`.
    pub kind: String,
    pub hostname: String,
}

impl Host {
    pub fn of(hostname: &str) -> Host {
        let h = hostname.trim().to_ascii_lowercase();
        let kind = KNOWN_HOSTS.iter().find(|(_, n)| *n == h).map(|(k, _)| *k).unwrap_or("custom");
        Host { kind: kind.into(), hostname: h }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Profile {
    pub name: String,
    pub author_name: String,
    pub author_email: String,
    /// The private key's path (`~/.ssh/id_ed25519_work`); Forge never reads it, only its `.pub`.
    pub key_path: String,
    pub hosts: Vec<Host>,
    pub gh_account: Option<String>,
    /// Folders whose repos use this profile (`~/projects/work`).
    pub folder_rules: Vec<String>,
    /// Remote URL patterns (`github.com:acme/*`); git 2.36+.
    pub remote_rules: Vec<String>,
    /// SSH commit signing with the same key (git 2.34+).
    pub signing: bool,
}

pub fn valid_name(n: &str) -> bool {
    let b = n.as_bytes();
    !b.is_empty() && b.len() <= 31 && b[0].is_ascii_lowercase() && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

fn valid_hostname(h: &str) -> bool {
    !h.is_empty() && h.len() <= 253 && h.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-')
}

/// Checks a profile and tidies it (trimmed fields, lower-case hosts, no empty rules).
pub fn validate(p: &mut Profile) -> Result<(), String> {
    p.name = p.name.trim().to_string();
    p.author_name = p.author_name.trim().to_string();
    p.author_email = p.author_email.trim().to_string();
    p.key_path = p.key_path.trim().to_string();
    if !valid_name(&p.name) {
        return Err("profile name: lower-case letters, digits and dashes, starting with a letter (up to 31)".into());
    }
    if p.author_name.is_empty() || p.author_name.len() > 200 || p.author_name.contains(['\n', '\r']) {
        return Err("author name is required (one line)".into());
    }
    let at = p.author_email.find('@');
    if at.is_none_or(|i| i == 0 || i + 1 == p.author_email.len()) || p.author_email.contains(char::is_whitespace) {
        return Err(format!("`{}` is not an email address", p.author_email));
    }
    if p.key_path.is_empty() || p.key_path.contains(['\n', '\r', '"']) {
        return Err("key path is required (like ~/.ssh/id_ed25519_work)".into());
    }
    for h in p.hosts.iter_mut() {
        *h = Host { kind: if h.kind.is_empty() { Host::of(&h.hostname).kind } else { h.kind.clone() }, hostname: h.hostname.trim().to_ascii_lowercase() };
        if !valid_hostname(&h.hostname) {
            return Err(format!("`{}` is not a host name", h.hostname));
        }
    }
    p.hosts.dedup_by(|a, b| a.hostname == b.hostname);
    if p.hosts.len() > 10 {
        return Err("at most 10 hosts".into());
    }
    p.gh_account = p.gh_account.as_ref().map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
    if let Some(a) = &p.gh_account
        && !valid_owner(a)
    {
        return Err(format!("`{a}` is not a GitHub account name"));
    }
    for v in [&mut p.folder_rules, &mut p.remote_rules] {
        *v = v.iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
        if v.len() > 20 || v.iter().any(|s| s.contains(['\n', '\r', '"'])) {
            return Err("at most 20 rules, one per line, no quotes".into());
        }
    }
    Ok(())
}

/// GitHub logins and org names.
pub fn valid_owner(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && b.len() <= 39 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
}

// paths ----------------------------------------------------------------------------------------------------------

/// `~/x` -> `<home>/x`, always with `/` (git and ssh read `/` on every OS).
pub fn expand_home(p: &str, home: &str) -> String {
    let home = slash(home);
    let home = home.trim_end_matches('/');
    let p = p.trim();
    if p == "~" {
        return home.to_string();
    }
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        return format!("{home}/{}", slash(rest));
    }
    slash(p)
}

pub fn slash(p: &str) -> String {
    p.replace('\\', "/")
}

/// `<home>/x` -> `~/x` for display.
pub fn tilde(p: &str, home: &str) -> String {
    let p = slash(p);
    let home = slash(home);
    let home = home.trim_end_matches('/');
    match p.strip_prefix(home) {
        Some(rest) if !home.is_empty() && rest.starts_with('/') => format!("~{rest}"),
        _ => p,
    }
}

/// A folder rule as `gitdir:` wants it: absolute, `/`, trailing slash (matches every repo below).
pub fn gitdir_pattern(folder: &str, home: &str) -> String {
    format!("{}/", expand_home(folder, home).trim_end_matches('/'))
}

/// Windows and macOS file systems ignore case, so the rule should too.
pub fn gitdir_keyword(os: &str) -> &'static str {
    if os == "linux" { "gitdir" } else { "gitdir/i" }
}

/// `github.com:org/*` -> the `hasconfig:remote.*.url:` patterns for each URL form.
pub fn remote_url_patterns(rule: &str) -> Vec<String> {
    let r = rule.trim();
    if ["https://", "http://", "ssh://", "git://"].iter().any(|s| r.starts_with(s)) || r.starts_with("git@") {
        return vec![r.to_string()];
    }
    let Some(i) = r.find([':', '/']) else { return vec![r.to_string()] };
    let (host, path) = (&r[..i], &r[i + 1..]);
    if host.is_empty() || path.is_empty() {
        return vec![r.to_string()];
    }
    vec![format!("git@{host}:{path}"), format!("https://{host}/{path}"), format!("ssh://git@{host}/{path}")]
}

pub fn ssh_alias(profile: &str, host: &Host) -> String {
    format!("{profile}.{}", host.hostname)
}

/// `git version 2.43.0.windows.1` -> (2, 43).
pub fn git_version(v: &str) -> Option<(u32, u32)> {
    let s = v.trim().trim_start_matches("git version").trim();
    let mut it = s.split('.');
    let maj = it.next()?.trim().parse().ok()?;
    let min = it.next()?.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()?;
    Some((maj, min))
}

pub fn supports_remote_rules(v: Option<(u32, u32)>) -> bool {
    v.is_some_and(|v| v >= (2, 36))
}

pub fn supports_ssh_signing(v: Option<(u32, u32)>) -> bool {
    v.is_some_and(|v| v >= (2, 34))
}

// writing gitconfig ----------------------------------------------------------------------------------------------

/// A gitconfig value: backslashes and quotes escaped, quoted when it has comment characters or edge spaces.
pub fn gc_value(v: &str) -> String {
    let e = v.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n").replace('\t', "\\t");
    if e.contains(['#', ';']) || e.starts_with(' ') || e.ends_with(' ') { format!("\"{e}\"") } else { e }
}

fn gc_sub(v: &str) -> String {
    v.replace('\\', "\\\\").replace('"', "\\\"")
}

/// The command git runs for SSH with this key (the same form workspaces use).
pub fn ssh_command(key_abs: &str) -> String {
    format!("ssh -i \"{}\" -o IdentitiesOnly=yes", slash(key_abs))
}

/// Forge's block for the global gitconfig: one includeIf per folder rule and per remote rule.
pub fn gitconfig_block(profiles: &[Profile], home: &str, os: &str, file_of: &dyn Fn(&str) -> String) -> String {
    let mut l = vec![BEGIN.to_string()];
    let kw = gitdir_keyword(os);
    for p in profiles {
        let file = gc_value(&file_of(&p.name));
        for f in &p.folder_rules {
            l.push(format!("[includeIf \"{kw}:{}\"]", gc_sub(&gitdir_pattern(f, home))));
            l.push(format!("\tpath = {file}"));
        }
        for r in &p.remote_rules {
            for u in remote_url_patterns(r) {
                l.push(format!("[includeIf \"hasconfig:remote.*.url:{}\"]", gc_sub(&u)));
                l.push(format!("\tpath = {file}"));
            }
        }
    }
    l.push(END.to_string());
    l.join("\n")
}

/// A profile's own file: identity, its key for SSH, optional SSH signing (left out when git is too old for it:
/// git < 2.34 fails every command on `gpg.format = ssh`).
pub fn profile_gitconfig(p: &Profile, home: &str, ssh_signing: bool) -> String {
    let key = expand_home(&p.key_path, home);
    let signing = p.signing && ssh_signing;
    let mut l = vec![
        format!("# Forge git profile \"{}\" (managed by Forge)", p.name),
        "[user]".into(),
        format!("\tname = {}", gc_value(&p.author_name)),
        format!("\temail = {}", gc_value(&p.author_email)),
    ];
    if signing {
        l.push(format!("\tsigningkey = {}", gc_value(&format!("{key}.pub"))));
    }
    l.push("[core]".into());
    l.push(format!("\tsshCommand = {}", gc_value(&ssh_command(&key))));
    if signing {
        l.extend(["[gpg]".into(), "\tformat = ssh".into(), "[commit]".into(), "\tgpgsign = true".into()]);
    }
    l.join("\n") + "\n"
}

fn ssh_arg(v: &str) -> String {
    if v.contains(' ') { format!("\"{v}\"") } else { v.to_string() }
}

/// Forge's block for ~/.ssh/config: one alias per profile and host.
pub fn ssh_block(profiles: &[Profile], home: &str) -> String {
    let mut l = vec![BEGIN.to_string()];
    for p in profiles {
        for h in &p.hosts {
            l.push(format!("Host {}", ssh_alias(&p.name, h)));
            l.push(format!("    HostName {}", h.hostname));
            l.push("    User git".into());
            l.push(format!("    IdentityFile {}", ssh_arg(&expand_home(&p.key_path, home))));
            l.push("    IdentitiesOnly yes".into());
            l.push(String::new());
        }
    }
    if l.last().is_some_and(|x| x.is_empty()) {
        l.pop();
    }
    l.push(END.to_string());
    l.join("\n")
}

fn squeeze(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut nl = 0;
    for c in s.chars() {
        if c == '\n' {
            nl += 1;
            if nl > 2 {
                continue;
            }
        } else {
            nl = 0;
        }
        out.push(c);
    }
    out
}

/// The text with Forge's block replaced (or added at the end); `None` removes it.
pub fn with_managed_block(text: &str, block: Option<&str>) -> String {
    let text = text.replace("\r\n", "\n");
    let rest = match managed_range(&text) {
        Some((a, b)) => squeeze(&format!("{}{}", &text[..a], &text[b..])),
        None => text,
    };
    let rest = rest.trim_end();
    match block {
        None if rest.is_empty() => String::new(),
        None => format!("{rest}\n"),
        Some(b) if rest.is_empty() => format!("{b}\n"),
        Some(b) => format!("{rest}\n\n{b}\n"),
    }
}

fn managed_range(text: &str) -> Option<(usize, usize)> {
    let a = text.find(BEGIN)?;
    let e = text[a..].find(END)? + a + END.len();
    Some((a, e))
}

pub fn managed_block_of(text: &str) -> Option<String> {
    managed_range(text).map(|(a, b)| text[a..b].to_string())
}

// reading gitconfig ----------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Lower-case section (`user`, `includeif`).
    pub section: String,
    /// Subsection as written (`gitdir:~/work/`).
    pub sub: Option<String>,
    /// Lower-case key.
    pub key: String,
    pub value: String,
}

/// A small gitconfig reader: sections, subsections, quoted values, escapes and comments.
pub fn parse_gitconfig(text: &str) -> Vec<Entry> {
    let mut out = vec![];
    let (mut section, mut sub): (String, Option<String>) = (String::new(), None);
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let mut rest = line;
        if let Some(h) = line.strip_prefix('[') {
            // `[section "sub"]` or `[section.sub]` or `[section]`, then maybe `key = value` on the same line.
            let mut name = String::new();
            let mut s: Option<String> = None;
            let mut chars = h.char_indices().peekable();
            let mut end = h.len();
            while let Some((i, c)) = chars.next() {
                match c {
                    ']' => {
                        end = i + 1;
                        break;
                    }
                    '"' => {
                        let mut v = String::new();
                        while let Some((_, c)) = chars.next() {
                            match c {
                                '\\' => {
                                    if let Some((_, n)) = chars.next() {
                                        v.push(n)
                                    }
                                }
                                '"' => break,
                                _ => v.push(c),
                            }
                        }
                        s = Some(v);
                    }
                    c if c.is_whitespace() => {}
                    c => name.push(c),
                }
            }
            if s.is_none()
                && let Some((a, b)) = name.split_once('.')
            {
                s = Some(b.to_string());
                name = a.to_string();
            }
            section = name.to_ascii_lowercase();
            sub = s;
            rest = h[end.min(h.len())..].trim();
            if rest.is_empty() || rest.starts_with('#') || rest.starts_with(';') {
                continue;
            }
        }
        let (key, val) = match rest.find(['=']) {
            Some(i) => (rest[..i].trim(), Some(&rest[i + 1..])),
            None => (rest.split_whitespace().next().unwrap_or(""), None),
        };
        if key.is_empty() || section.is_empty() {
            continue;
        }
        out.push(Entry { section: section.clone(), sub: sub.clone(), key: key.to_ascii_lowercase(), value: val.map(parse_value).unwrap_or_else(|| "true".into()) });
    }
    out
}

fn parse_value(v: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut pending_ws = String::new();
    let mut chars = v.trim_start().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                out.push_str(&pending_ws);
                pending_ws.clear();
                quoted = !quoted;
            }
            '\\' => {
                out.push_str(&pending_ws);
                pending_ws.clear();
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('b') => {
                        out.pop();
                    }
                    Some(x) => out.push(x),
                    None => {}
                }
            }
            '#' | ';' if !quoted => break,
            c if c.is_whitespace() && !quoted => pending_ws.push(c),
            c => {
                out.push_str(&pending_ws);
                pending_ws.clear();
                out.push(c);
            }
        }
    }
    out
}

/// The last value of `section.key` outside any subsection.
pub fn get(entries: &[Entry], section: &str, key: &str) -> Option<String> {
    entries.iter().rev().find(|e| e.section == section && e.sub.is_none() && e.key == key).map(|e| e.value.clone())
}

/// The global `user.email` outside Forge's block.
pub fn global_email(text: &str) -> Option<String> {
    get(&parse_gitconfig(&with_managed_block(text, None)), "user", "email").filter(|s| !s.is_empty())
}

pub fn global_name(text: &str) -> Option<String> {
    get(&parse_gitconfig(&with_managed_block(text, None)), "user", "name").filter(|s| !s.is_empty())
}

/// The gitconfig without `user.email` outside Forge's block: a repo outside every rule then refuses to commit
/// instead of using the wrong address.
pub fn without_global_email(text: &str) -> String {
    let block = managed_block_of(text);
    let outside = with_managed_block(text, None);
    let mut section = String::new();
    let mut kept: Vec<&str> = vec![];
    for l in outside.lines() {
        let t = l.trim_start();
        if let Some(h) = t.strip_prefix('[') {
            section = h.split([']', ' ', '"', '.']).next().unwrap_or("").to_ascii_lowercase();
            let only = h.split(']').next().unwrap_or("").trim();
            if !only.eq_ignore_ascii_case("user") {
                section = format!("{section}:sub");
            }
        }
        let is_email = t.split('=').next().is_some_and(|k| k.trim().eq_ignore_ascii_case("email")) && t.contains('=');
        if section == "user" && is_email {
            continue;
        }
        kept.push(l);
    }
    // A `[user]` header left with nothing under it goes too.
    let mut cleaned: Vec<&str> = vec![];
    for (i, l) in kept.iter().enumerate() {
        if l.trim().eq_ignore_ascii_case("[user]") {
            let next = kept[i + 1..].iter().find(|x| !x.trim().is_empty());
            if next.is_none_or(|n| n.trim_start().starts_with('[')) {
                continue;
            }
        }
        cleaned.push(l);
    }
    with_managed_block(&cleaned.join("\n"), block.as_deref())
}

/// The key after `-i` in an sshCommand (`ssh -i "~/.ssh/id_work" -o ...`).
pub fn key_of_ssh_command(cmd: &str) -> Option<String> {
    let words = shell_words(cmd);
    words.iter().position(|w| w == "-i").and_then(|i| words.get(i + 1).cloned()).or_else(|| words.iter().find_map(|w| w.strip_prefix("-i").filter(|x| !x.is_empty()).map(String::from)))
}

fn shell_words(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    let mut q: Option<char> = None;
    let mut any = false;
    for c in s.chars() {
        match (q, c) {
            (Some(x), c) if c == x => q = None,
            (Some(_), c) => cur.push(c),
            (None, '"' | '\'') => {
                q = Some(c);
                any = true;
            }
            (None, c) if c.is_whitespace() => {
                if !cur.is_empty() || any {
                    out.push(std::mem::take(&mut cur));
                }
                any = false;
            }
            (None, c) => cur.push(c),
        }
    }
    if !cur.is_empty() || any {
        out.push(cur);
    }
    out
}

// ssh config -----------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct SshBlock {
    pub hosts: Vec<String>,
    /// Lower-case option -> value.
    pub options: BTreeMap<String, String>,
    pub text: String,
}

fn ssh_kv(line: &str) -> Option<(String, String)> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    let i = t.find(|c: char| c.is_whitespace() || c == '=').unwrap_or(t.len());
    let k = &t[..i];
    let v = t[i..].trim_start().trim_start_matches('=').trim();
    Some((k.to_string(), v.trim_matches('"').to_string()))
}

/// `Host` blocks outside Forge's block (lines before the first `Host` are not a block).
pub fn parse_ssh_config(text: &str) -> Vec<SshBlock> {
    let outside = with_managed_block(text, None);
    let mut blocks: Vec<SshBlock> = vec![];
    let mut cur: Option<usize> = None;
    for line in outside.split('\n') {
        let kv = ssh_kv(line);
        match &kv {
            Some((k, v)) if k.eq_ignore_ascii_case("host") => {
                blocks.push(SshBlock { hosts: v.split_whitespace().map(String::from).collect(), options: BTreeMap::new(), text: line.to_string() });
                cur = Some(blocks.len() - 1);
            }
            Some((k, _)) if k.eq_ignore_ascii_case("match") => cur = None,
            _ => {
                if let Some(i) = cur {
                    let b = &mut blocks[i];
                    b.text.push('\n');
                    b.text.push_str(line);
                    if let Some((k, v)) = kv
                        && !k.starts_with('#')
                    {
                        b.options.insert(k.to_ascii_lowercase(), v);
                    }
                }
            }
        }
    }
    blocks
}

/// ~/.ssh/config with old blocks for aliases Forge now writes removed (exact duplicates too), then Forge's block,
/// placed above the first block that could also match them (`Host *`, `Match`): ssh takes the first value it finds.
pub fn ssh_config_with_profiles(text: &str, profiles: &[Profile], home: &str) -> String {
    let managed: Vec<String> = profiles.iter().flat_map(|p| p.hosts.iter().map(|h| ssh_alias(&p.name, h))).collect();
    let mut out = with_managed_block(text, None);
    let mut seen: Vec<String> = vec![];
    for b in parse_ssh_config(text) {
        let key = b.text.trim().to_string();
        if (b.hosts.len() == 1 && managed.contains(&b.hosts[0])) || seen.contains(&key) {
            out = out.replacen(&b.text, "", 1);
        }
        seen.push(key);
    }
    let out = squeeze(&out);
    let out = out.trim_start_matches('\n').to_string();
    if managed.is_empty() {
        return with_managed_block(&out, None);
    }
    let block = ssh_block(profiles, home);
    let lines: Vec<&str> = out.split('\n').collect();
    let at = lines.iter().position(|l| match ssh_kv(l) {
        Some((k, _)) if k.eq_ignore_ascii_case("match") => true,
        Some((k, v)) if k.eq_ignore_ascii_case("host") => v.split_whitespace().any(|h| h.contains(['*', '?'])),
        _ => false,
    });
    let Some(mut at) = at else { return with_managed_block(&out, Some(&block)) };
    while at > 0 && lines[at - 1].trim_start().starts_with('#') {
        at -= 1;
    }
    let before = lines[..at].join("\n");
    let before = before.trim_end();
    let after = lines[at..].join("\n");
    let after = after.trim_end();
    format!("{}{block}\n\n{after}\n", if before.is_empty() { String::new() } else { format!("{before}\n\n") })
}

/// Aliases written twice in ~/.ssh/config.
pub fn duplicate_aliases(blocks: &[SshBlock]) -> Vec<String> {
    let mut count: BTreeMap<&str, usize> = BTreeMap::new();
    for b in blocks {
        for h in &b.hosts {
            *count.entry(h).or_default() += 1;
        }
    }
    count.into_iter().filter(|(_, n)| *n > 1).map(|(h, _)| h.to_string()).collect()
}

/// Is `alias` a `Host` in this ssh config (Forge's block included)?
pub fn ssh_has_alias(text: &str, alias: &str) -> bool {
    text.lines().filter_map(ssh_kv).any(|(k, v)| k.eq_ignore_ascii_case("host") && v.split_whitespace().any(|h| h == alias))
}

// gh accounts ----------------------------------------------------------------------------------------------------

/// Accounts gh is logged in with on github.com (`hosts.yml`), and the active one. Only names are read.
pub fn gh_accounts(hosts_yml: &str) -> (Vec<String>, Option<String>) {
    let mut users = vec![];
    let mut active = None;
    let mut in_gh = false;
    let mut users_indent: Option<usize> = None;
    let mut user_level: Option<usize> = None;
    for line in hosts_yml.lines() {
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let t = line.trim();
        if indent == 0 {
            in_gh = t.trim_end_matches(':').trim_matches(['"', '\'']) == "github.com";
            users_indent = None;
            continue;
        }
        if !in_gh {
            continue;
        }
        if let Some(ui) = users_indent {
            if indent > ui {
                let lvl = *user_level.get_or_insert(indent);
                if indent == lvl
                    && let Some(name) = t.strip_suffix(':').or_else(|| t.split_once(':').map(|x| x.0))
                {
                    let n = name.trim().trim_matches(['"', '\'']);
                    if !n.is_empty() && !users.iter().any(|u| u == n) {
                        users.push(n.to_string());
                    }
                }
                continue;
            }
            users_indent = None;
        }
        if t == "users:" {
            users_indent = Some(indent);
            user_level = None;
        } else if let Some(v) = t.strip_prefix("user:") {
            let v = v.trim().trim_matches(['"', '\'']);
            if !v.is_empty() {
                active = Some(v.to_string());
            }
        }
    }
    if let Some(a) = &active
        && !users.contains(a)
    {
        users.push(a.clone());
    }
    (users, active)
}

// which profile a repo should use --------------------------------------------------------------------------------

/// `*` within a segment, `**` across, `?` one character (how git matches remote URLs).
pub fn glob(p: &str, s: &str) -> bool {
    fn m(p: &[char], s: &[char]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some('*') if p.get(1) == Some(&'*') => (0..=s.len()).any(|i| m(&p[2..], &s[i..])),
            Some('*') => {
                let mut i = 0;
                loop {
                    if m(&p[1..], &s[i..]) {
                        return true;
                    }
                    if i == s.len() || s[i] == '/' {
                        return false;
                    }
                    i += 1;
                }
            }
            Some('?') => !s.is_empty() && m(&p[1..], &s[1..]),
            Some(c) => s.first() == Some(c) && m(&p[1..], &s[1..]),
        }
    }
    let p: Vec<char> = p.chars().collect();
    let s: Vec<char> = s.chars().collect();
    m(&p, &s)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Remote {
    pub host: String,
    pub path: String,
    /// The profile part of a Forge alias (`work` in `work.github.com`).
    pub alias: Option<String>,
    pub port: Option<u16>,
}

pub fn parse_remote(url: &str) -> Option<Remote> {
    let u = url.trim();
    let (scheme, host_port, path) = if let Some(i) = u.find("://") {
        let scheme = &u[..i];
        if !["ssh", "https", "http", "git"].contains(&scheme) {
            return None;
        }
        let rest = &u[i + 3..];
        let slash_at = rest.find('/')?;
        let auth = &rest[..slash_at];
        let auth = auth.rsplit_once('@').map(|x| x.1).unwrap_or(auth);
        (Some(scheme), auth.to_string(), rest[slash_at + 1..].to_string())
    } else {
        let c = u.find(':')?;
        let left = &u[..c];
        let right = &u[c + 1..];
        let host = left.rsplit_once('@').map(|x| x.1).unwrap_or(left);
        if host.is_empty() || host.contains('/') || right.starts_with('/') || right.is_empty() {
            return None;
        }
        (None, host.to_string(), right.to_string())
    };
    let (host, port) = match host_port.split_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()),
        None => (host_port, None),
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path).to_string();
    if host.is_empty() || path.is_empty() {
        return None;
    }
    let port = port.filter(|p| scheme == Some("ssh") && *p != 22);
    let host = host.to_ascii_lowercase();
    for (_, known) in KNOWN_HOSTS {
        if let Some(prefix) = host.strip_suffix(&format!(".{known}")) {
            return Some(Remote { host: known.to_string(), path, alias: Some(prefix.to_string()), port });
        }
    }
    Some(Remote { host, path, alias: None, port })
}

pub fn remote_rule_owner(url: &str, profiles: &[Profile]) -> Option<String> {
    let r = parse_remote(url)?;
    let forms = [url.trim().to_string(), format!("git@{}:{}", r.host, r.path), format!("https://{}/{}", r.host, r.path)];
    for p in profiles {
        for rule in &p.remote_rules {
            for pat in remote_url_patterns(rule) {
                if forms.iter().any(|u| glob(&pat, u) || glob(&pat, &format!("{u}.git"))) {
                    return Some(p.name.clone());
                }
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Match {
    pub by_folder: Option<String>,
    pub by_remote: Option<String>,
    pub by_alias: Option<String>,
    pub expected: Option<String>,
    pub problems: Vec<String>,
}

fn fold(s: &str, os: &str) -> String {
    if os == "linux" { s.to_string() } else { s.to_lowercase() }
}

/// Which profile a repo should use: a remote rule, then the remote's SSH alias, then the most specific folder rule.
pub fn match_profile(repo_path: &str, remote: Option<&str>, recent_emails: &[String], effective_email: Option<&str>, profiles: &[Profile], home: &str, os: &str) -> Match {
    let repo = fold(&format!("{}/", slash(repo_path).trim_end_matches('/')), os);
    let mut by_folder = None;
    let mut best = 0;
    for p in profiles {
        for f in &p.folder_rules {
            let dir = fold(&gitdir_pattern(f, home), os);
            if repo.starts_with(&dir) && dir.len() > best {
                best = dir.len();
                by_folder = Some(p.name.clone());
            }
        }
    }
    let parsed = remote.and_then(parse_remote);
    let by_remote = remote.and_then(|r| remote_rule_owner(r, profiles));
    let by_alias = parsed.as_ref().and_then(|r| r.alias.clone()).filter(|a| profiles.iter().any(|p| &p.name == a));
    let expected = by_remote.clone().or(by_alias.clone()).or(by_folder.clone());
    let mut problems = vec![];
    let named: Vec<&String> = [&by_folder, &by_remote, &by_alias].into_iter().flatten().collect();
    if named.iter().any(|n| *n != named[0]) {
        let d = |x: &Option<String>| x.clone().unwrap_or_else(|| "none".into());
        problems.push(format!("Rules disagree: folder says {}, remote rule says {}, SSH alias says {}.", d(&by_folder), d(&by_remote), d(&by_alias)));
    }
    match profiles.iter().find(|p| Some(&p.name) == expected.as_ref()) {
        Some(p) => {
            let email = p.author_email.to_lowercase();
            let wrong: Vec<&String> = recent_emails.iter().filter(|e| e.to_lowercase() != email).collect();
            if !wrong.is_empty() {
                let mut uniq: Vec<&str> = wrong.iter().map(|s| s.as_str()).collect();
                uniq.dedup();
                problems.push(format!("{} of the last {} commits use {}, not {}.", wrong.len(), recent_emails.len(), uniq.join(", "), p.author_email));
            }
            if let Some(e) = effective_email.filter(|e| e.to_lowercase() != email) {
                problems.push(format!("New commits here would use {e}, not {}.", p.author_email));
            }
            if let Some(r) = &parsed
                && r.alias.is_none()
                && p.hosts.iter().any(|h| h.hostname == r.host)
            {
                problems.push(format!("The remote uses {} directly, so pushes may use another key: switch it to {}.{}.", r.host, p.name, r.host));
            }
        }
        None => problems.push("No profile covers this repo: add a folder or remote rule.".into()),
    }
    Match { by_folder, by_remote, by_alias, expected, problems }
}

/// The remote through the profile's SSH alias (`git@work.github.com:acme/app.git`), or None when not needed.
pub fn aliased_remote(url: &str, p: &Profile) -> Option<String> {
    let r = parse_remote(url)?;
    let host = p.hosts.iter().find(|h| h.hostname == r.host)?;
    let alias = ssh_alias(&p.name, host);
    let next = match r.port {
        Some(port) => format!("ssh://git@{alias}:{port}/{}.git", r.path),
        None => format!("git@{alias}:{}.git", r.path),
    };
    (next != url.trim()).then_some(next)
}

/// The SSH host a remote goes through (`git@work.github.com:...` -> `work.github.com`).
pub fn remote_ssh_host(url: &str) -> Option<String> {
    let u = url.trim();
    let u = u.strip_prefix("ssh://").unwrap_or(u);
    let rest = u.strip_prefix("git@")?;
    let end = rest.find([':', '/'])?;
    Some(rest[..end].to_string())
}

/// Who answered `ssh -T`: GitHub, Bitbucket and GitLab each say it differently.
pub fn ssh_greeting_account(out: &str) -> Option<String> {
    if let Some(i) = out.find("Hi ")
        && let Some(j) = out[i + 3..].find("! You've successfully authenticated")
    {
        return Some(out[i + 3..i + 3 + j].to_string());
    }
    let low = out.to_lowercase();
    if let Some(i) = low.find("logged in as ") {
        let s: String = out[i + 13..].chars().take_while(|c| !c.is_whitespace()).collect();
        let s = s.trim_end_matches('.').to_string();
        if !s.is_empty() {
            return Some(s);
        }
    }
    if let Some(i) = out.find("Welcome to GitLab, @") {
        let s: String = out[i + 20..].chars().take_while(|c| *c != '!' && !c.is_whitespace()).collect();
        if !s.is_empty() {
            return Some(s);
        }
    }
    None
}

pub fn ssh_authenticated(out: &str) -> bool {
    let low = out.to_lowercase();
    ssh_greeting_account(out).is_some() || low.contains("authenticated via ssh key") || low.contains("you can use git to connect to bitbucket")
}

// commands -------------------------------------------------------------------------------------------------------

/// `ssh -T` straight to the host with this key only. Never prompts.
pub fn ssh_test_args(key_abs: &str, hostname: &str) -> Vec<String> {
    [
        "-T", "-i", key_abs, "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=accept-new", "-o", "ConnectTimeout=10",
    ]
    .iter()
    .map(|s| s.to_string())
    .chain([format!("git@{hostname}")])
    .collect()
}

/// A new ed25519 key with no passphrase (add one later with `ssh-keygen -p -f <key>`).
pub fn keygen_args(key_abs: &str, comment: &str) -> Vec<String> {
    ["-t", "ed25519", "-N", "", "-C", comment, "-f", key_abs, "-q"].iter().map(|s| s.to_string()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work() -> Profile {
        Profile {
            name: "work".into(),
            author_name: "Ada S".into(),
            author_email: "ada@corp.example".into(),
            key_path: "~/.ssh/id_ed25519_work".into(),
            hosts: vec![Host::of("github.com"), Host::of("bitbucket.org")],
            gh_account: Some("ada-corp".into()),
            folder_rules: vec!["~/projects/work".into()],
            remote_rules: vec!["github.com:acme/*".into()],
            signing: true,
        }
    }

    #[test]
    fn validation() {
        let mut p = work();
        assert!(validate(&mut p).is_ok());
        let mut bad = work();
        bad.name = "Work".into();
        assert!(validate(&mut bad).is_err());
        let mut bad = work();
        bad.author_email = "nope".into();
        assert!(validate(&mut bad).is_err());
        let mut bad = work();
        bad.hosts = vec![Host::of("git hub")];
        assert!(validate(&mut bad).is_err());
        let mut p = work();
        p.folder_rules = vec!["  ".into(), " ~/x ".into()];
        p.gh_account = Some(" ".into());
        validate(&mut p).unwrap();
        assert_eq!(p.folder_rules, vec!["~/x"]);
        assert_eq!(p.gh_account, None);
    }

    #[test]
    fn include_if_rendering() {
        let p = work();
        let file_of = |n: &str| format!("/data/forge/git/profiles/{n}.gitconfig");
        let b = gitconfig_block(std::slice::from_ref(&p), "/home/a", "linux", &file_of);
        assert!(b.starts_with(BEGIN) && b.ends_with(END));
        assert!(b.contains("[includeIf \"gitdir:/home/a/projects/work/\"]\n\tpath = /data/forge/git/profiles/work.gitconfig"));
        assert!(b.contains("[includeIf \"hasconfig:remote.*.url:git@github.com:acme/*\"]"));
        assert!(b.contains("hasconfig:remote.*.url:https://github.com/acme/*"));
        let w = gitconfig_block(std::slice::from_ref(&p), "C:\\Users\\a", "windows", &|n: &str| format!("C:/Users/a/AppData/Roaming/Forge/git/profiles/{n}.gitconfig"));
        assert!(w.contains("[includeIf \"gitdir/i:C:/Users/a/projects/work/\"]"), "{w}");
        let f = profile_gitconfig(&p, "/home/a", true);
        assert!(f.contains("\tname = Ada S\n\temail = ada@corp.example\n\tsigningkey = /home/a/.ssh/id_ed25519_work.pub"));
        assert!(f.contains("\tsshCommand = ssh -i \\\"/home/a/.ssh/id_ed25519_work\\\" -o IdentitiesOnly=yes"));
        assert!(f.contains("[gpg]\n\tformat = ssh"));
        let old = profile_gitconfig(&p, "/home/a", false);
        assert!(!old.contains("gpg") && !old.contains("signingkey"));
        // the profile file reads back the same through the parser
        let e = parse_gitconfig(&f);
        assert_eq!(get(&e, "core", "sshcommand").unwrap(), "ssh -i \"/home/a/.ssh/id_ed25519_work\" -o IdentitiesOnly=yes");
        assert_eq!(get(&e, "user", "email").unwrap(), "ada@corp.example");
        assert_eq!(gc_value("a # b"), "\"a # b\"");
    }

    #[test]
    fn managed_blocks() {
        let base = "[user]\n\tname = A\n\temail = a@x.io\n";
        let one = with_managed_block(base, Some(&format!("{BEGIN}\nX\n{END}")));
        assert_eq!(one, format!("[user]\n\tname = A\n\temail = a@x.io\n\n{BEGIN}\nX\n{END}\n"));
        let two = with_managed_block(&one, Some(&format!("{BEGIN}\nY\n{END}")));
        assert!(two.contains("\nY\n") && !two.contains("\nX\n"));
        assert_eq!(with_managed_block(&two, None), base);
        assert_eq!(global_email(&two).as_deref(), Some("a@x.io"));
        assert_eq!(global_name(&two).as_deref(), Some("A"));
        let no = without_global_email(&two);
        assert!(!no.contains("a@x.io") && no.contains("name = A") && no.contains(BEGIN));
        let only_email = without_global_email("[user]\n\temail = a@x.io\n[core]\n\teditor = vim\n");
        assert_eq!(only_email, "[core]\n\teditor = vim\n");
        // email in a subsection is not the global one
        assert_eq!(global_email("[includeIf \"gitdir:~/w/\"]\n\tpath = x\n[remote \"o\"]\n\temail = n@x.io\n"), None);
    }

    #[test]
    fn gitconfig_parser() {
        let t = "# c\n[user]\n  name = \"Ann  Lee\" ; comment\n  email=a@b.c\n[includeIf \"gitdir:~/w/\"]\n  path = ~/.gitconfig-work\n[core] sshCommand = ssh -i ~/.ssh/k\n[remote.origin]\n url = x\n[x]\n flag\n";
        let e = parse_gitconfig(t);
        assert_eq!(get(&e, "user", "name").unwrap(), "Ann  Lee");
        assert_eq!(get(&e, "user", "email").unwrap(), "a@b.c");
        let inc = e.iter().find(|x| x.section == "includeif").unwrap();
        assert_eq!(inc.sub.as_deref(), Some("gitdir:~/w/"));
        assert_eq!(inc.value, "~/.gitconfig-work");
        assert_eq!(get(&e, "core", "sshcommand").unwrap(), "ssh -i ~/.ssh/k");
        assert_eq!(e.iter().find(|x| x.section == "remote").unwrap().sub.as_deref(), Some("origin"));
        assert_eq!(get(&e, "x", "flag").unwrap(), "true");
        assert_eq!(key_of_ssh_command("ssh -i \"C:/Users/a b/.ssh/k\" -o IdentitiesOnly=yes").as_deref(), Some("C:/Users/a b/.ssh/k"));
        assert_eq!(key_of_ssh_command("ssh -o X=y -i~/.ssh/z").as_deref(), Some("~/.ssh/z"));
    }

    #[test]
    fn ssh_config() {
        let p = work();
        let text = "Host work.github.com\n    HostName github.com\n    IdentityFile ~/.ssh/old\n\nHost myserver\n    HostName 10.0.0.1\n\n# defaults\nHost *\n    IdentityFile ~/.ssh/id_rsa\n";
        let out = ssh_config_with_profiles(text, std::slice::from_ref(&p), "/home/a");
        assert!(!out.contains("~/.ssh/old"));
        assert!(out.contains("Host myserver"));
        let bi = out.find(BEGIN).unwrap();
        assert!(bi < out.find("# defaults").unwrap() && bi > out.find("Host myserver").unwrap(), "{out}");
        assert!(out.contains("Host work.github.com\n    HostName github.com\n    User git\n    IdentityFile /home/a/.ssh/id_ed25519_work\n    IdentitiesOnly yes"));
        assert!(out.contains("Host work.bitbucket.org"));
        // idempotent
        assert_eq!(ssh_config_with_profiles(&out, std::slice::from_ref(&p), "/home/a"), out);
        assert!(ssh_has_alias(&out, "work.github.com") && !ssh_has_alias(&out, "personal.github.com"));
        // no profiles: Forge's block goes, the rest stays
        let gone = ssh_config_with_profiles(&out, &[], "/home/a");
        assert!(!gone.contains(BEGIN) && gone.contains("Host myserver") && gone.contains("Host *"));
        let blocks = parse_ssh_config("Host a\n  HostName x\nHost a\n  HostName y\n");
        assert_eq!(duplicate_aliases(&blocks), vec!["a"]);
        assert_eq!(blocks[0].options["hostname"], "x");
        // spaces in a key path are quoted
        let mut q = work();
        q.key_path = "C:/Users/a b/.ssh/k".into();
        assert!(ssh_block(&[q], "/h").contains("IdentityFile \"C:/Users/a b/.ssh/k\""));
    }

    #[test]
    fn remotes_and_matching() {
        let r = parse_remote("git@work.github.com:acme/app.git").unwrap();
        assert_eq!((r.host.as_str(), r.path.as_str(), r.alias.as_deref()), ("github.com", "acme/app", Some("work")));
        let r = parse_remote("https://user@github.com/acme/app/").unwrap();
        assert_eq!((r.host.as_str(), r.path.as_str(), r.alias), ("github.com", "acme/app", None));
        let r = parse_remote("ssh://git@git.corp.com:7999/team/app.git").unwrap();
        assert_eq!(r.port, Some(7999));
        assert_eq!(parse_remote("https://github.com:443/a/b").unwrap().port, None);
        assert!(parse_remote("/local/path").is_none());
        assert!(glob("git@github.com:acme/*", "git@github.com:acme/app"));
        assert!(!glob("git@github.com:acme/*", "git@github.com:acme/a/b"));
        assert!(glob("https://github.com/**", "https://github.com/a/b/c"));
        let profiles = vec![work(), Profile { name: "personal".into(), author_email: "me@home.example".into(), folder_rules: vec!["~/projects".into()], hosts: vec![Host::of("github.com")], ..Default::default() }];
        assert_eq!(remote_rule_owner("https://github.com/acme/shop.git", &profiles).as_deref(), Some("work"));
        let m = match_profile("/home/a/projects/work/api", Some("git@work.github.com:acme/api.git"), &["ada@corp.example".into()], Some("ada@corp.example"), &profiles, "/home/a", "linux");
        assert_eq!(m.expected.as_deref(), Some("work"));
        assert!(m.problems.is_empty(), "{:?}", m.problems);
        let m = match_profile("/home/a/projects/blog", Some("git@github.com:me/blog.git"), &["x@y.z".into()], None, &profiles, "/home/a", "linux");
        assert_eq!(m.by_folder.as_deref(), Some("personal"));
        assert_eq!(m.problems.len(), 2, "{:?}", m.problems);
        let m = match_profile("/home/a/projects/work/api", Some("git@github.com:me/x.git"), &[], None, &profiles, "/home/a", "linux");
        assert_eq!(m.by_folder.as_deref(), Some("work"), "most specific folder wins");
        let m = match_profile("C:/Users/A/Projects/Work/api", None, &[], None, &profiles, "C:/Users/a", "windows");
        assert_eq!(m.expected.as_deref(), Some("work"));
        assert_eq!(aliased_remote("https://github.com/acme/app", &work()).as_deref(), Some("git@work.github.com:acme/app.git"));
        assert_eq!(aliased_remote("git@work.github.com:acme/app.git", &work()), None);
        assert_eq!(aliased_remote("ssh://git@bitbucket.org:7999/t/a.git", &work()).as_deref(), Some("ssh://git@work.bitbucket.org:7999/t/a.git"));
        assert_eq!(remote_ssh_host("git@work.github.com:acme/app.git").as_deref(), Some("work.github.com"));
        assert_eq!(remote_ssh_host("ssh://git@alias:7999/x").as_deref(), Some("alias"));
        assert_eq!(remote_url_patterns("bitbucket.org/team/*").len(), 3);
    }

    #[test]
    fn greetings_versions_commands() {
        assert_eq!(ssh_greeting_account("Hi ada-corp! You've successfully authenticated, but GitHub does not provide shell access.").as_deref(), Some("ada-corp"));
        assert_eq!(ssh_greeting_account("authenticated via ssh key.\n\nYou can use git to connect to Bitbucket. Shell access is disabled\nlogged in as ada.").as_deref(), Some("ada"));
        assert_eq!(ssh_greeting_account("Welcome to GitLab, @ada!").as_deref(), Some("ada"));
        assert!(ssh_authenticated("authenticated via ssh key."));
        assert!(!ssh_authenticated("git@github.com: Permission denied (publickey)."));
        assert_eq!(git_version("git version 2.43.0.windows.1"), Some((2, 43)));
        assert!(supports_ssh_signing(Some((2, 34))) && !supports_ssh_signing(Some((2, 25))) && !supports_remote_rules(None));
        let a = ssh_test_args("/h/.ssh/k", "github.com");
        assert_eq!(a.join(" "), "-T -i /h/.ssh/k -o IdentitiesOnly=yes -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 git@github.com");
        let k = keygen_args("/h/.ssh/k", "a@b.c");
        assert_eq!(k, vec!["-t", "ed25519", "-N", "", "-C", "a@b.c", "-f", "/h/.ssh/k", "-q"]);
        assert_eq!(expand_home("~/x/y", "C:\\Users\\a"), "C:/Users/a/x/y");
        assert_eq!(tilde("/home/a/.ssh/k", "/home/a"), "~/.ssh/k");
        assert_eq!(tilde("/home/ab/k", "/home/a"), "/home/ab/k");
    }

    #[test]
    fn gh_hosts() {
        let y = "github.com:\n    users:\n        ada:\n            oauth_token: gho_SECRET\n        ada-corp:\n    git_protocol: ssh\n    user: ada\ngitlab.com:\n    user: other\n";
        let (u, a) = gh_accounts(y);
        assert_eq!(u, vec!["ada", "ada-corp"]);
        assert_eq!(a.as_deref(), Some("ada"));
        let (u, a) = gh_accounts("github.com:\n    oauth_token: x\n    user: solo\n");
        assert_eq!((u, a.as_deref()), (vec!["solo".to_string()], Some("solo")));
    }
}
