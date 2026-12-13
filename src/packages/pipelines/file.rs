//! `.forge/pipeline.yml`: a project's pipelines. Read with the config files' YAML subset (`frontmatter::parse`),
//! checked here with one sentence per problem (which pipeline, which step), written back in block style.
//!
//! ```yaml
//! version: 1
//! pipelines:
//!   - name: ci
//!     triggers: [push, manual]
//!     steps:
//!       - scan
//!       - install
//!       - test: { command: "npm test", continue_on_error: true }
//!       - kind: deploy
//!         target: prod
//!   - name: nightly
//!     triggers: [schedule]
//!     schedule: "02:00"
//!     steps: [install, test, security]
//! ```
//!
//! A step is its kind alone (`- test`), a one-key map (`- test: { command: ... }`) or a map with `kind`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::path::Path;

/// Where the file lives in a project.
pub const PATH: &str = ".forge/pipeline.yml";

/// Every step kind, in the order a pipeline usually has them.
pub const KINDS: &[&str] = &["scan", "install", "test", "security", "qa-agent", "build", "checkpoint", "merge", "deploy"];

/// Every trigger.
pub const TRIGGERS: &[&str] = &["push", "worktree", "schedule", "manual"];

/// Kinds that run a shell command (theirs, or one Forge picks from the project's files).
pub const COMMAND_KINDS: &[&str] = &["install", "test", "build"];

/// The longest a step may run (seconds): two hours.
pub const MAX_TIMEOUT: u64 = 7200;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Step {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub continue_on_error: bool,
    /// Seconds; none: the kind's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    /// `deploy` only: the deploy target (name or id); none: the project's default target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Command steps: the environment (name or slug) whose vault values the command gets; none: the project's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
}

impl Step {
    pub fn new(kind: &str) -> Step {
        Step { kind: kind.into(), ..Default::default() }
    }
    /// Only its kind: written as `- kind`.
    fn plain(&self) -> bool {
        self.command.is_none() && !self.continue_on_error && self.timeout.is_none() && self.target.is_none() && self.environment.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Pipeline {
    pub name: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    /// "HH:MM", local time, for the `schedule` trigger.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,
    #[serde(default)]
    pub steps: Vec<Step>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct PipelineFile {
    #[serde(default)]
    pub pipelines: Vec<Pipeline>,
}

impl PipelineFile {
    pub fn get(&self, name: &str) -> Option<&Pipeline> {
        self.pipelines.iter().find(|p| p.name == name)
    }
    /// `name`, or the first pipeline that runs by hand (else the first).
    pub fn pick(&self, name: Option<&str>) -> Result<&Pipeline, String> {
        match name.filter(|n| !n.is_empty()) {
            Some(n) => self.get(n).ok_or_else(|| format!("no pipeline named `{n}` in {PATH} (it has: {})", self.names().join(", "))),
            None => self.pipelines.iter().find(|p| p.triggers.iter().any(|t| t == "manual")).or(self.pipelines.first()).ok_or_else(|| format!("{PATH} has no pipelines")),
        }
    }
    pub fn names(&self) -> Vec<String> {
        self.pipelines.iter().map(|p| p.name.clone()).collect()
    }
}

/// The starting file for a project: one `ci` pipeline run by hand and on push.
pub fn starter() -> PipelineFile {
    PipelineFile {
        pipelines: vec![Pipeline {
            name: "ci".into(),
            triggers: vec!["push".into(), "manual".into()],
            schedule: None,
            steps: ["install", "test", "security"].iter().map(|k| Step::new(k)).collect(),
        }],
    }
}

// reading ---------------------------------------------------------------------------------------------------------------

/// Parses and checks the text. Errors: every problem found, one sentence each.
pub fn parse(text: &str) -> Result<PipelineFile, Vec<String>> {
    let m = super::super::frontmatter::parse(text).map_err(|x| vec![x])?;
    from_map(&m)
}

fn from_map(m: &Map<String, Value>) -> Result<PipelineFile, Vec<String>> {
    let mut bad = vec![];
    for k in m.keys() {
        if k != "version" && k != "pipelines" {
            bad.push(format!("unknown key `{k}` (the file has `version` and `pipelines`)"));
        }
    }
    match m.get("version") {
        None | Some(Value::Null) => {}
        Some(v) if v.as_i64() == Some(1) => {}
        Some(v) => bad.push(format!("version {v}: this Forge reads version 1")),
    }
    let mut out = PipelineFile::default();
    match m.get("pipelines") {
        None | Some(Value::Null) => {}
        Some(Value::Array(list)) => {
            for (i, p) in list.iter().enumerate() {
                if let Some(p) = pipeline(i, p, &mut bad) {
                    out.pipelines.push(p);
                }
            }
        }
        Some(_) => bad.push("`pipelines` must be a list (`- name: ci` items)".into()),
    }
    let mut seen = std::collections::HashSet::new();
    for p in &out.pipelines {
        if !seen.insert(p.name.clone()) {
            bad.push(format!("pipeline `{}` appears twice", p.name));
        }
    }
    if bad.is_empty() { Ok(out) } else { Err(bad) }
}

fn pipeline(i: usize, v: &Value, bad: &mut Vec<String>) -> Option<Pipeline> {
    let Some(o) = v.as_object() else {
        bad.push(format!("pipeline {}: expected `name:`, `triggers:` and `steps:`", i + 1));
        return None;
    };
    let name = o.get("name").and_then(scalar).unwrap_or_default();
    let label = if name.is_empty() { format!("pipeline {}", i + 1) } else { format!("pipeline `{name}`") };
    if name.is_empty() {
        bad.push(format!("{label}: needs a `name`"));
    } else if !valid_name(&name) {
        bad.push(format!("{label}: a name is letters, digits, `-` and `_` (at most 40)"));
    }
    for k in o.keys() {
        if !["name", "triggers", "schedule", "steps"].contains(&k.as_str()) {
            bad.push(format!("{label}: unknown key `{k}` (name, triggers, schedule, steps)"));
        }
    }
    let triggers: Vec<String> = match o.get("triggers") {
        None | Some(Value::Null) => vec!["manual".into()],
        Some(Value::Array(a)) => a.iter().map(|t| scalar(t).unwrap_or_default()).collect(),
        Some(t) => vec![scalar(t).unwrap_or_default()],
    };
    for t in &triggers {
        if !TRIGGERS.contains(&t.as_str()) {
            bad.push(format!("{label}: unknown trigger `{t}` (one of {})", TRIGGERS.join(", ")));
        }
    }
    let schedule = o.get("schedule").and_then(scalar).filter(|s| !s.is_empty());
    match (&schedule, triggers.iter().any(|t| t == "schedule")) {
        (Some(s), _) if parse_hhmm(s).is_none() => bad.push(format!("{label}: schedule `{s}` is not a time like \"02:00\"")),
        (None, true) => bad.push(format!("{label}: the schedule trigger needs `schedule: \"HH:MM\"`")),
        _ => {}
    }
    let steps: Vec<Step> = match o.get("steps") {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.iter().enumerate().filter_map(|(j, s)| step(&label, j, s, bad)).collect(),
        Some(_) => {
            bad.push(format!("{label}: `steps` must be a list"));
            vec![]
        }
    };
    if steps.is_empty() {
        bad.push(format!("{label}: has no steps"));
    }
    Some(Pipeline { name, triggers, schedule, steps })
}

fn step(label: &str, j: usize, v: &Value, bad: &mut Vec<String>) -> Option<Step> {
    let at = format!("{label}, step {}", j + 1);
    let (kind, opts): (String, Map<String, Value>) = match v {
        Value::String(k) => (k.clone(), Map::new()),
        Value::Object(o) if o.contains_key("kind") => {
            let mut o = o.clone();
            let k = o.remove("kind").as_ref().and_then(scalar).unwrap_or_default();
            (k, o)
        }
        Value::Object(o) if o.len() == 1 => {
            let (k, rest) = o.iter().next().unwrap();
            match rest {
                Value::Object(r) => (k.clone(), r.clone()),
                Value::Null => (k.clone(), Map::new()),
                _ => {
                    bad.push(format!("{at} ({k}): its options are a map, like `- {k}: {{ command: \"...\" }}`"));
                    return None;
                }
            }
        }
        _ => {
            bad.push(format!("{at}: a step is a kind (`- test`) or a map with `kind:`"));
            return None;
        }
    };
    let at = format!("{at} ({kind})");
    if !KINDS.contains(&kind.as_str()) {
        bad.push(format!("{at}: unknown kind (one of {})", KINDS.join(", ")));
        return None;
    }
    let mut s = Step::new(&kind);
    for (k, v) in &opts {
        match k.as_str() {
            "command" => match scalar(v).filter(|c| !c.trim().is_empty()) {
                Some(c) if c.contains('\n') => bad.push(format!("{at}: `command` is one line")),
                Some(c) if super::super::config::looks_secret("command", &c) => bad.push(format!("{at}: `command` looks like it holds a secret value: keep secrets in Forge's vault, never in this file")),
                Some(c) => s.command = Some(c),
                None => bad.push(format!("{at}: `command` is a line of shell")),
            },
            "continue_on_error" => match v.as_bool() {
                Some(b) => s.continue_on_error = b,
                None => bad.push(format!("{at}: `continue_on_error` is true or false")),
            },
            "timeout" => match v.as_u64() {
                Some(t) if (1..=MAX_TIMEOUT).contains(&t) => s.timeout = Some(t),
                _ => bad.push(format!("{at}: `timeout` is seconds, 1 to {MAX_TIMEOUT}")),
            },
            "target" if kind == "deploy" => match scalar(v).filter(|t| !t.is_empty()) {
                Some(t) => s.target = Some(t),
                None => bad.push(format!("{at}: `target` names a deploy target")),
            },
            "environment" => match scalar(v).filter(|t| !t.trim().is_empty()) {
                Some(t) => s.environment = Some(t.trim().to_string()),
                None => bad.push(format!("{at}: `environment` names one of the project's environments")),
            },
            other => bad.push(format!("{at}: unknown option `{other}` (command, continue_on_error, timeout, environment{})", if kind == "deploy" { ", target" } else { "" })),
        }
    }
    if s.command.is_some() && !COMMAND_KINDS.contains(&kind.as_str()) && kind != "scan" && kind != "security" {
        bad.push(format!("{at}: `command` only applies to install, test, build, scan and security"));
    }
    Some(s)
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// "HH:MM" as minutes after midnight.
pub fn parse_hhmm(s: &str) -> Option<u32> {
    let (h, m) = s.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60 && s.trim().len() <= 5).then_some(h * 60 + m)
}

/// Checks a file built in the window (or sent as JSON): the same rules as reading it.
pub fn check(f: &PipelineFile) -> Result<(), Vec<String>> {
    parse(&write(f)).map(|_| ())
}

/// The file from JSON (`{pipelines: [...]}` as `PipelineFile` serializes), checked.
pub fn from_json(v: &Value) -> Result<PipelineFile, Vec<String>> {
    let f: PipelineFile = serde_json::from_value(v.clone()).map_err(|x| vec![format!("not a pipeline file: {x}")])?;
    check(&f)?;
    Ok(f)
}

// writing ---------------------------------------------------------------------------------------------------------------

/// The file in block style (what `parse` reads back to the same value).
pub fn write(f: &PipelineFile) -> String {
    use super::super::frontmatter::inline;
    let mut out = String::from("# Forge pipelines (PLAN-v5 §9). Steps: scan, install, test, security, qa-agent, build, checkpoint, merge, deploy.\n# Triggers: push, worktree, schedule (with schedule: \"HH:MM\"), manual. Never a secret here: Forge's vault keeps them.\nversion: 1\npipelines:\n");
    if f.pipelines.is_empty() {
        out = out.replace("pipelines:\n", "pipelines: []\n");
    }
    for p in &f.pipelines {
        out.push_str(&format!("  - name: {}\n", inline(&json!(p.name))));
        out.push_str(&format!("    triggers: {}\n", inline(&json!(p.triggers))));
        if let Some(s) = &p.schedule {
            out.push_str(&format!("    schedule: {}\n", inline(&json!(s))));
        }
        if p.steps.is_empty() {
            out.push_str("    steps: []\n");
            continue;
        }
        out.push_str("    steps:\n");
        for s in &p.steps {
            if s.plain() {
                out.push_str(&format!("      - {}\n", s.kind));
                continue;
            }
            out.push_str(&format!("      - kind: {}\n", s.kind));
            if let Some(c) = &s.command {
                out.push_str(&format!("        command: {}\n", inline(&json!(c))));
            }
            if s.continue_on_error {
                out.push_str("        continue_on_error: true\n");
            }
            if let Some(t) = s.timeout {
                out.push_str(&format!("        timeout: {t}\n"));
            }
            if let Some(t) = &s.target {
                out.push_str(&format!("        target: {}\n", inline(&json!(t))));
            }
            if let Some(t) = &s.environment {
                out.push_str(&format!("        environment: {}\n", inline(&json!(t))));
            }
        }
    }
    out
}

// the project's file ------------------------------------------------------------------------------------------------

/// A file that does not read: its text and every problem.
pub type Unreadable = (String, Vec<String>);

/// The project's file: None when it has none; Err with every problem when it does not read.
pub fn read(repo: &Path) -> Result<Option<(String, PipelineFile)>, Unreadable> {
    match std::fs::read_to_string(repo.join(PATH)) {
        Err(_) => Ok(None),
        Ok(text) => match parse(&text) {
            Ok(f) => Ok(Some((text, f))),
            Err(x) => Err((text, x)),
        },
    }
}

/// Writes the project's file (checked first), atomically.
pub fn save(repo: &Path, f: &PipelineFile) -> Result<String, String> {
    check(f).map_err(|x| x.join("; "))?;
    let text = write(f);
    save_text(repo, &text)?;
    Ok(text)
}

/// Writes text that already parsed.
pub fn save_text(repo: &Path, text: &str) -> Result<(), String> {
    let path = repo.join(PATH);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|x| format!("{}: {x}", d.display()))?;
    }
    let tmp = path.with_extension("yml.tmp");
    std::fs::write(&tmp, text).map_err(|x| format!("{}: {x}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|x| format!("{}: {x}", path.display()))
}

// default commands ------------------------------------------------------------------------------------------------------

/// The command a step runs: its own, else one picked from the project's files (None: nothing to run here).
pub fn command_for(repo: &Path, s: &Step) -> Option<String> {
    if let Some(c) = &s.command {
        return Some(c.clone());
    }
    default_command(repo, &s.kind)
}

/// install / test / build by what the project has: pnpm, yarn, npm, cargo, Python (uv, pip), go.
pub fn default_command(repo: &Path, kind: &str) -> Option<String> {
    let has = |f: &str| repo.join(f).exists();
    let pkg_script = |name: &str| -> bool {
        std::fs::read_to_string(repo.join("package.json")).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).is_some_and(|v| v["scripts"][name].is_string())
    };
    if has("package.json") {
        let pm = if has("pnpm-lock.yaml") {
            "pnpm"
        } else if has("yarn.lock") {
            "yarn"
        } else if has("bun.lockb") || has("bun.lock") {
            "bun"
        } else {
            "npm"
        };
        return match kind {
            "install" => Some(match pm {
                "npm" if has("package-lock.json") => "npm ci".into(),
                "pnpm" => "pnpm install --frozen-lockfile".into(),
                "yarn" => "yarn install --frozen-lockfile".into(),
                other => format!("{other} install"),
            }),
            "test" if pkg_script("test") => Some(if pm == "bun" { "bun run test".into() } else { format!("{pm} test") }),
            "build" if pkg_script("build") => Some(format!("{pm} run build")),
            _ => None,
        };
    }
    if has("Cargo.toml") {
        return Some(match kind {
            "install" => "cargo fetch",
            "test" => "cargo test",
            _ => "cargo build --release",
        }
        .into());
    }
    if has("go.mod") {
        return Some(match kind {
            "install" => "go mod download",
            "test" => "go test ./...",
            _ => "go build ./...",
        }
        .into());
    }
    if has("pyproject.toml") || has("requirements.txt") {
        let uv = has("uv.lock");
        return match kind {
            "install" if uv => Some("uv sync".into()),
            "install" if has("requirements.txt") => Some("pip install -r requirements.txt".into()),
            "install" => Some("pip install -e .".into()),
            "test" if uv => Some("uv run pytest".into()),
            "test" => Some("python -m pytest".into()),
            "build" if has("pyproject.toml") => Some(if uv { "uv build" } else { "python -m build" }.into()),
            _ => None,
        };
    }
    None
}
