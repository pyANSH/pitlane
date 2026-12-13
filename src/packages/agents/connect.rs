//! One-click connect (PLAN-v5 §6): Settings > Agents > "Connect Claude Code" / "Connect T3 Code" and
//! `forge connect claude|t3`. Each writes Forge's MCP server entry, its skill and its hooks into the agent's own
//! config, after a preview (what changes, file by file) and with a backup of every file it touches.
//!
//! Where each tool keeps its config:
//!
//! * **Claude Code**: `$CLAUDE_CONFIG_DIR` when set, else the home folder. MCP servers in `.claude.json`
//!   (`<dir>/.claude.json`, or `~/.claude.json` without the variable) under `mcpServers` (user scope); hooks in
//!   `settings.json` (`<dir>/settings.json` or `~/.claude/settings.json`); skills in `skills/<name>/SKILL.md` next to it.
//!   When the `forge` plugin is enabled there (`enabledPlugins` has `forge@...`), the plugin already brings all three:
//!   nothing is written.
//! * **T3 Code**: runs agents through provider instances listed in its `userdata/settings.json` ([`T3_SETTINGS`],
//!   under `$T3CODE_HOME` or `~/.t3`): `providerInstances.<id>.driver` is `claudeAgent` (a Claude Code home: its
//!   `config.homePath`, default the normal Claude home) or `codex` (Codex: `$CODEX_HOME/config.toml` or
//!   `~/.codex/config.toml`, [`CODEX_CONFIG`], table `[mcp_servers.forge]`). Connecting T3 connects every one of those
//!   homes. T3's own environment-wide MCP list (its `t3_mcp_server_update` tool) lives in its server database and is
//!   not written by Forge; the provider homes are what its sessions read.
//!
//! * **Across WSL** ([`Homes::with_bridges`]): Forge on Windows with Claude Code inside WSL writes that Claude's
//!   `~/.claude.json`, `~/.claude/settings.json` and skills through `\\wsl$\<distro>\home\<you>`, pointing at this
//!   `forge.exe` as WSL reaches it (`/mnt/c/.../forge.exe`, Windows interop). An engine inside WSL with Claude Code on
//!   Windows writes `C:\Users\<you>\.claude.json` and `.claude\` (through `/mnt/c/Users/<you>`), pointing at
//!   `wsl.exe -d <distro> --exec <this forge>`.
//!
//! JSON files are edited in place (only the changed member is replaced, the rest of the file keeps its order and
//! formatting); a file that isn't valid JSON is left alone with a note. What Forge wrote last for each entry is kept
//! in `<data>/agents/connected.json`: `auto_connect` ([`auto_filter`]) writes an entry only when it is missing and
//! Forge never wrote it there, or when it is still exactly what Forge wrote last; anything the person changed (or took
//! out, or put back with Undo) stays as it is.

use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// T3 Code's settings file under its data folder.
pub const T3_SETTINGS: &str = "userdata/settings.json";
/// Codex's config under its home.
pub const CODEX_CONFIG: &str = "config.toml";
/// The skills Forge puts in every connected Claude home: (folder, text, the marker that says the file is Forge's).
pub const SKILLS: &[(&str, &str, &str)] = &[
    ("forge-share", include_str!("../../../plugin/skills/forge-share/SKILL.md"), "forge-managed:forge-share"),
    ("forge-agents", include_str!("../../../plugin/skills/forge-agents/SKILL.md"), "forge-managed:forge-agents"),
];
/// What Forge remembers about the entries it wrote (for `auto_connect`), under `<data>/agents`.
pub const WRITTEN: &str = "connected.json";
/// What `PreToolUse` guard-env watches (as the plugin's hooks.json).
const GUARD_MATCHER: &str = "Read|Grep|Glob|Bash|PowerShell|Edit|Write|MultiEdit|NotebookEdit";

/// How an agent starts this forge: `command`, then `pre`, then Forge's own arguments (`mcp`, `hook prompt`).
#[derive(Clone, Debug, PartialEq)]
pub struct Cmd {
    pub command: String,
    pub pre: Vec<String>,
}

impl Cmd {
    pub fn exe(exe: &str) -> Cmd {
        Cmd { command: exe.to_string(), pre: vec![] }
    }
    fn args(&self, rest: &[&str]) -> Value {
        json!(self.pre.iter().cloned().chain(rest.iter().map(|s| s.to_string())).collect::<Vec<_>>())
    }
}

/// A Claude Code home on the other side of WSL and how its Claude reaches this forge.
#[derive(Clone, Debug, PartialEq)]
pub struct Bridge {
    pub label: String,
    pub home: ClaudeHome,
    pub cmd: Cmd,
}

/// Forge on Windows, Claude Code inside WSL: that Claude's home read through `\\wsl$`, this `forge.exe` through
/// interop. None when the exe isn't on a drive WSL mounts.
pub fn wsl_bridge(w: &crate::ext::setup::agent::WslClaude, exe: &Path) -> Option<Bridge> {
    let exe = w.path_of(exe).ok()?;
    Some(Bridge { label: format!("Claude Code in WSL ({})", w.distro), home: ClaudeHome::of(&w.home_unc(), None), cmd: Cmd::exe(&exe) })
}

/// The engine inside WSL `distro`, Claude Code on Windows: every Windows user folder (`/mnt/c/Users/<u>`) that has a
/// Claude home, reaching this forge (`exe`, a Linux path) through `wsl.exe`.
pub fn windows_bridges(win_homes: &[PathBuf], distro: &str, exe: &str) -> Vec<Bridge> {
    win_homes
        .iter()
        .filter(|h| h.join(".claude").is_dir() || h.join(".claude.json").is_file())
        .map(|h| Bridge {
            label: format!("Claude Code on Windows ({})", h.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()),
            home: ClaudeHome::of(h, None),
            cmd: Cmd { command: "wsl.exe".into(), pre: vec!["-d".into(), distro.to_string(), "--exec".into(), exe.to_string()] },
        })
        .collect()
}

/// The folders the connect reads (tests give temporary ones).
#[derive(Clone, Debug)]
pub struct Homes {
    pub home: PathBuf,
    pub claude_config_dir: Option<PathBuf>,
    pub t3_home: PathBuf,
    pub codex_home: PathBuf,
    /// Claude Code homes across WSL (connecting Claude Code writes them too).
    pub bridged: Vec<Bridge>,
}

impl Homes {
    /// This computer's, from the environment.
    pub fn real() -> Homes {
        let home = crate::platform::home();
        Homes::under(&home, std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from), std::env::var_os("T3CODE_HOME").map(PathBuf::from), std::env::var_os("CODEX_HOME").map(PathBuf::from))
    }
    pub fn under(home: &Path, claude: Option<PathBuf>, t3: Option<PathBuf>, codex: Option<PathBuf>) -> Homes {
        Homes {
            home: home.to_path_buf(),
            claude_config_dir: claude.filter(|p| !p.as_os_str().is_empty()),
            t3_home: t3.unwrap_or_else(|| home.join(".t3")),
            codex_home: codex.unwrap_or_else(|| home.join(".codex")),
            bridged: vec![],
        }
    }

    /// With the Claude Code homes across WSL (`exe` is this forge as this side runs it): Forge on Windows finds
    /// Claude inside the default distro (the same probe the welcome uses, cached); an engine inside WSL finds the
    /// Windows users' Claude homes under `/mnt/c/Users`.
    pub fn with_bridges(mut self, exe: &str) -> Homes {
        if cfg!(windows)
            && let Some(w) = crate::ext::setup::agent::wsl_claude(false)
            && let Some(b) = wsl_bridge(&w, Path::new(exe))
        {
            self.bridged.push(b);
        }
        if crate::platform::in_wsl() {
            let distro = std::env::var("WSL_DISTRO_NAME").unwrap_or_default();
            self.bridged.extend(windows_bridges(&crate::runtime::windows_homes_from_wsl(), &distro, exe));
        }
        self
    }
}

/// A Claude Code home: where its MCP servers (`json`) and its settings and skills (`dir`) are.
#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeHome {
    pub json: PathBuf,
    pub dir: PathBuf,
}

impl ClaudeHome {
    /// `config_dir` is `$CLAUDE_CONFIG_DIR` (or a T3 provider's `homePath`); None: the default under `home`.
    pub fn of(home: &Path, config_dir: Option<&Path>) -> ClaudeHome {
        match config_dir {
            Some(d) => ClaudeHome { json: d.join(".claude.json"), dir: d.to_path_buf() },
            None => ClaudeHome { json: home.join(".claude.json"), dir: home.join(".claude") },
        }
    }
}

/// One file the connect writes: what, the changed part before and after (the preview), and the whole new text.
#[derive(Clone, Debug, Serialize)]
pub struct Change {
    pub path: PathBuf,
    pub what: String,
    pub before: Option<String>,
    pub after: String,
    pub exists: bool,
    #[serde(skip)]
    pub text: String,
    /// Which entry of the file: `mcp`, `hooks`, `skill:<name>`, `codex`.
    #[serde(skip)]
    pub key: String,
    /// Forge's entry as it is now (None: not there) and as Forge writes it (compared with what it wrote last).
    #[serde(skip)]
    pub entry_before: Option<Value>,
    #[serde(skip)]
    pub entry: Value,
    /// The tool's home is on this computer (auto_connect writes nothing for a tool that isn't there).
    #[serde(skip)]
    pub home_exists: bool,
}

/// What connecting would do.
#[derive(Clone, Debug, Serialize, Default)]
pub struct Plan {
    pub tool: String,
    pub changes: Vec<Change>,
    /// Homes found and anything left alone.
    pub notes: Vec<String>,
    /// Already connected: nothing to write.
    pub connected: bool,
}

// a small in-place JSON editor ------------------------------------------------------------------------------------------

fn ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn end_of_string(b: &[u8], mut i: usize) -> Option<usize> {
    i += 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

fn end_of_value(b: &[u8], i: usize) -> Option<usize> {
    match *b.get(i)? {
        b'"' => end_of_string(b, i),
        b'{' | b'[' => {
            let mut depth = 0i32;
            let mut j = i;
            while j < b.len() {
                match b[j] {
                    b'"' => {
                        j = end_of_string(b, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return Some(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => {
            let mut j = i;
            while j < b.len() && !matches!(b[j], b',' | b'}' | b']') && !b[j].is_ascii_whitespace() {
                j += 1;
            }
            Some(j)
        }
    }
}

/// The members of the object whose `{` is at `at`: (key, value start, value end).
fn members(text: &str, at: usize) -> Option<Vec<(String, usize, usize)>> {
    let b = text.as_bytes();
    let mut out = vec![];
    let mut i = ws(b, at + 1);
    if b.get(i) == Some(&b'}') {
        return Some(out);
    }
    loop {
        if b.get(i) != Some(&b'"') {
            return None;
        }
        let ke = end_of_string(b, i)?;
        let key: String = serde_json::from_str(&text[i..ke]).ok()?;
        i = ws(b, ke);
        if b.get(i) != Some(&b':') {
            return None;
        }
        let vs = ws(b, i + 1);
        let ve = end_of_value(b, vs)?;
        out.push((key, vs, ve));
        i = ws(b, ve);
        match b.get(i) {
            Some(b',') => i = ws(b, i + 1),
            Some(b'}') => return Some(out),
            _ => return None,
        }
    }
}

fn pretty_at(v: &Value, depth: usize) -> String {
    let pad = "  ".repeat(depth);
    serde_json::to_string_pretty(v).unwrap_or_default().replace('\n', &format!("\n{pad}"))
}

fn set_in(text: &str, at: usize, path: &[&str], value: &Value, depth: usize) -> Option<String> {
    let (key, rest) = path.split_first()?;
    let ms = members(text, at)?;
    if let Some((_, vs, ve)) = ms.iter().find(|m| m.0 == *key) {
        if rest.is_empty() || text.as_bytes()[*vs] != b'{' {
            let mut v = value.clone();
            for k in rest.iter().rev() {
                v = json!({ *k: v });
            }
            return Some(format!("{}{}{}", &text[..*vs], pretty_at(&v, depth + 1), &text[*ve..]));
        }
        return set_in(text, *vs, rest, value, depth + 1);
    }
    let mut v = value.clone();
    for k in rest.iter().rev() {
        v = json!({ *k: v });
    }
    let pad = "  ".repeat(depth + 1);
    let item = format!("\n{pad}{}: {}", serde_json::to_string(key).ok()?, pretty_at(&v, depth + 1));
    let insert = at + 1;
    if ms.is_empty() {
        let close = text[insert..].find('}')? + insert;
        Some(format!("{}{item}\n{}{}", &text[..insert], "  ".repeat(depth), &text[close..]))
    } else {
        Some(format!("{}{item},{}", &text[..insert], &text[insert..]))
    }
}

/// `text` (a JSON object) with `path` set to `value`, everything else as it was. Err when the text isn't a JSON object.
pub fn json_set(text: &str, path: &[&str], value: &Value) -> Result<String, String> {
    if text.trim().is_empty() {
        let mut v = value.clone();
        for k in path.iter().rev() {
            v = json!({ *k: v });
        }
        return Ok(serde_json::to_string_pretty(&v).unwrap_or_default() + "\n");
    }
    let parsed: Value = serde_json::from_str(text).map_err(|_| "isn't valid JSON".to_string())?;
    if !parsed.is_object() {
        return Err("isn't a JSON object".into());
    }
    let at = ws(text.as_bytes(), 0);
    let out = set_in(text, at, path, value, 0).ok_or("couldn't be read")?;
    // Belt and braces: the result is valid and holds exactly the change.
    let mut want = parsed;
    let mut cur = &mut want;
    for k in &path[..path.len() - 1] {
        if !cur[*k].is_object() {
            cur[*k] = json!({});
        }
        cur = &mut cur[*k];
    }
    cur[path[path.len() - 1]] = value.clone();
    match serde_json::from_str::<Value>(&out) {
        Ok(v) if v == want => Ok(out),
        _ => Err("couldn't be edited safely".into()),
    }
}

// Claude Code ----------------------------------------------------------------------------------------------------------

/// The `forge` MCP server entry for a forge started as `cmd`.
pub fn server_entry(cmd: &Cmd) -> Value {
    json!({"type": "stdio", "command": cmd.command, "args": cmd.args(&["mcp"])})
}

fn read_json(p: &Path) -> Result<Option<(String, Value)>, String> {
    match std::fs::read_to_string(p) {
        Ok(t) if t.trim().is_empty() => Ok(Some((t, json!({})))),
        Ok(t) => serde_json::from_str(&t).map(|v| Some((t, v))).map_err(|_| format!("{} isn't valid JSON, so Forge left it alone", p.display())),
        Err(_) => Ok(None),
    }
}

/// The forge plugin is enabled in this Claude home (it brings the server, the hooks and the skills itself).
pub fn plugin_enabled(settings: &Value) -> bool {
    settings["enabledPlugins"].as_object().is_some_and(|m| m.iter().any(|(k, v)| k.starts_with("forge@") && *v == json!(true)))
}

fn is_ours(h: &Value, verb: &str) -> bool {
    let args_end = h["args"].as_array().is_some_and(|a| a.len() >= 2 && a[a.len() - 2] == "hook" && a[a.len() - 1] == verb);
    args_end || h["command"].as_str().is_some_and(|c| c.trim_end().ends_with(&format!("hook {verb}")))
}

/// Forge's own hooks in `hooks` (None: there are none).
fn ours(hooks: &Value) -> Option<Value> {
    let v: Vec<Value> = ["SessionStart", "PreToolUse"]
        .iter()
        .flat_map(|ev| hooks[*ev].as_array().into_iter().flatten().flat_map(|g| g["hooks"].as_array().into_iter().flatten()))
        .filter(|h| is_ours(h, "prompt") || is_ours(h, "guard-env"))
        .cloned()
        .collect();
    (!v.is_empty()).then_some(Value::Array(v))
}

/// `hooks` with Forge's SessionStart prompt and PreToolUse env guard (each once, pointing at a forge started as `cmd`).
pub fn with_hooks(hooks: &Value, cmd: &Cmd) -> Value {
    let mut out = if hooks.is_object() { hooks.clone() } else { json!({}) };
    for (event, verb, matcher, timeout) in [("SessionStart", "prompt", None, 5), ("PreToolUse", "guard-env", Some(GUARD_MATCHER), 10)] {
        let groups = out[event].as_array().cloned().unwrap_or_default();
        let mut kept: Vec<Value> = groups
            .into_iter()
            .filter_map(|mut g| {
                let Some(hs) = g["hooks"].as_array() else { return Some(g) };
                let hs: Vec<Value> = hs.iter().filter(|h| !is_ours(h, verb)).cloned().collect();
                if hs.is_empty() {
                    return None;
                }
                g["hooks"] = Value::Array(hs);
                Some(g)
            })
            .collect();
        let mut g = json!({"hooks": [{"type": "command", "command": cmd.command, "args": cmd.args(&["hook", verb]), "timeout": timeout}]});
        if let Some(m) = matcher {
            g["matcher"] = json!(m);
        }
        kept.push(g);
        out[event] = Value::Array(kept);
    }
    out
}

/// Whether `hooks` already has Forge's two hooks exactly as [`with_hooks`] writes them.
fn hooks_current(hooks: &Value, cmd: &Cmd) -> bool {
    let has = |event: &str, verb: &str| {
        let mine: Vec<&Value> = hooks[event].as_array().into_iter().flatten().flat_map(|g| g["hooks"].as_array().into_iter().flatten()).filter(|h| is_ours(h, verb)).collect();
        mine.len() == 1 && mine[0]["command"] == cmd.command.as_str() && mine[0]["args"] == cmd.args(&["hook", verb])
    };
    has("SessionStart", "prompt") && has("PreToolUse", "guard-env")
}

/// A short fingerprint of a text (what Forge remembers of a skill it wrote).
fn fnv(text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// What connecting one Claude home would write.
pub fn plan_claude_home(h: &ClaudeHome, exe: &str, label: &str, plan: &mut Plan) {
    plan_claude_home_cmd(h, &Cmd::exe(exe), label, plan)
}

/// What connecting one Claude home would write, for a forge that Claude starts as `cmd`.
pub fn plan_claude_home_cmd(h: &ClaudeHome, cmd: &Cmd, label: &str, plan: &mut Plan) {
    let settings_path = h.dir.join("settings.json");
    let settings = read_json(&settings_path);
    if let Ok(Some((_, s))) = &settings
        && plugin_enabled(s)
    {
        plan.notes.push(format!("{label}: the forge plugin is enabled there, so it already has Forge."));
        return;
    }
    let home_exists = h.dir.is_dir() || h.json.is_file();
    let before = plan.changes.len();
    // The MCP server.
    match read_json(&h.json) {
        Err(x) => plan.notes.push(x),
        Ok(cur) => {
            let want = server_entry(cmd);
            let (text, v) = cur.clone().unwrap_or_default();
            if v["mcpServers"]["forge"] != want {
                match json_set(&text, &["mcpServers", "forge"], &want) {
                    Ok(t) => plan.changes.push(Change {
                        path: h.json.clone(),
                        what: format!("{label}: Forge's MCP server (mcpServers.forge)"),
                        before: v["mcpServers"].get("forge").map(|x| serde_json::to_string_pretty(x).unwrap_or_default()),
                        after: serde_json::to_string_pretty(&want).unwrap_or_default(),
                        exists: cur.is_some(),
                        text: t,
                        key: "mcp".into(),
                        entry_before: v["mcpServers"].get("forge").cloned(),
                        entry: want,
                        home_exists,
                    }),
                    Err(x) => plan.notes.push(format!("{} {x}, so Forge left it alone", h.json.display())),
                }
            }
        }
    }
    // The hooks.
    match settings {
        Err(x) => plan.notes.push(x),
        Ok(cur) => {
            let (text, v) = cur.clone().unwrap_or_default();
            if !hooks_current(&v["hooks"], cmd) {
                let want = with_hooks(&v["hooks"], cmd);
                match json_set(&text, &["hooks"], &want) {
                    Ok(t) => plan.changes.push(Change {
                        path: settings_path.clone(),
                        what: format!("{label}: Forge's hooks (session prompt, env file guard)"),
                        before: v.get("hooks").map(|x| serde_json::to_string_pretty(x).unwrap_or_default()),
                        after: serde_json::to_string_pretty(&want).unwrap_or_default(),
                        exists: cur.is_some(),
                        text: t,
                        key: "hooks".into(),
                        entry_before: ours(&v["hooks"]),
                        entry: ours(&want).unwrap_or(Value::Null),
                        home_exists,
                    }),
                    Err(x) => plan.notes.push(format!("{} {x}, so Forge left it alone", settings_path.display())),
                }
            }
        }
    }
    // The skills (a file without Forge's marker is the person's own and stays).
    for (name, text, marker) in SKILLS {
        let skill = h.dir.join("skills").join(name).join("SKILL.md");
        match std::fs::read_to_string(&skill) {
            Ok(now) if now == *text => {}
            Ok(now) if !now.contains(marker) => plan.notes.push(format!("{} is your own, so Forge left it alone", skill.display())),
            now => plan.changes.push(Change {
                path: skill.clone(),
                what: format!("{label}: Forge's skill {name}"),
                before: now.as_ref().ok().map(|_| "(an older version)".to_string()),
                after: text.lines().take(6).collect::<Vec<_>>().join("\n"),
                exists: now.is_ok(),
                text: text.to_string(),
                key: format!("skill:{name}"),
                entry_before: now.as_ref().ok().map(|t| json!(fnv(t))),
                entry: json!(fnv(text)),
                home_exists,
            }),
        }
    }
    if plan.changes.len() == before {
        plan.notes.push(format!("{label}: already connected."));
    }
}

/// Connecting Claude Code: its home here, and the ones across WSL ([`Homes::bridged`]).
pub fn plan_claude(homes: &Homes, exe: &str) -> Plan {
    let mut plan = Plan { tool: "claude-code".into(), ..Default::default() };
    let h = ClaudeHome::of(&homes.home, homes.claude_config_dir.as_deref());
    plan_claude_home(&h, exe, "Claude Code", &mut plan);
    for b in &homes.bridged {
        plan_claude_home_cmd(&b.home, &b.cmd, &b.label, &mut plan);
    }
    plan.connected = plan.changes.is_empty();
    plan
}

// T3 Code -----------------------------------------------------------------------------------------------------------------

/// T3's provider homes from its settings: (label, Claude home) and whether any Codex instance is on.
pub fn t3_providers(homes: &Homes, settings: &Value) -> (Vec<(String, ClaudeHome)>, bool) {
    let expand = |p: &str| -> PathBuf {
        match p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
            Some(r) => homes.home.join(r),
            None if p == "~" => homes.home.clone(),
            None => PathBuf::from(p),
        }
    };
    let mut claude: Vec<(String, ClaudeHome)> = vec![];
    let mut codex = false;
    let instances = settings["providerInstances"].as_object().cloned().unwrap_or_default();
    // T3's built-in Claude instance uses the default home even when settings don't list it.
    let mut list: Vec<(String, Value)> = instances.into_iter().collect();
    if !list.iter().any(|(k, _)| k == "claudeAgent") {
        list.insert(0, ("claudeAgent".into(), json!({"driver": "claudeAgent"})));
    }
    for (id, inst) in list {
        if inst["enabled"] == false {
            continue;
        }
        match inst["driver"].as_str().unwrap_or("") {
            "claudeAgent" => {
                let dir = inst["config"]["homePath"].as_str().filter(|s| !s.is_empty()).map(expand);
                let h = ClaudeHome::of(&homes.home, dir.as_deref());
                let name = inst["displayName"].as_str().unwrap_or(&id).to_string();
                if !claude.iter().any(|(_, x)| *x == h) {
                    claude.push((format!("T3 Code ({name})"), h));
                }
            }
            "codex" => codex = true,
            _ => {}
        }
    }
    (claude, codex)
}

fn toml_str(s: &str) -> String {
    if s.contains('\'') { format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")) } else { format!("'{s}'") }
}

/// Codex's config with `[mcp_servers.forge]` (appended once; an existing table is the person's and stays).
pub fn codex_with_forge(text: &str, exe: &str) -> Option<String> {
    if text.lines().any(|l| l.trim() == "[mcp_servers.forge]") {
        return None;
    }
    let mut out = text.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&format!("# Added by Forge (forge connect t3)\n[mcp_servers.forge]\ncommand = {}\nargs = [\"mcp\"]\n", toml_str(exe)));
    Some(out)
}

/// Connecting T3 Code: every Claude home and the Codex config its providers use.
pub fn plan_t3(homes: &Homes, exe: &str) -> Result<Plan, String> {
    let file = homes.t3_home.join(T3_SETTINGS);
    let text = std::fs::read_to_string(&file).map_err(|_| format!("T3 Code isn't set up on this computer ({} not found).", file.display()))?;
    let settings: Value = serde_json::from_str(&text).map_err(|_| format!("{} isn't valid JSON.", file.display()))?;
    let (claude, codex) = t3_providers(homes, &settings);
    let mut plan = Plan { tool: "t3".into(), ..Default::default() };
    for (label, h) in &claude {
        plan_claude_home(h, exe, label, &mut plan);
    }
    if codex {
        let path = homes.codex_home.join(CODEX_CONFIG);
        let cur = std::fs::read_to_string(&path).ok();
        match codex_with_forge(cur.as_deref().unwrap_or(""), exe) {
            Some(t) => plan.changes.push(Change {
                path: path.clone(),
                what: "T3 Code (Codex): Forge's MCP server ([mcp_servers.forge])".into(),
                before: None,
                after: format!("[mcp_servers.forge]\ncommand = {}\nargs = [\"mcp\"]", toml_str(exe)),
                exists: cur.is_some(),
                text: t,
                key: "codex".into(),
                entry_before: None,
                entry: json!(exe),
                home_exists: homes.codex_home.is_dir(),
            }),
            None => plan.notes.push("T3 Code (Codex): already connected.".into()),
        }
    }
    plan.connected = plan.changes.is_empty();
    Ok(plan)
}

pub fn plan(tool: &str, homes: &Homes, exe: &str) -> Result<Plan, String> {
    match tool {
        "claude" | "claude-code" => Ok(plan_claude(homes, exe)),
        "t3" => plan_t3(homes, exe),
        _ => Err(format!("Forge connects `claude` or `t3`, not `{tool}`.")),
    }
}

// apply, backup, undo ----------------------------------------------------------------------------------------------------

/// Writes the plan; every file that existed is copied into a new folder under `backups` first (its `manifest.json`
/// says where each came from, and which files are new). Returns what was written and the backup folder.
pub fn apply(plan: &Plan, backups: &Path) -> Result<Value, String> {
    if plan.changes.is_empty() {
        return Ok(json!({"written": [], "backup": Value::Null, "notes": plan.notes}));
    }
    let dir = backups.join(format!("{}-{}-{}", crate::store::now(), plan.tool, super::jobs::rand_hex(2)));
    std::fs::create_dir_all(&dir).map_err(|x| format!("{}: {x}", dir.display()))?;
    let mut manifest = vec![];
    for (i, c) in plan.changes.iter().enumerate() {
        if c.exists {
            let copy = dir.join(format!("{i}-{}", c.path.file_name().and_then(|n| n.to_str()).unwrap_or("file")));
            std::fs::copy(&c.path, &copy).map_err(|x| format!("couldn't back up {}: {x}", c.path.display()))?;
            manifest.push(json!({"path": c.path, "copy": copy}));
        } else {
            manifest.push(json!({"path": c.path, "copy": Value::Null}));
        }
    }
    std::fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&manifest).unwrap_or_default()).map_err(|x| x.to_string())?;
    let mut written = vec![];
    for c in &plan.changes {
        if let Some(p) = c.path.parent() {
            std::fs::create_dir_all(p).map_err(|x| format!("{}: {x}", p.display()))?;
        }
        let tmp = c.path.with_extension(format!("forge-{}.tmp", super::jobs::rand_hex(2)));
        std::fs::write(&tmp, &c.text).map_err(|x| format!("{}: {x}", tmp.display()))?;
        std::fs::rename(&tmp, &c.path).map_err(|x| format!("{}: {x}", c.path.display()))?;
        written.push(c.path.clone());
    }
    if let Some(agents) = backups.parent() {
        remember(agents, plan);
    }
    Ok(json!({"written": written, "backup": dir, "notes": plan.notes}))
}

fn written_key(c: &Change) -> String {
    format!("{}#{}", c.path.to_string_lossy(), c.key)
}

/// What Forge wrote last for each entry (`<agents>/connected.json`, `agents` is `<data>/agents`).
pub fn written(agents: &Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(agents.join(WRITTEN)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

fn remember(agents: &Path, plan: &Plan) {
    let mut m = written(agents);
    for c in &plan.changes {
        m.insert(written_key(c), c.entry.clone());
    }
    let _ = std::fs::write(agents.join(WRITTEN), serde_json::to_string_pretty(&m).unwrap_or_default());
}

/// Keeps the changes `auto_connect` may make on its own; returns what it leaves alone. An entry is written when the
/// tool's home is here and the entry is missing and Forge never wrote it there, or when it is still exactly what
/// Forge wrote last (Forge updates its own entry). An entry the person changed, or took out after Forge wrote it
/// (Undo included), stays. Forge's marked skills count as Forge's own.
pub fn auto_filter(plan: &mut Plan, written: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut left = vec![];
    plan.changes.retain(|c| {
        let last = written.get(&written_key(c));
        let ok = c.home_exists
            && match (&c.entry_before, last) {
                (None, None) => true,
                (None, Some(_)) => false,
                (Some(b), Some(l)) => b == l,
                (Some(_), None) => c.key.starts_with("skill:"),
            };
        if !ok && c.home_exists {
            left.push(format!("{}: changed by you, so Forge left it alone", c.what));
        }
        ok
    });
    plan.connected = plan.changes.is_empty();
    left
}

/// Puts back what a connect changed, from its backup folder (files it created are removed).
pub fn undo(backup: &Path) -> Result<Value, String> {
    let m: Vec<Value> = serde_json::from_str(&std::fs::read_to_string(backup.join("manifest.json")).map_err(|_| format!("{} is not a Forge connect backup", backup.display()))?).map_err(|x| x.to_string())?;
    let mut restored = vec![];
    for x in m {
        let Some(path) = x["path"].as_str().map(PathBuf::from) else { continue };
        match x["copy"].as_str() {
            Some(c) => {
                std::fs::copy(c, &path).map_err(|e| format!("{}: {e}", path.display()))?;
            }
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
        restored.push(path);
    }
    Ok(json!({"restored": restored}))
}

/// The backups folder under Forge's data.
pub fn backups_dir(data: &Path) -> PathBuf {
    data.join("agents").join("backups")
}

/// The newest connect backup (for "Undo" right after a connect).
pub fn latest_backup(data: &Path) -> Option<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(backups_dir(data)).ok()?.flatten().map(|e| e.path()).filter(|p| p.join("manifest.json").is_file()).collect();
    v.sort();
    v.pop()
}

/// Whether Forge's MCP server is in a Claude home (or its plugin).
pub fn claude_connected(h: &ClaudeHome) -> bool {
    let s = read_json(&h.dir.join("settings.json")).ok().flatten().map(|x| x.1).unwrap_or_default();
    plugin_enabled(&s) || read_json(&h.json).ok().flatten().is_some_and(|(_, v)| v["mcpServers"].get("forge").is_some())
}

/// Connected state of both tools (for the window).
pub fn status(homes: &Homes) -> Value {
    let claude = ClaudeHome::of(&homes.home, homes.claude_config_dir.as_deref());
    let t3 = std::fs::read_to_string(homes.t3_home.join(T3_SETTINGS)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let t3v = t3.map(|s| {
        let (homes_, codex) = t3_providers(homes, &s);
        let codex_ok = !codex || std::fs::read_to_string(homes.codex_home.join(CODEX_CONFIG)).is_ok_and(|t| t.lines().any(|l| l.trim() == "[mcp_servers.forge]"));
        json!({"found": true, "connected": homes_.iter().all(|(_, h)| claude_connected(h)) && codex_ok, "homes": homes_.iter().map(|(l, h)| json!({"label": l, "dir": h.dir, "connected": claude_connected(h)})).collect::<Vec<_>>(), "codex": codex})
    });
    json!({
        "claude": {"dir": claude.dir, "connected": claude_connected(&claude)},
        "t3": t3v.unwrap_or_else(|| json!({"found": false, "connected": false})),
    })
}
