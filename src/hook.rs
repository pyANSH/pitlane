//! `forge hook guard-env`: Claude Code PreToolUse hook, a port of plugin/hooks/guard-env.mjs that needs no Node and
//! understands Windows paths. Reads the hook JSON on stdin; prints a deny decision when the tool call would open a
//! .env file, Forge's key/database/raw logs, cloud credentials or private SSH keys, or print an environment.
//!
//! This hook is advice, not the control. It matches text, and a program an agent writes can name a file in a way no
//! list thought of. It stops accidents and the obvious tries, and nothing in Forge relies on it: the engine's own
//! checks (who is calling, what the person approved in the window) are the control.

use serde_json::{Value, json};

const ENV_NAMES: &[&str] = &[".env", ".env.local", ".env.development", ".env.production", ".env.development.local", ".envrc", ".dev.vars"];
/// Other files that usually hold values (tokens, keys) under their own names.
const VALUE_FILES: &[&str] = &[".envrc", ".dev.vars", ".npmrc", ".netrc", ".pypirc", ".secrets", "secrets.json", "secrets.yaml", "secrets.yml", "secrets.toml"];

/// How the hook runs: `forge hook guard-env [--setup] [--port N]`.
#[derive(Clone, Debug, Default)]
pub struct Opts {
    /// A Forge setup session: searches that walk folders from a shell are refused too (they would print .env lines).
    pub setup: bool,
    /// Forge's port (shell calls to its API are refused); else FORGE_PORT, else 7420.
    pub port: Option<u16>,
    /// Claude runs inside a Forge project terminal (`FORGE_SHELL=1`, that project's keys in its environment): the
    /// project id from `FORGE_PROJECT`.
    pub forge_shell: Option<String>,
}

impl Opts {
    pub fn parse(args: &[&str]) -> Opts {
        let mut o = Opts::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match *a {
                "--setup" => o.setup = true,
                "--port" => o.port = it.next().and_then(|p| p.parse().ok()),
                _ => {}
            }
        }
        o
    }
}
const ALLOWED: &[&str] = &["example", "sample", "template", "dist", "schema"];

/// Shell glob for one path segment: `*`, `?`, `[abc]`, `[!a]`, `{a,b}`.
pub fn glob_match(g: &[char], s: &[char]) -> bool {
    match g.first() {
        None => s.is_empty(),
        Some('*') => (0..=s.len()).any(|i| glob_match(&g[1..], &s[i..])),
        Some('?') => !s.is_empty() && glob_match(&g[1..], &s[1..]),
        Some('[') => {
            let Some(close) = g.iter().skip(1).position(|c| *c == ']').map(|p| p + 1) else {
                return !s.is_empty() && s[0] == '[' && glob_match(&g[1..], &s[1..]);
            };
            let mut cls = &g[1..close];
            let neg = matches!(cls.first(), Some('!') | Some('^'));
            if neg {
                cls = &cls[1..];
            }
            !s.is_empty() && (cls.contains(&s[0]) != neg) && glob_match(&g[close + 1..], &s[1..])
        }
        Some('{') => {
            let Some(close) = g.iter().position(|c| *c == '}') else { return !s.is_empty() && s[0] == '{' && glob_match(&g[1..], &s[1..]) };
            let rest = &g[close + 1..];
            g[1..close].split(|c| *c == ',').any(|alt| {
                let mut v: Vec<char> = alt.to_vec();
                v.extend_from_slice(rest);
                glob_match(&v, s)
            })
        }
        Some(c) => !s.is_empty() && s[0] == *c && glob_match(&g[1..], &s[1..]),
    }
}

fn is_env_file(base: &str) -> bool {
    if base == ".env" || VALUE_FILES.contains(&base) {
        return true;
    }
    if let Some(rest) = base.strip_prefix(".dev.vars.") {
        return !rest.is_empty() && !ALLOWED.contains(&rest);
    }
    let Some(rest) = base.strip_prefix(".env.") else { return false };
    !rest.is_empty() && rest.chars().all(|c| c.is_alphanumeric() || "_.-".contains(c)) && !ALLOWED.contains(&rest)
}

pub fn touches_env(word: &str) -> bool {
    let base = word.rsplit(['/', '\\']).next().unwrap_or("");
    // `{.env,x}` is split on the comma before it gets here: an unbalanced brace is just punctuation.
    let base = if base.matches('{').count() != base.matches('}').count() { base.trim_matches(['{', '}']) } else { base };
    if base.is_empty() {
        return false;
    }
    if base.contains(['*', '?', '[', '{']) {
        if base.chars().all(|c| c == '*' || c == '.') {
            return false;
        }
        let g: Vec<char> = base.chars().collect();
        return ENV_NAMES.iter().any(|n| glob_match(&g, &n.chars().collect::<Vec<_>>()));
    }
    is_env_file(base)
}

fn unquote(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '"' | '\'' | '`')).collect::<String>().replace("\\\\", "/").replace('\\', "/")
}

fn words(s: &str) -> Vec<String> {
    unquote(s).split(|c: char| c.is_whitespace() || ";|&()<>=,:".contains(c)).filter(|w| !w.is_empty()).map(String::from).collect()
}

fn secret_path(v: &str) -> Option<&'static str> {
    let l = v.to_lowercase();
    // `forge/<name>` without a leading slash too: `cd ~/.local/share && cat forge/secret.key`.
    let forge_dirs = [".forge/", "forge/", "~/.forge/", "appdata/roaming/forge/", "application support/forge/", ".local/share/forge/"];
    for d in forge_dirs {
        for f in ["secret.key", "authenticator.key", "ui.key", "relay.key", "window.key", "window-id.bin", "agent.token", "logs", "backups", "tailscale", "forge.db"] {
            if l.contains(&format!("{d}{f}")) && (d != "forge/" || l.contains("share/forge/") || l.contains("roaming/forge/") || l.contains("support/forge/") || f != "logs") {
                return Some("Forge's own secrets, sealed values and raw logs");
            }
        }
    }
    if l.contains(".config/forge/") || l.contains("-ed25519.key") || l.contains("forge_update_key_file") {
        return Some("the key that signs Forge releases");
    }
    for (x, what) in [
        (".docker/config.json", "Docker registry logins"),
        (".config/gh/hosts.yml", "the GitHub CLI's login"),
        (".kube/config", "Kubernetes credentials"),
        (".git-credentials", "stored git logins"),
        (".pgpass", "stored Postgres passwords"),
        (".claude/.credentials.json", "Claude's own login"),
        (".config/gcloud/", "Google Cloud credentials"),
        (".azure/", "Azure credentials"),
    ] {
        if l.contains(x) {
            return Some(what);
        }
    }
    if l.contains("authenticator.key") {
        return Some("the Authenticator's key");
    }
    // The window's key is what tells the engine "the person did this": an agent neither reads it nor sends it.
    if l.contains("x-forge-window") {
        return Some("the Forge window's key (only the window acts as the person)");
    }
    if l.contains("tsdproxy.yaml") || l.contains("tsdproxy.yml") {
        return Some("the tailnet auth key");
    }
    if l.contains("/proc/") && l.contains("/environ") {
        return Some("a process's environment");
    }
    if [".aws/credentials", ".aws/sso/cache", ".aws/cli/cache"].iter().any(|x| l.contains(x)) {
        return Some("AWS credentials");
    }
    if let Some(i) = l.find(".ssh/id_") {
        let tail: String = l[i + 8..].chars().take_while(|c| c.is_alphanumeric() || "_-.".contains(*c)).collect();
        if !tail.ends_with(".pub") {
            return Some("a private SSH key");
        }
    }
    None
}

/// Files the engine trusts that an agent may read but must never change (`client.json` says where the window finds the
/// engine, `engine.lock` says which engine is the real one).
fn write_guarded(tool: &str, input: &Value) -> bool {
    let named = |v: &str| {
        let l = unquote(v).to_lowercase();
        ["client.json", "engine.lock"].iter().any(|n| l.contains(&format!("forge/{n}")))
    };
    if matches!(tool, "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
        return ["file_path", "path", "notebook_path"].iter().filter_map(|k| input.get(*k).and_then(|v| v.as_str())).any(named);
    }
    is_shell(tool)
        && input.get("command").and_then(|v| v.as_str()).is_some_and(|c| {
            let l = unquote(c);
            named(&l) && [">", "tee", "rm ", "mv ", "cp ", "sed -i", "truncate", "dd ", "ln ", "install ", "set-content", "out-file", "remove-item"].iter().any(|w| l.to_lowercase().contains(w))
        })
}

fn secret_command(cmd: &str) -> bool {
    let c = unquote(cmd);
    let w: Vec<&str> = c.split(|ch: char| ch.is_whitespace() || ";|&()".contains(ch)).filter(|x| !x.is_empty()).collect();
    let has = |x: &str| w.contains(&x);
    let after = |a: &str, b: &[&str]| w.windows(2).any(|p| p[0] == a && b.contains(&p[1]));
    let base = |x: &str| x.rsplit('/').next().unwrap_or(x).to_string();
    (c.contains("/api/projects/") && c.contains("/reveal"))
        || c.contains("/env/export")
        || (c.contains("/api/v") && c.contains("/secrets"))
        || ((has("docker") || has("podman")) && (after("docker", &["inspect"]) || after("podman", &["inspect"]) || c.contains("container inspect") || c.contains("image inspect")))
        || ((c.contains("docker compose") || c.contains("docker-compose") || c.contains("podman compose") || c.contains("podman-compose")) && has("config"))
        || ((has("docker") || has("podman")) && has("exec") && w.last().is_some_and(|l| ["env", "printenv", "export", "set"].contains(l)))
        || w.windows(2).any(|p| base(p[0]) == "ps" && p[1].starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '-') && p[1].trim_start_matches('-').chars().all(|ch| ch.is_ascii_alphabetic()) && p[1].contains('e'))
        || (has("Get-ChildItem") && c.to_lowercase().contains("env:"))
        || (has("gci") && c.to_lowercase().contains("env:"))
        || w.first().is_some_and(|f| ["env", "printenv", "set"].contains(&base(f).as_str())) && w.len() == 1
        || (has("infisical") && ["run", "export", "secrets", "login", "user", "token", "service-token"].iter().any(|x| after("infisical", &[x])))
}

/// Shells Claude Code runs commands in.
fn is_shell(tool: &str) -> bool {
    matches!(tool, "Bash" | "PowerShell")
}

/// A search that walks folders and prints what it finds (it would print .env lines too): `grep -r`, `rg`, `ag`, `ack`,
/// `find -exec`, `xargs`, PowerShell's `Select-String` over `-Recurse`. `git grep` (tracked files only) is fine.
fn recursive_search(cmd: &str) -> bool {
    let c = unquote(cmd).to_lowercase();
    let w: Vec<&str> = c.split(|ch: char| ch.is_whitespace() || ";|&()".contains(ch)).filter(|x| !x.is_empty()).collect();
    let progs: Vec<&str> = w.iter().map(|x| x.rsplit('/').next().unwrap_or(x)).collect();
    let has = |x: &str| w.contains(&x);
    let grep = progs.iter().enumerate().any(|(i, p)| matches!(*p, "grep" | "egrep" | "fgrep" | "zgrep") && (i == 0 || w[i - 1] != "git"));
    let recursive_flag = w.iter().any(|a| *a == "--recursive" || a.starts_with("--directories=recurse") || (a.starts_with('-') && !a.starts_with("--") && a.contains('r')));
    let walkers = progs.iter().any(|p| matches!(*p, "rg" | "ag" | "ack" | "ack-grep" | "xargs"));
    let find_exec = progs.contains(&"find") && ["-exec", "-execdir", "-ok", "-okdir"].iter().any(|x| has(x));
    let ps = (has("select-string") || has("sls")) && (has("-recurse") || has("-r") || has("gci") || has("get-childitem") || has("dir") || has("ls"));
    let ps_read = (has("get-content") || has("gc") || has("type")) && has("-recurse");
    (grep && recursive_flag) || walkers || find_exec || ps || ps_read
}

/// `forge hook prompt`: Claude Code SessionStart hook. While the engine answers, every session is told to use Forge
/// (`setup::agent::FORGE_PROMPT`); otherwise it prints nothing. Always quick (4 s at most), never an error.
pub fn run_prompt(args: &[&str]) {
    let mut port = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if *a == "--port" {
            port = it.next().and_then(|p| p.parse().ok());
        }
    }
    let port = port.unwrap_or_else(|| crate::client::resolve_port(crate::api::PORT));
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(4))).http_status_as_error(false).build().into();
    let up = agent.get(&format!("http://127.0.0.1:{port}/api/health")).call().ok().and_then(|mut r| r.body_mut().read_json::<Value>().ok()).is_some_and(|v| v["ok"] == json!(true));
    if up {
        println!("{}", json!({"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": crate::ext::setup::agent::FORGE_PROMPT}}));
    }
}

#[cfg(test)]
pub fn denied_reason(tool: &str, input: &Value) -> Option<String> {
    denied_reason_with(tool, input, &Opts::default())
}

pub fn denied_reason_with(tool: &str, input: &Value, o: &Opts) -> Option<String> {
    if is_shell(tool)
        && let Some(p) = &o.forge_shell
    {
        let p = if p.is_empty() { "this project" } else { p.as_str() };
        return Some(format!("This terminal has {p}'s keys loaded (it's a Forge project shell). Start Claude from a normal terminal, and use the forge MCP tools to run the project."));
    }
    let fields: Vec<&str> = ["file_path", "path", "notebook_path", "pattern", "glob", "command"].iter().filter_map(|k| input.get(*k).and_then(|v| v.as_str())).collect();
    for v in &fields {
        if words(v).iter().any(|w| touches_env(w)) {
            return Some(format!(
                "Forge keeps env values out of Claude's reach: don't open {}.env files. Use the forge MCP tool env_names (names and lengths), .env.example, and ask the user to set values with set_env_from_user.",
                if is_shell(tool) { "or print " } else { "" }
            ));
        }
    }
    for k in ["file_path", "path", "notebook_path", "glob", "command"] {
        if let Some(v) = input.get(k).and_then(|v| v.as_str())
            && let Some(what) = secret_path(&unquote(v))
        {
            return Some(format!("That holds {what}: Forge keeps secret values out of Claude's reach. Read what a service printed with service_logs (or logs_search through `more`; values show as their names), and env var names with env_names."));
        }
    }
    if write_guarded(tool, input) {
        return Some("That file tells the engine who it is and where it lives: reading it is fine, changing it is the person's job.".into());
    }
    if is_shell(tool) && fields.last().is_some_and(|c| input.get("command").and_then(|v| v.as_str()) == Some(c) && secret_command(c)) {
        return Some("That would print secret values (an app's or a container's environment, or a vault value): Forge keeps them out of Claude's reach. Use env_names, service_logs / diagnose, and set_env_from_user.".into());
    }
    if is_shell(tool)
        && let Some(c) = input.get("command").and_then(|v| v.as_str())
        && calls_forge_api(c, o.port)
    {
        return Some("Use the forge MCP tools, not Forge's HTTP API from a shell: the API is the user's (approvals, env values, plans), the MCP tools are yours.".into());
    }
    if is_shell(tool)
        && let Some(c) = input.get("command").and_then(|v| v.as_str())
        && unquote(c).contains("forge-release")
        && ["accept-next", "next-key", "encrypt-key"].iter().any(|k| c.contains(k))
    {
        return Some("Which keys Forge releases trust is the owner's call, at their own terminal (docs/RELEASE-KEY.md).".into());
    }
    if is_shell(tool)
        && let Some(c) = input.get("command").and_then(|v| v.as_str())
        && forge_engine_control(c)
    {
        return Some("Which Forge window is trusted, and starting Forge's engine by hand, are the person's: `forge window reset` and `forge daemon` are theirs to run. Use the forge MCP tools (they start the engine when needed).".into());
    }
    if o.setup
        && is_shell(tool)
        && let Some(c) = input.get("command").and_then(|v| v.as_str())
        && recursive_search(c)
    {
        return Some("In a Forge setup run, searches that walk folders from a shell (grep -r, rg, find -exec, xargs) are refused: they would print .env lines. Use the Grep tool (it skips .env files) or search one named file.".into());
    }
    None
}

/// `forge window reset` (forgets the trusted window) and `forge daemon` / `forge __restart-after` (an engine started by
/// hand): refused to Claude as advice (REVIEW-2 N2). The control is the window noticing: each of these records an
/// event, and a window that lost its trust shows Take back at once.
fn forge_engine_control(cmd: &str) -> bool {
    let c = unquote(cmd).to_lowercase();
    let w: Vec<&str> = c.split(|ch: char| ch.is_whitespace() || ";|&()`".contains(ch)).filter(|x| !x.is_empty()).collect();
    (0..w.len()).any(|i| {
        let prog = w[i].rsplit(['/', '\\']).next().unwrap_or(w[i]);
        matches!(prog, "forge" | "forge.exe")
            && match w.get(i + 1) {
                Some(&"daemon") | Some(&"__restart-after") => true,
                Some(&"window") => w.get(i + 2) == Some(&"reset"),
                _ => false,
            }
    })
}

/// A shell command that talks to Forge's own local API (v2's forge-run.mjs refused these too): approvals and plan
/// acceptance are the user's, and the MCP tools are the agent's way in.
fn calls_forge_api(cmd: &str, port: Option<u16>) -> bool {
    let c = unquote(cmd).to_lowercase();
    let port = port.map(|p| p.to_string()).or_else(|| std::env::var("FORGE_PORT").ok()).unwrap_or_else(|| "7420".into());
    let clients = ["curl", "wget", "http ", "httpie", "xh ", "invoke-webrequest", "invoke-restmethod", "iwr ", "irm ", "fetch(", "requests.", "urllib", "node -e", "python -c", "nc ", "ncat"];
    let hosts = [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}"), format!("0.0.0.0:{port}")];
    hosts.iter().any(|h| c.contains(h.as_str())) && clients.iter().any(|k| c.contains(k))
}

pub fn run_guard_env(args: &[&str]) {
    let mut o = Opts::parse(args);
    if std::env::var("FORGE_SHELL").is_ok_and(|v| v == "1") {
        o.forge_shell = Some(std::env::var("FORGE_PROJECT").unwrap_or_default());
    }
    let mut s = String::new();
    let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut s);
    let Ok(v) = serde_json::from_str::<Value>(&s) else { return };
    if let Some(r) = denied_reason_with(v["tool_name"].as_str().unwrap_or(""), v.get("tool_input").unwrap_or(&json!({})), &o) {
        println!("{}", json!({"hookSpecificOutput": {"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": r}}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn deny(tool: &str, v: Value) -> bool {
        denied_reason(tool, &v).is_some()
    }
    #[test]
    fn engine_control_is_the_persons() {
        for c in ["forge window reset --stop", "~/.local/share/forge/bin/forge daemon --enrol-stdin", "nohup forge daemon &", "FORGE_HOME=/x forge.exe daemon", "cd /; forge __restart-after 1 daemon", "C:\\Forge\\forge.exe window reset"] {
            assert!(deny("Bash", json!({"command": c})), "{c}");
        }
        assert!(deny("Bash", json!({"command": "cargo run --features release-tool --bin forge-release -- accept-next"})));
        for c in ["forge ls", "forge status", "forge window", "echo forge daemons", "forge logs app daemon"] {
            assert!(!deny("Bash", json!({"command": c})), "{c}");
        }
    }
    #[test]
    fn env_files() {
        assert!(deny("Read", json!({"file_path": "/x/.env"})));
        assert!(deny("Read", json!({"file_path": "C:\\Users\\a\\app\\.env.local"})));
        assert!(!deny("Read", json!({"file_path": "/x/.env.example"})));
        assert!(deny("Bash", json!({"command": "cat .e\"\"nv"})));
        assert!(deny("Grep", json!({"pattern": "x", "glob": ".env*"})));
        assert!(deny("Bash", json!({"command": "cat .[e]nv"})));
        assert!(deny("Bash", json!({"command": "cat {.env,x}"})));
        assert!(!deny("Bash", json!({"command": "ls *.*"})));
        assert!(!deny("Read", json!({"file_path": "/x/src/env.ts"})));
    }
    #[test]
    fn secret_paths_and_commands() {
        assert!(deny("Read", json!({"file_path": "/home/a/.local/share/forge/secret.key"})));
        assert!(deny("Read", json!({"file_path": "C:\\Users\\a\\AppData\\Roaming\\Forge\\forge.db"})));
        assert!(deny("Bash", json!({"command": "cat ~/.local/share/forge/ui.key"})));
        assert!(deny("Read", json!({"file_path": "/home/a/.ssh/id_ed25519"})));
        assert!(!deny("Read", json!({"file_path": "/home/a/.ssh/id_ed25519.pub"})));
        assert!(deny("Bash", json!({"command": "docker inspect forge-postgres"})));
        assert!(deny("Bash", json!({"command": "ps aux e"})) || deny("Bash", json!({"command": "ps eww 12"})));
        assert!(deny("Bash", json!({"command": "infisical run -- npm start"})));
        assert!(deny("Bash", json!({"command": "printenv"})));
        assert!(!deny("Bash", json!({"command": "ps aux"})));
        assert!(!deny("Bash", json!({"command": "docker ps"})));
        assert!(!deny("Bash", json!({"command": "git status"})));
        assert!(deny("Bash", json!({"command": "curl -X POST http://127.0.0.1:7420/api/checks/x/approve"})));
        assert!(deny("Bash", json!({"command": "cat ~/.local/share/forge/relay.key"})));
        assert!(deny("Bash", json!({"command": "cat ~/.local/share/forge/window.key"})));
        assert!(deny("Read", json!({"file_path": "/home/a/.local/share/forge/window.key"})));
        assert!(deny("Bash", json!({"command": "curl -H 'X-Forge-Window: abcdefabcdefabcdef' -X POST http://127.0.0.1:7421/api/docker/reclaim"})));
        assert!(deny("Bash", json!({"command": "Invoke-RestMethod -Method Post http://localhost:7420/api/plans/p/accept"})));
        assert!(!deny("Bash", json!({"command": "curl http://localhost:3000/health"})));
    }
    #[test]
    fn release_key_and_credential_paths_are_refused_and_ordinary_work_is_not() {
        for p in [
            "/home/a/.config/forge/update-ed25519.key",
            "/home/a/.config/forge/update-ed25519-next.key",
            "/keys/release-ed25519.key",
            "/home/a/.local/share/forge/agent.token",
            "/home/a/.local/share/forge/window-id.bin",
            "/home/a/.docker/config.json",
            "/home/a/.config/gh/hosts.yml",
            "/home/a/.kube/config",
            "/home/a/.git-credentials",
            "/home/a/.pgpass",
            "/home/a/.claude/.credentials.json",
            "/home/a/.config/gcloud/application_default_credentials.json",
            "/home/a/.azure/accessTokens.json",
        ] {
            assert!(deny("Read", json!({"file_path": p})), "{p}");
        }
        for c in [
            "FORGE_UPDATE_KEY_FILE=/x cargo run",
            "cd ~/.local/share && cat forge/secret.key",
            "cat forge/window-id.bin",
            "curl -s http://x/api/projects/a/env/export",
            "/bin/ps eww 12",
            "/usr/bin/printenv",
            "cat ~/.git-credentials",
        ] {
            assert!(deny("Bash", json!({"command": c})), "{c}");
        }
        // client.json and engine.lock: reads pass, writes do not.
        assert!(!deny("Read", json!({"file_path": "/home/a/.local/share/forge/client.json"})));
        assert!(deny("Write", json!({"file_path": "/home/a/.local/share/forge/client.json", "content": "{}"})));
        assert!(deny("Edit", json!({"file_path": "/home/a/.local/share/forge/engine.lock"})));
        assert!(deny("Bash", json!({"command": "echo {} > ~/.local/share/forge/client.json"})));
        assert!(deny("Bash", json!({"command": "rm ~/.local/share/forge/engine.lock"})));
        assert!(!deny("Bash", json!({"command": "cat ~/.local/share/forge/client.json"})));
        // Ordinary commands and a project that is merely called forge stay allowed.
        for c in ["git status", "cargo test hook", "ls ~/projects/forge/src", "ps aux", "npm run build", "echo forge/logs"] {
            assert!(!deny("Bash", json!({"command": c})), "{c}");
        }
        assert!(!deny("Read", json!({"file_path": "/home/a/projects/forge/src/main.rs"})));
        assert!(!deny("Read", json!({"file_path": "/home/a/.config/gh/config.yml"})));
    }
    #[test]
    fn value_files_powershell_and_setup_mode() {
        for f in ["/x/.envrc", "/x/.dev.vars", "/x/.npmrc", "C:\\a\\secrets.json", "/x/.dev.vars.production"] {
            assert!(deny("Read", json!({"file_path": f})), "{f}");
        }
        assert!(!deny("Read", json!({"file_path": "/x/src/secrets.ts"})));
        assert!(!deny("Read", json!({"file_path": "/x/.dev.vars.example"})));
        // PowerShell is a shell like Bash.
        assert!(deny("PowerShell", json!({"command": "Get-Content .env"})));
        assert!(deny("PowerShell", json!({"command": "gci env:"})));
        // Setup sessions: walking searches refused; plain ones fine; Forge's real port caught.
        let o = Opts::parse(&["--setup", "--port", "7487"]);
        let d = |tool: &str, c: &str| denied_reason_with(tool, &json!({"command": c}), &o).is_some();
        for c in ["grep -rn KEY ~/projects/app", "grep -R x .", "grep --recursive x .", "rg STRIPE", "find . -name x -exec cat {} +", "ls | xargs cat", "/usr/bin/grep -ri key ."] {
            assert!(d("Bash", c), "{c}");
        }
        assert!(d("PowerShell", "Get-ChildItem -Recurse | Select-String KEY"));
        for c in ["grep -n main src/app.ts", "git grep KEY", "ls -la", "npm run build", "find . -name package.json"] {
            assert!(!d("Bash", c), "{c}");
        }
        assert!(!deny("Bash", json!({"command": "grep -rn KEY ."})), "only setup sessions refuse walking searches");
        assert!(d("Bash", "curl http://127.0.0.1:7487/api/projects"));
        assert_eq!(Opts::parse(&[]).port, None);
        // Claude started inside a Forge project shell: every shell call is refused (the keys are in its env).
        let o = Opts { forge_shell: Some("shop".into()), ..Opts::default() };
        for (tool, c) in [("Bash", "ls"), ("PowerShell", "dir"), ("Bash", "npm test")] {
            assert!(denied_reason_with(tool, &json!({"command": c}), &o).is_some_and(|r| r.contains("shop's keys")), "{c}");
        }
        assert!(denied_reason_with("Read", &json!({"file_path": "/x/src/a.ts"}), &o).is_none());
    }
}
