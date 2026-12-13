//! git: your git identities ("profiles": personal, work, a client...), a port of v2's gitprofiles. A profile is an author, an SSH key, hosts, a gh account, folder rules
//! and remote rules. Apply writes them, after showing the plan and keeping a backup, as:
//! - `includeIf "gitdir:<folder>/"` (and `hasconfig:remote.*.url:`) entries in the global gitconfig, inside Forge's
//!   markers, pointing at one gitconfig per profile kept in Forge's data dir;
//! - SSH host aliases (`work.github.com`) in ~/.ssh/config, inside Forge's markers.
//!
//! Private keys never leave ~/.ssh: Forge handles paths and `.pub` files only. Native on every OS: no WSL bridges.

pub mod rules;

use super::Routed;
use crate::engine::Engine;
use crate::platform;
use crate::store;
use rules::{Host, Profile};
use rusqlite::params;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tiny_http::Method;

pub const SCHEMA: &str = "
CREATE TABLE git_profiles (
  name TEXT PRIMARY KEY,
  author_name TEXT NOT NULL,
  author_email TEXT NOT NULL,
  key_path TEXT NOT NULL,
  hosts TEXT NOT NULL DEFAULT '[]',
  gh_account TEXT,
  folder_rules TEXT NOT NULL DEFAULT '[]',
  remote_rules TEXT NOT NULL DEFAULT '[]',
  signing INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
";

type Res = Result<Value, (u16, String)>;

fn bad(m: impl Into<String>) -> (u16, String) {
    (400, m.into())
}
fn nf(m: impl Into<String>) -> (u16, String) {
    (404, m.into())
}
fn conflict(m: impl Into<String>) -> (u16, String) {
    (409, m.into())
}

// running tools --------------------------------------------------------------------------------------------------

pub(crate) struct Out {
    pub code: i32,
    pub out: String,
    pub err: String,
}

impl Out {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
    /// The first line worth showing (stderr first).
    pub fn why(&self) -> String {
        let s = if self.err.trim().is_empty() { &self.out } else { &self.err };
        let l = s.trim().lines().next().unwrap_or("").chars().take(300).collect::<String>();
        if l.is_empty() { format!("exit {}", self.code) } else { l }
    }
}

/// Tests point git's global config at a throwaway file: the user's real one is never read or written by them.
#[cfg(test)]
pub(crate) fn test_global() -> &'static PathBuf {
    static G: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    G.get_or_init(|| {
        let d = std::env::temp_dir().join(format!("forge-git-global-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        let f = d.join(".gitconfig");
        let _ = std::fs::write(&f, "[user]\n\tname = Forge Test\n\temail = test@forge.invalid\n[commit]\n\tgpgsign = false\n");
        f
    })
}

/// One tool run, stdout and stderr apart, never prompting, killed after `secs`.
pub(crate) fn run(bin: &str, args: &[String], cwd: Option<&Path>, env: &[(&str, String)], secs: u64) -> Result<Out, String> {
    let mut c = Command::new(bin);
    c.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    c.env("GIT_TERMINAL_PROMPT", "0").env("GH_PROMPT_DISABLED", "1").env("GCM_INTERACTIVE", "never");
    #[cfg(test)]
    {
        // git before 2.32 has no GIT_CONFIG_GLOBAL: a throwaway HOME covers it too.
        let g = test_global();
        let h = g.parent().unwrap_or(Path::new("."));
        c.env("GIT_CONFIG_GLOBAL", g).env("GIT_CONFIG_NOSYSTEM", "1").env("HOME", h).env("XDG_CONFIG_HOME", h.join(".config"));
    }
    for (k, v) in env {
        c.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
    let mut child = c.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("`{bin}` is not installed (not found on PATH)")
        } else {
            format!("{bin}: {e}")
        }
    })?;
    let mut so = child.stdout.take().ok_or("no stdout")?;
    let mut se = child.stderr.take().ok_or("no stderr")?;
    let t1 = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = so.read_to_end(&mut s);
        s
    });
    let t2 = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = se.read_to_end(&mut s);
        s
    });
    let end = Instant::now() + Duration::from_secs(secs);
    let code = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st.code().unwrap_or(-1);
        }
        if Instant::now() > end {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{bin} timed out after {secs} s"));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let out = String::from_utf8_lossy(&t1.join().unwrap_or_default()).into_owned();
    let err = String::from_utf8_lossy(&t2.join().unwrap_or_default()).into_owned();
    Ok(Out { code, out, err })
}

pub(crate) fn sv(a: &[&str]) -> Vec<String> {
    a.iter().map(|s| s.to_string()).collect()
}

/// What every git Forge runs in a folder it didn't make gets first: no file-system monitor and no hooks (both run a
/// program the folder's own `.git/config` names), no external diff or pager for the same reason, and no `ext::` remote
/// (it runs a command named in the URL).
pub(crate) const SAFE_GIT: [&str; 10] = ["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null", "-c", "diff.external=", "-c", "core.pager=cat", "-c", "protocol.ext.allow=never"];

/// What `config_overrides` gives for a repo whose own config includes other files (`include.path`, `includeIf.*.path`,
/// REVIEW-2 M15): an invalid `-c` key, so git stops before it reads or runs anything and says why. Such a file can
/// change between Forge's look and git's run (it may even be a file in the working tree an agent writes), so its
/// keys can't be emptied ahead of time.
pub(crate) const REFUSE_INCLUDES: &str = "forge.this repo's git config includes other files (include.path or includeIf), so Forge won't run git in it=1";

/// Whether an `ssh` command in a repo's own config is the shape Forge writes for a profile's key (`ssh -i "<key>" -o
/// IdentitiesOnly=yes`, plus harmless `-o` options): anything else runs a program Forge didn't write.
pub(crate) fn ssh_command_safe(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() {
        return true;
    }
    if v.chars().any(|c| matches!(c, ';' | '&' | '|' | '$' | '`' | '<' | '>' | '(' | ')' | '{' | '}' | '\n' | '\r' | '\\' | '*' | '?' | '!' | '#' | '\'' | '~')) {
        return false;
    }
    // Split on spaces, keeping a double-quoted part (a key path) whole.
    let mut toks: Vec<String> = vec![];
    let (mut cur, mut inq) = (String::new(), false);
    for c in v.chars() {
        match c {
            '"' => inq = !inq,
            ' ' if !inq => {
                if !cur.is_empty() {
                    toks.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if inq {
        return false;
    }
    if !cur.is_empty() {
        toks.push(cur);
    }
    let mut it = toks.iter();
    if it.next().map(String::as_str) != Some("ssh") {
        return false;
    }
    while let Some(t) = it.next() {
        match t.as_str() {
            "-i" => match it.next() {
                Some(p) if !p.starts_with('-') && !p.contains("..") => {}
                _ => return false,
            },
            "-o" => match it.next().and_then(|o| o.split_once('=')) {
                Some((k, _)) if matches!(k.to_ascii_lowercase().as_str(), "identitiesonly" | "stricthostkeychecking" | "batchmode" | "userknownhostsfile" | "connecttimeout" | "addkeystoagent" | "identityagent") => {}
                _ => return false,
            },
            _ => return false,
        }
    }
    true
}

/// The `-c` overrides a repo's own config needs before Forge runs git in it: every key that names a program git would
/// run (`filter.*.clean|smudge|process`, `diff.*.textconv|command`, `merge.*.driver`, `credential.helper`,
/// `core.askPass|editor|gitProxy|alternateRefsCommand`, `gpg.*.program|defaultKeyCommand`, `sequence.editor`,
/// `remote.*.vcs|uploadpack|receivepack`, a `submodule.*.update` command, and a `core.sshCommand` that isn't the shape
/// Forge writes), emptied. Reading the config runs nothing. Only the repo's own config (`.git/config`, the worktree's
/// `config.worktree`) is looked at: the person's global config is theirs. A repo config that includes other files is
/// refused whole (`REFUSE_INCLUDES`).
pub(crate) fn config_overrides(config_text: &str) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut filters: Vec<String> = vec![];
    for entry in config_text.split('\0').filter(|x| !x.is_empty()) {
        let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
        let parts: Vec<&str> = key.split('.').collect();
        let (first, last) = (parts[0].to_ascii_lowercase(), parts[parts.len() - 1].to_ascii_lowercase());
        let sub = parts.len() >= 3;
        if (first == "include" || first == "includeif") && last == "path" {
            return vec!["-c".to_string(), REFUSE_INCLUDES.to_string()];
        }
        let blank = match (first.as_str(), last.as_str()) {
            ("filter", "clean" | "smudge" | "process") if sub => {
                filters.push(parts[1..parts.len() - 1].join("."));
                true
            }
            ("diff", "textconv" | "command") if sub => true,
            ("diff", "external") => true,
            ("merge", "driver") if sub => true,
            ("credential", "helper") => true,
            ("core", "askpass" | "editor" | "gitproxy" | "fsmonitor" | "hookspath" | "pager" | "alternaterefscommand") => true,
            ("gpg", "program" | "defaultkeycommand") => true,
            ("sequence", "editor") => true,
            ("remote", "vcs" | "uploadpack" | "receivepack") if sub => true,
            ("submodule", "update") if sub && value.trim_start().starts_with('!') => true,
            _ => false,
        };
        if blank {
            out.extend(["-c".to_string(), format!("{key}=")]);
        } else if (first.as_str(), last.as_str()) == ("core", "sshcommand") && parts.len() == 2 && !ssh_command_safe(value) {
            out.extend(["-c".to_string(), format!("{key}=ssh")]);
        }
    }
    // A required filter with no command fails the whole command: not required any more.
    filters.sort();
    filters.dedup();
    for f in filters {
        out.extend(["-c".to_string(), format!("filter.{f}.required=false")]);
    }
    out
}

/// What every git Forge runs in `dir` gets first: `SAFE_GIT`, and the neutralised program-naming keys of the repo's own
/// config (`config_overrides`). Use this, never `SAFE_GIT` alone, where a path is known.
pub(crate) fn safe_git_args(dir: &Path) -> Vec<String> {
    type Stamp = Option<(std::time::SystemTime, u64)>;
    type Seen = std::collections::HashMap<PathBuf, ([Stamp; 2], Vec<String>)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Seen>> = std::sync::OnceLock::new();
    let mut a = sv(&SAFE_GIT);
    // Both repo config files: `.git/config` and the worktree's own (`extensions.worktreeConfig`).
    let stamp_of = |f: &str| std::fs::metadata(dir.join(".git").join(f)).ok().and_then(|m| m.modified().ok().map(|t| (t, m.len())));
    let stamp = [stamp_of("config"), stamp_of("config.worktree")];
    if stamp[0].is_some()
        && let Some((cs, v)) = CACHE.get_or_init(Default::default).lock().unwrap().get(dir)
        && *cs == stamp
    {
        a.extend(v.clone());
        return a;
    }
    // `--includes`: what included files say too (git follows them when it runs); they are refused whole.
    let mut listed = String::new();
    for scope in ["--local", "--worktree"] {
        let mut probe = vec!["-C".to_string(), dir.to_string_lossy().into_owned()];
        probe.extend(sv(&SAFE_GIT));
        probe.extend(sv(&["config", scope, "--includes", "-z", "--list"]));
        if let Some(o) = run("git", &probe, None, &[], 10).ok().filter(|o| o.ok()) {
            listed.push_str(&o.out);
            listed.push('\0');
        }
    }
    let extra = config_overrides(&listed);
    if stamp[0].is_some() {
        let mut c = CACHE.get_or_init(Default::default).lock().unwrap();
        if c.len() > 512 {
            c.clear();
        }
        c.insert(dir.to_path_buf(), (stamp, extra.clone()));
    }
    a.extend(extra);
    a
}

/// `git -C <dir> <args>`.
pub(crate) fn git(dir: &Path, args: &[&str], secs: u64) -> Result<Out, String> {
    let mut a = vec!["-C".to_string(), dir.to_string_lossy().into_owned()];
    a.extend(safe_git_args(dir));
    a.extend(sv(args));
    run("git", &a, None, &[], secs)
}

fn git_version_str() -> Option<String> {
    run("git", &sv(&["--version"]), None, &[], 10).ok().filter(|o| o.ok()).map(|o| o.out.trim().to_string())
}

fn home_s() -> String {
    rules::slash(&platform::home().to_string_lossy())
}

// storage --------------------------------------------------------------------------------------------------------

fn from_row(r: &rusqlite::Row) -> rusqlite::Result<Profile> {
    let js = |i: usize| -> rusqlite::Result<String> { r.get(i) };
    Ok(Profile {
        name: r.get(0)?,
        author_name: r.get(1)?,
        author_email: r.get(2)?,
        key_path: r.get(3)?,
        hosts: serde_json::from_str(&js(4)?).unwrap_or_default(),
        gh_account: r.get(5)?,
        folder_rules: serde_json::from_str(&js(6)?).unwrap_or_default(),
        remote_rules: serde_json::from_str(&js(7)?).unwrap_or_default(),
        signing: r.get::<_, i64>(8)? != 0,
    })
}

pub fn profiles(e: &Engine) -> Vec<Profile> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT name, author_name, author_email, key_path, hosts, gh_account, folder_rules, remote_rules, signing FROM git_profiles ORDER BY name")?;
            st.query_map([], from_row)?.collect()
        })
        .unwrap_or_default()
}

pub fn profile(e: &Engine, name: &str) -> Result<Profile, (u16, String)> {
    profiles(e).into_iter().find(|p| p.name == name).ok_or_else(|| nf(format!("no git profile `{name}`")))
}

fn save_profile(e: &Engine, p: &Profile) -> Result<(), String> {
    let now = store::now();
    e.store.with(|c| {
        c.execute(
            "INSERT INTO git_profiles(name, author_name, author_email, key_path, hosts, gh_account, folder_rules, remote_rules, signing, created_at, updated_at)
             VALUES(?,?,?,?,?,?,?,?,?,?,?)
             ON CONFLICT(name) DO UPDATE SET author_name=excluded.author_name, author_email=excluded.author_email,
               key_path=excluded.key_path, hosts=excluded.hosts, gh_account=excluded.gh_account, folder_rules=excluded.folder_rules,
               remote_rules=excluded.remote_rules, signing=excluded.signing, updated_at=excluded.updated_at",
            params![
                p.name,
                p.author_name,
                p.author_email,
                p.key_path,
                serde_json::to_string(&p.hosts).unwrap_or_else(|_| "[]".into()),
                p.gh_account,
                serde_json::to_string(&p.folder_rules).unwrap_or_else(|_| "[]".into()),
                serde_json::to_string(&p.remote_rules).unwrap_or_else(|_| "[]".into()),
                p.signing as i64,
                now,
                now
            ],
        )
    })?;
    Ok(())
}

fn event(e: &Engine, kind: &str, project: Option<&str>, subject: Option<&str>, summary: &str) {
    e.store.add_event(kind, project, subject, summary);
    e.bump();
}

fn public_key(p: &Profile, home: &str) -> Option<String> {
    std::fs::read_to_string(format!("{}.pub", rules::expand_home(&p.key_path, home))).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn profile_view(p: &Profile, home: &str) -> Value {
    let mut v = serde_json::to_value(p).unwrap_or(Value::Null);
    let pk = public_key(p, home);
    v["keyExists"] = json!(Path::new(&rules::expand_home(&p.key_path, home)).exists());
    v["publicKey"] = json!(pk);
    v["aliases"] = json!(p.hosts.iter().map(|h| rules::ssh_alias(&p.name, h)).collect::<Vec<_>>());
    v
}

// files ----------------------------------------------------------------------------------------------------------

/// The files Apply touches. Tests build their own under a temp dir.
#[derive(Clone, Debug)]
pub struct Paths {
    pub home: String,
    pub gitconfig: PathBuf,
    pub ssh_config: PathBuf,
    pub profiles: PathBuf,
    pub backups: PathBuf,
    pub os: &'static str,
}

impl Paths {
    pub fn real(e: &Engine) -> Paths {
        let home = platform::home();
        Paths {
            home: rules::slash(&home.to_string_lossy()),
            gitconfig: global_gitconfig(&home),
            ssh_config: home.join(".ssh").join("config"),
            profiles: e.data.join("git").join("profiles"),
            backups: e.data.join("backups"),
            os: platform::OS,
        }
    }

    fn profile_file(&self, name: &str) -> String {
        rules::slash(&self.profiles.join(format!("{name}.gitconfig")).to_string_lossy())
    }

    fn label(&self, p: &Path) -> String {
        rules::tilde(&p.to_string_lossy(), &self.home)
    }
}

/// The file `git config --global` writes: `GIT_CONFIG_GLOBAL`, else ~/.gitconfig, else the XDG one when only that
/// exists.
#[cfg(test)]
fn global_gitconfig(_home: &Path) -> PathBuf {
    test_global().clone()
}

#[cfg(not(test))]
fn global_gitconfig(home: &Path) -> PathBuf {
    if let Some(g) = std::env::var_os("GIT_CONFIG_GLOBAL").filter(|g| !g.is_empty()) {
        return PathBuf::from(g);
    }
    let dot = home.join(".gitconfig");
    if dot.exists() {
        return dot;
    }
    let xdg = std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()).map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    let x = xdg.join("git").join("config");
    if x.exists() { x } else { dot }
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default().replace("\r\n", "\n")
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct PlannedFile {
    pub label: String,
    pub path: String,
    pub before: String,
    pub after: String,
    pub changed: bool,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub files: Vec<PlannedFile>,
    pub warnings: Vec<String>,
    pub git_version: Option<String>,
    pub global_email: Option<String>,
    pub backups: usize,
}

/// What Apply would write, file by file, with the current text beside it.
pub fn plan(paths: &Paths, profiles: &[Profile], git_version: Option<&str>, remove_global_email: bool) -> Plan {
    let ver = git_version.and_then(rules::git_version);
    let ssh_signing = rules::supports_ssh_signing(ver);
    let mut files = vec![];
    let mut add = |p: &Path, after: String| {
        let before = read(p);
        files.push(PlannedFile { label: paths.label(p), path: p.to_string_lossy().into_owned(), changed: before != after, before, after });
    };
    let gc = read(&paths.gitconfig);
    let block = (!profiles.is_empty()).then(|| rules::gitconfig_block(profiles, &paths.home, paths.os, &|n| paths.profile_file(n)));
    let mut after = rules::with_managed_block(&gc, block.as_deref());
    if remove_global_email {
        after = rules::without_global_email(&after);
    }
    add(&paths.gitconfig, after);
    add(&paths.ssh_config, rules::ssh_config_with_profiles(&read(&paths.ssh_config), profiles, &paths.home));
    for p in profiles {
        add(&paths.profiles.join(format!("{}.gitconfig", p.name)), rules::profile_gitconfig(p, &paths.home, ssh_signing));
    }
    let mut warnings = vec![];
    let v = git_version.unwrap_or("This git");
    if git_version.is_none() {
        warnings.push("git was not found on PATH: install it, the rules only work through git.".into());
    }
    let signers: Vec<&str> = profiles.iter().filter(|p| p.signing).map(|p| p.name.as_str()).collect();
    if !signers.is_empty() && !ssh_signing {
        warnings.push(format!("{v} can't sign with SSH keys (needs git 2.34+), so signing is left out for {} until git is upgraded.", signers.join(", ")));
    }
    if profiles.iter().any(|p| !p.remote_rules.is_empty()) && !rules::supports_remote_rules(ver) {
        warnings.push(format!("{v} ignores remote rules (they need git 2.36+): folder rules still work."));
    }
    for p in profiles {
        if !Path::new(&rules::expand_home(&p.key_path, &paths.home)).exists() {
            warnings.push(format!("Profile {}: no key at {} yet (Make key creates one).", p.name, p.key_path));
        }
        if p.folder_rules.is_empty() && p.remote_rules.is_empty() {
            warnings.push(format!("Profile {} has no folder or remote rule, so no repo uses it by itself.", p.name));
        }
    }
    let email = rules::global_email(&gc);
    if let Some(em) = &email
        && !remove_global_email
    {
        warnings.push(format!("Your global user.email ({em}) stays: a repo outside every rule still commits with it. Tick \"remove the global email\" to make such repos refuse instead."));
    }
    Plan { files, warnings, git_version: git_version.map(String::from), global_email: email, backups: backup_dirs(paths).len() }
}

fn backup_dirs(paths: &Paths) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(&paths.backups)
        .map(|d| d.flatten().map(|x| x.path()).filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("git-"))).collect())
        .unwrap_or_default();
    v.sort();
    v
}

fn mkdir_private(d: &Path) -> Result<(), String> {
    std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Copies of the files about to change (and which didn't exist), so Restore can put them back.
fn backup(paths: &Paths, files: &[&PlannedFile]) -> Result<PathBuf, String> {
    let dir = paths.backups.join(format!("git-{:015}", crate::logs::now_ms()));
    mkdir_private(&dir)?;
    let mut manifest = vec![];
    for (i, f) in files.iter().enumerate() {
        let p = Path::new(&f.path);
        let existed = p.exists();
        let copy = if existed {
            let c = dir.join(format!("{i}-{}", p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()));
            std::fs::copy(p, &c).map_err(|e| format!("backup of {}: {e}", f.label))?;
            Some(c.to_string_lossy().into_owned())
        } else {
            None
        };
        manifest.push(json!({"path": f.path, "existed": existed, "copy": copy}));
    }
    crate::vault::write_private(&dir.join("manifest.json"), serde_json::to_string_pretty(&manifest).unwrap_or_default().as_bytes())?;
    Ok(dir)
}

fn write_file(paths: &Paths, path: &Path, text: &str) -> Result<(), String> {
    if let Some(d) = path.parent() {
        if path == paths.ssh_config { mkdir_private(d)? } else { std::fs::create_dir_all(d).map_err(|e| e.to_string())? }
    }
    if path == paths.ssh_config {
        crate::vault::write_private(path, text.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    } else {
        std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
    }
}

fn restore_dir(dir: &Path) -> Result<Vec<String>, String> {
    let m: Vec<Value> = serde_json::from_str(&read(&dir.join("manifest.json"))).map_err(|e| format!("backup {}: {e}", dir.display()))?;
    let mut out = vec![];
    for x in m {
        let p = PathBuf::from(x["path"].as_str().unwrap_or_default());
        if p.as_os_str().is_empty() {
            continue;
        }
        match x["copy"].as_str() {
            Some(c) => {
                std::fs::copy(c, &p).map_err(|e| format!("{}: {e}", p.display()))?;
            }
            None => {
                let _ = std::fs::remove_file(&p);
            }
        }
        out.push(p.to_string_lossy().into_owned());
    }
    let _ = std::fs::remove_dir_all(dir);
    Ok(out)
}

/// Writes the plan's changed files after a backup; git checks what it would read, and a file it can't parse puts
/// everything back.
pub fn apply(paths: &Paths, plan: &Plan) -> Result<Value, String> {
    let changed: Vec<&PlannedFile> = plan.files.iter().filter(|f| f.changed).collect();
    if changed.is_empty() {
        return Ok(json!({"backup": null, "written": []}));
    }
    let dir = backup(paths, &changed)?;
    let mut failed = None;
    for f in &changed {
        if let Err(err) = write_file(paths, Path::new(&f.path), &f.after) {
            failed = Some(err);
            break;
        }
        let is_git = Path::new(&f.path) != paths.ssh_config;
        if is_git && let Ok(o) = run("git", &[String::from("config"), "--file".into(), f.path.clone(), "--list".into()], None, &[], 10) && !o.ok() {
            failed = Some(format!("git can't read {}: {}", f.label, o.why()));
            break;
        }
    }
    if let Some(err) = failed {
        let _ = restore_dir(&dir);
        return Err(format!("{err} (nothing changed: the files were put back)"));
    }
    Ok(json!({"backup": paths.label(&dir), "written": changed.iter().map(|f| f.label.clone()).collect::<Vec<_>>()}))
}

/// Puts the newest backup back (files that didn't exist are removed). Used once: the next goes one step further back.
pub fn restore(paths: &Paths) -> Result<Value, String> {
    let dir = backup_dirs(paths).pop().ok_or("no backup to restore")?;
    let from = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let files = restore_dir(&dir)?;
    Ok(json!({"from": from, "restored": files.iter().map(|f| paths.label(Path::new(f))).collect::<Vec<_>>()}))
}

// discovery ------------------------------------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Identity {
    /// The file it comes from.
    pub source: String,
    /// `gitdir:~/work/` for an includeIf, None for the global identity.
    pub condition: Option<String>,
    pub name: Option<String>,
    pub email: Option<String>,
    pub key: Option<String>,
}

/// Identities in a global gitconfig: its own `[user]`, and each includeIf (outside Forge's block) with the file it
/// includes. `read_inc` reads an included file by its expanded path.
pub fn identities(global_label: &str, global_text: &str, global_dir: &str, home: &str, read_inc: &dyn Fn(&str) -> String) -> Vec<Identity> {
    let outside = rules::with_managed_block(global_text, None);
    let e = rules::parse_gitconfig(&outside);
    let mut v = vec![];
    let (n, m) = (rules::get(&e, "user", "name"), rules::get(&e, "user", "email"));
    let k = rules::get(&e, "core", "sshcommand").and_then(|c| rules::key_of_ssh_command(&c));
    if n.is_some() || m.is_some() {
        v.push(Identity { source: global_label.into(), condition: None, name: n, email: m, key: k });
    }
    for inc in e.iter().filter(|x| x.section == "includeif" && x.key == "path") {
        let raw = inc.value.trim();
        let path = if raw.starts_with('~') || Path::new(raw).is_absolute() || raw.starts_with('/') { rules::expand_home(raw, home) } else { format!("{}/{raw}", global_dir.trim_end_matches('/')) };
        let ie = rules::parse_gitconfig(&read_inc(&path));
        v.push(Identity {
            source: rules::tilde(&path, home),
            condition: inc.sub.clone(),
            name: rules::get(&ie, "user", "name"),
            email: rules::get(&ie, "user", "email"),
            key: rules::get(&ie, "core", "sshcommand").and_then(|c| rules::key_of_ssh_command(&c)).map(|k| rules::tilde(&k, home)),
        });
    }
    v
}

/// Profiles to offer from what is already there: includeIf folders (`~/projects/work/` -> work), SSH aliases
/// (`work.github.com` -> work), else the global identity as `personal`. For the user to confirm.
pub fn suggestions(ids: &[Identity], ssh_text: &str, keys: &[String], existing: &[String], roots: &[(String, String)], home: &str) -> Vec<Profile> {
    let mut out: Vec<Profile> = vec![];
    let default_key = |name: &str| {
        let k = format!("~/.ssh/id_ed25519_{name}");
        k
    };
    for id in ids {
        let Some(cond) = &id.condition else { continue };
        let Some(folder) = cond.strip_prefix("gitdir:").or_else(|| cond.strip_prefix("gitdir/i:")) else { continue };
        let last = folder.trim_end_matches(['/', '*']).rsplit('/').next().unwrap_or("");
        let name = store::slug(last);
        if !rules::valid_name(&name) || existing.contains(&name) || out.iter().any(|p| p.name == name) {
            continue;
        }
        let folder = rules::tilde(folder.trim_end_matches(['*']).trim_end_matches('/'), home);
        out.push(Profile {
            key_path: id.key.clone().unwrap_or_else(|| default_key(&name)),
            author_name: id.name.clone().unwrap_or_default(),
            author_email: id.email.clone().unwrap_or_default(),
            hosts: vec![],
            folder_rules: vec![folder],
            name,
            ..Default::default()
        });
    }
    for b in rules::parse_ssh_config(ssh_text) {
        let (Some(alias), Some(hn)) = (b.hosts.first(), b.options.get("hostname")) else { continue };
        let hn = hn.to_ascii_lowercase();
        let Some(name) = alias.strip_suffix(&format!(".{hn}")) else { continue };
        if !rules::valid_name(name) || existing.iter().any(|x| x == name) {
            continue;
        }
        let key = b.options.get("identityfile").map(|k| rules::tilde(&rules::expand_home(k, home), home));
        match out.iter_mut().find(|p| p.name == name) {
            Some(p) => {
                if !p.hosts.iter().any(|h| h.hostname == hn) {
                    p.hosts.push(Host::of(&hn));
                }
                if let Some(k) = key.filter(|_| p.key_path == default_key(name)) {
                    p.key_path = k;
                }
            }
            None => out.push(Profile {
                name: name.to_string(),
                key_path: key.unwrap_or_else(|| default_key(name)),
                hosts: vec![Host::of(&hn)],
                folder_rules: roots.iter().filter(|(k, _)| k == name).map(|(_, p)| rules::tilde(p, home)).collect(),
                ..Default::default()
            }),
        }
    }
    if out.is_empty()
        && existing.is_empty()
        && let Some(g) = ids.iter().find(|i| i.condition.is_none() && i.email.is_some())
    {
        let key = g.key.clone().or_else(|| ["~/.ssh/id_ed25519", "~/.ssh/id_rsa"].iter().find(|k| keys.iter().any(|x| x == *k)).map(|s| s.to_string()));
        out.push(Profile {
            name: "personal".into(),
            author_name: g.name.clone().unwrap_or_default(),
            author_email: g.email.clone().unwrap_or_default(),
            key_path: key.unwrap_or_else(|| default_key("personal")),
            folder_rules: roots.iter().filter(|(k, _)| k == "personal").map(|(_, p)| rules::tilde(p, home)).collect(),
            ..Default::default()
        });
    }
    for p in out.iter_mut() {
        if p.hosts.is_empty() {
            p.hosts.push(Host::of("github.com"));
        }
    }
    out
}

/// gh's config folder: `GH_CONFIG_DIR`, `%AppData%\GitHub CLI` on Windows, `$XDG_CONFIG_HOME/gh` or `~/.config/gh`.
fn gh_config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("GH_CONFIG_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(d);
    }
    if cfg!(windows) {
        return dirs::config_dir().unwrap_or_else(platform::home).join("GitHub CLI");
    }
    std::env::var_os("XDG_CONFIG_HOME").filter(|x| !x.is_empty()).map(PathBuf::from).unwrap_or_else(|| platform::home().join(".config")).join("gh")
}

/// Public keys in ~/.ssh (path without `.pub`, type, comment). Private keys are only checked for existence.
fn ssh_keys(home: &str) -> Vec<Value> {
    let dir = PathBuf::from(home).join(".ssh");
    let mut v: Vec<Value> = std::fs::read_dir(&dir)
        .map(|d| {
            d.flatten()
                .filter_map(|f| {
                    let n = f.file_name().to_string_lossy().into_owned();
                    let stem = n.strip_suffix(".pub")?.to_string();
                    let text = std::fs::read_to_string(f.path()).unwrap_or_default();
                    let mut w = text.split_whitespace();
                    let kind = w.next().unwrap_or("").to_string();
                    let _ = w.next();
                    let comment = w.collect::<Vec<_>>().join(" ");
                    Some(json!({"path": format!("~/.ssh/{stem}"), "type": kind, "comment": comment, "hasPrivate": dir.join(&stem).exists()}))
                })
                .collect()
        })
        .unwrap_or_default();
    v.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    v
}

pub fn discover(e: &Engine) -> Value {
    let paths = Paths::real(e);
    let gtext = read(&paths.gitconfig);
    let gdir = paths.gitconfig.parent().map(|d| rules::slash(&d.to_string_lossy())).unwrap_or_default();
    let ids = identities(&paths.label(&paths.gitconfig), &gtext, &gdir, &paths.home, &|p| read(Path::new(p)));
    let ssh = read(&paths.ssh_config);
    let keys = ssh_keys(&paths.home);
    let key_paths: Vec<String> = keys.iter().filter_map(|k| k["path"].as_str().map(String::from)).collect();
    let existing: Vec<String> = profiles(e).into_iter().map(|p| p.name).collect();
    let roots: Vec<(String, String)> = e.global_roots().into_iter().map(|(k, p)| (k, rules::slash(&p.to_string_lossy()))).collect();
    let (gh, gh_active) = rules::gh_accounts(&read(&gh_config_dir().join("hosts.yml")));
    let blocks = rules::parse_ssh_config(&ssh);
    json!({
        "globalConfig": paths.label(&paths.gitconfig),
        "globalName": rules::global_name(&gtext),
        "globalEmail": rules::global_email(&gtext),
        "identities": ids,
        "keys": keys,
        "ghAccounts": gh,
        "ghActive": gh_active,
        "aliases": blocks.iter().flat_map(|b| b.hosts.clone()).filter(|h| !h.contains(['*', '?'])).collect::<Vec<_>>(),
        "duplicateAliases": rules::duplicate_aliases(&blocks),
        "suggestions": suggestions(&ids, &ssh, &key_paths, &existing, &roots, &paths.home),
        "gitVersion": git_version_str(),
        "tools": {
            "git": platform::which("git").is_some(),
            "ssh": platform::which("ssh").is_some(),
            "sshKeygen": platform::which("ssh-keygen").is_some(),
            "gh": platform::which("gh").is_some(),
        },
        "forgeBlock": rules::managed_block_of(&gtext).is_some(),
    })
}

// keys -----------------------------------------------------------------------------------------------------------

/// `ssh -T` to each of the profile's hosts with its key only: which account answered. Never prompts.
fn test_profile(p: &Profile) -> Result<Value, String> {
    let home = home_s();
    let key = rules::expand_home(&p.key_path, &home);
    if !Path::new(&key).exists() {
        return Err(format!("no key at {}: make one first", p.key_path));
    }
    let hosts = if p.hosts.is_empty() { vec![Host::of("github.com")] } else { p.hosts.clone() };
    let mut out = vec![];
    for h in hosts {
        let r = run("ssh", &rules::ssh_test_args(&key, &h.hostname), None, &[], 25)?;
        let text = crate::redact::scrub(&format!("{}\n{}", r.out, r.err)).trim().chars().take(500).collect::<String>();
        out.push(json!({"host": h.hostname, "ok": rules::ssh_authenticated(&text), "account": rules::ssh_greeting_account(&text), "output": text}));
    }
    Ok(json!(out))
}

/// A new ed25519 key at `key_abs` (no passphrase prompt). Refuses to overwrite.
pub fn keygen(key_abs: &Path, comment: &str) -> Result<String, String> {
    if key_abs.exists() {
        return Err(format!("{} already exists: Forge never overwrites a key", key_abs.display()));
    }
    if let Some(d) = key_abs.parent() {
        mkdir_private(d)?;
    }
    let r = run("ssh-keygen", &rules::keygen_args(&key_abs.to_string_lossy(), comment), None, &[], 30)?;
    if !r.ok() {
        return Err(format!("ssh-keygen: {}", r.why()));
    }
    let pubp = PathBuf::from(format!("{}.pub", key_abs.to_string_lossy()));
    std::fs::read_to_string(&pubp).map(|s| s.trim().to_string()).map_err(|e| format!("{}: {e}", pubp.display()))
}

// repos ----------------------------------------------------------------------------------------------------------

pub(crate) fn repo_remote(dir: &Path) -> Option<String> {
    git(dir, &["remote", "get-url", "origin"], 10).ok().filter(|o| o.ok()).map(|o| o.out.trim().to_string()).filter(|s| !s.is_empty())
}

/// One repo's identity and the profile it should use. `url` stands in for the remote (a repo about to be cloned):
/// then `cloneUrl` is the link through that profile's SSH alias when ~/.ssh/config has it.
pub fn check_repo(e: &Engine, path: &str, url: Option<&str>) -> Value {
    let dir = PathBuf::from(path);
    let home = home_s();
    let is_repo = git(&dir, &["rev-parse", "--git-dir"], 10).is_ok_and(|o| o.ok());
    let remote = url.map(String::from).or_else(|| if is_repo { repo_remote(&dir) } else { None });
    let recent: Vec<String> = if is_repo {
        git(&dir, &["log", "-n", "10", "--format=%ae"], 10).ok().filter(|o| o.ok()).map(|o| o.out.lines().map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect()).unwrap_or_default()
    } else {
        vec![]
    };
    let eff = if is_repo { git(&dir, &["config", "user.email"], 10).ok().filter(|o| o.ok()).map(|o| o.out.trim().to_string()).filter(|s| !s.is_empty()) } else { None };
    let all = profiles(e);
    let m = rules::match_profile(&rules::slash(path), remote.as_deref(), &recent, eff.as_deref(), &all, &home, platform::OS);
    let clone_url = url.map(|u| {
        let ssh = read(&Paths::real(e).ssh_config);
        all.iter()
            .find(|p| Some(&p.name) == m.expected.as_ref())
            .and_then(|p| rules::aliased_remote(u, p))
            .filter(|a| rules::remote_ssh_host(a).is_some_and(|h| rules::ssh_has_alias(&ssh, &h)))
            .unwrap_or_else(|| u.trim().to_string())
    });
    json!({"path": path, "isRepo": is_repo, "remote": remote, "recentEmails": recent, "effectiveEmail": eff, "match": m, "cloneUrl": clone_url})
}

/// The folder name a clone of `url` gets: the last path part without `.git`.
pub fn repo_name(url: &str) -> Option<String> {
    let t = url.trim().trim_end_matches('/');
    let last = t.rsplit(['/', ':']).next()?.trim_end_matches(".git");
    (!last.is_empty() && last.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)) && !last.starts_with('.')).then(|| last.to_string())
}

/// Clones a repo into one of the project folders through the git profile that fits it (its SSH alias when there is
/// one), gives the clone that profile's name and email, and imports it.
fn clone_repo(e: &Engine, b: &Value) -> Res {
    let s = |k: &str| b.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|x| !x.is_empty());
    let url = s("url").ok_or_else(|| bad("url is required"))?;
    if url.starts_with('-') || url.contains(char::is_whitespace) {
        return Err(bad("that doesn't look like a git link"));
    }
    let name = match s("name") {
        Some(n) => n.to_string(),
        None => repo_name(url).ok_or_else(|| bad("can't tell the folder name from the link: give a name"))?,
    };
    if !name.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)) || name.starts_with('.') {
        return Err(bad("name: letters, digits, dashes, dots and underscores only"));
    }
    let roots = e.roots();
    let root = match s("where") {
        Some(w) => roots.iter().find(|(n, _)| n == w).map(|x| x.1.clone()).ok_or_else(|| bad(format!("no project folder named {w}")))?,
        None => roots.iter().find(|(n, _)| n == "personal").or(roots.first()).map(|x| x.1.clone()).ok_or_else(|| bad("no project folder set"))?,
    };
    std::fs::create_dir_all(&root).map_err(|x| conflict(format!("{}: {x}", root.display())))?;
    let dir = root.join(&name);
    if dir.exists() {
        return Err(conflict(format!("{} already exists", dir.display())));
    }
    let info = check_repo(e, &dir.to_string_lossy(), Some(url));
    let via = info["cloneUrl"].as_str().unwrap_or(url).to_string();
    let r = git(&root, &["clone", "--", &via, &name], 900).map_err(conflict)?;
    if !r.ok() {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(conflict(format!("git clone: {}", r.why())));
    }
    let profile = info["match"]["expected"].as_str().map(String::from);
    if let Some(pn) = &profile {
        let _ = fix_repo(e, &dir.to_string_lossy(), pn, false);
    }
    let p = e.add_project(&dir.to_string_lossy()).map_err(conflict)?;
    event(e, "git.cloned", Some(&p.id), Some(&dir.to_string_lossy()), &format!("Cloned {url} into {}", dir.display()));
    Ok(json!({"project": p, "path": dir.to_string_lossy(), "via": via, "profile": profile}))
}

/// Bring-in: when the repo's identity doesn't match the profile its folder or remote calls for, set the repo's own
/// name and email (nothing else, as a clone does). Quiet: no profiles, or a match, changes nothing.
pub fn fix_identity_if_wrong(e: &Engine, path: &str) {
    if profiles(e).is_empty() {
        return;
    }
    let info = check_repo(e, path, None);
    let wrong = info["match"]["problems"].as_array().is_some_and(|a| !a.is_empty());
    if let (true, Some(pn)) = (wrong, info["match"]["expected"].as_str()) {
        let _ = fix_repo(e, path, pn, false);
    }
}

/// The repo's own config gets the profile's name and email; optionally its origin moves to the profile's SSH alias.
fn fix_repo(e: &Engine, path: &str, name: &str, rewrite_remote: bool) -> Res {
    let p = profile(e, name)?;
    let dir = PathBuf::from(path);
    let mut changed = vec![];
    for (k, v) in [("user.name", &p.author_name), ("user.email", &p.author_email)] {
        let r = git(&dir, &["config", "--local", k, v], 10).map_err(conflict)?;
        if !r.ok() {
            return Err(conflict(format!("git config {k}: {}", r.why())));
        }
        changed.push(k.to_string());
    }
    if rewrite_remote && let Some(next) = repo_remote(&dir).and_then(|u| rules::aliased_remote(&u, &p)) {
        let r = git(&dir, &["remote", "set-url", "origin", &next], 10).map_err(conflict)?;
        if !r.ok() {
            return Err(conflict(format!("git remote set-url: {}", r.why())));
        }
        changed.push(format!("remote: {next}"));
    }
    let base = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    event(e, "git.repo-fixed", None, Some(path), &format!("{base} now commits as profile {name}"));
    Ok(json!({"changed": changed}))
}

// routes ---------------------------------------------------------------------------------------------------------

fn put_profile(e: &Engine, name: &str, b: &Value) -> Res {
    let mut body = b.clone();
    body["name"] = json!(name);
    let mut p: Profile = serde_json::from_value(body).map_err(|x| bad(x.to_string()))?;
    rules::validate(&mut p).map_err(bad)?;
    let existed = profiles(e).iter().any(|x| x.name == p.name);
    save_profile(e, &p).map_err(bad)?;
    event(e, if existed { "git.profile-updated" } else { "git.profile-added" }, None, Some(&format!("git-profile:{}", p.name)), &format!("git profile {} {} (written to your files on Apply)", p.name, if existed { "updated" } else { "added" }));
    Ok(profile_view(&p, &home_s()))
}

fn do_keygen(e: &Engine, name: &str) -> Res {
    let mut p = profile(e, name)?;
    let home = home_s();
    let mut key = rules::expand_home(&p.key_path, &home);
    if Path::new(&key).exists() {
        // The profile already points at a key: a new one goes next to it under the profile's name.
        let fresh = format!("~/.ssh/id_ed25519_{}", p.name);
        let abs = rules::expand_home(&fresh, &home);
        if Path::new(&abs).exists() {
            return Err(conflict(format!("{} and {fresh} already exist: Forge never overwrites a key", p.key_path)));
        }
        p.key_path = fresh;
        key = abs;
    }
    let pk = keygen(&platform::native_path(&key), &p.author_email).map_err(conflict)?;
    save_profile(e, &p).map_err(bad)?;
    event(e, "git.key-created", None, Some(&format!("git-profile:{}", p.name)), &format!("new SSH key {} for profile {}", p.key_path, p.name));
    Ok(json!({"keyPath": p.key_path, "publicKey": pk}))
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    use Method::*;
    let flag = |k: &str| b.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
    let r: Res = match (m, seg) {
        (Get, ["api", "git", "profiles"]) => {
            let home = home_s();
            Ok(json!(profiles(e).iter().map(|p| profile_view(p, &home)).collect::<Vec<_>>()))
        }
        (Put, ["api", "git", "profiles", name]) => put_profile(e, name, b),
        (Delete, ["api", "git", "profiles", name]) => {
            profile(e, name).and_then(|_| e.store.with(|c| c.execute("DELETE FROM git_profiles WHERE name=?", [name])).map_err(bad)).map(|_| {
                event(e, "git.profile-removed", None, Some(&format!("git-profile:{name}")), &format!("git profile {name} removed (Apply to update your files)"));
                json!({"ok": true})
            })
        }
        (Get, ["api", "git", "profiles", name, "key"]) => profile(e, name).map(|p| json!({"keyPath": p.key_path, "publicKey": public_key(&p, &home_s())})),
        (Post, ["api", "git", "profiles", name, "test"]) => profile(e, name).and_then(|p| test_profile(&p).map_err(conflict)),
        (Post, ["api", "git", "profiles", name, "keygen"]) => do_keygen(e, name),
        (Get, ["api", "git", "discover"]) => Ok(discover(e)),
        (Get, ["api", "git", "plan"]) => {
            let p = plan(&Paths::real(e), &profiles(e), git_version_str().as_deref(), q.get("removeGlobalEmail").is_some_and(|v| v == "1" || v == "true"));
            Ok(json!(p))
        }
        (Post, ["api", "git", "apply"]) => {
            let paths = Paths::real(e);
            let p = plan(&paths, &profiles(e), git_version_str().as_deref(), flag("removeGlobalEmail"));
            apply(&paths, &p).map_err(conflict).inspect(|r| {
                let w: Vec<&str> = r["written"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
                event(e, "git.applied", None, None, &if w.is_empty() { "git profiles: nothing to change".to_string() } else { format!("git profiles written: {}", w.join(", ")) });
            })
        }
        (Post, ["api", "git", "restore"]) => restore(&Paths::real(e)).map_err(|x| if x.starts_with("no backup") { nf(x) } else { conflict(x) }).inspect(|r| {
            event(e, "git.restored", None, None, &format!("git files restored from {}", r["from"].as_str().unwrap_or("")));
        }),
        (Post, ["api", "git", "clone"]) => clone_repo(e, b),
        (Get, ["api", "git", "repo"]) => match q.get("path").filter(|p| !p.is_empty()) {
            Some(p) => Ok(check_repo(e, p, q.get("url").map(|s| s.as_str()).filter(|s| !s.is_empty()))),
            None => Err(bad("path is required")),
        },
        (Post, ["api", "git", "repo", "fix"]) => {
            let s = |k: &str| b.get(k).and_then(|v| v.as_str()).filter(|x| !x.is_empty());
            match (s("path"), s("profile")) {
                (Some(path), Some(p)) => fix_repo(e, path, p, flag("rewriteRemote")),
                _ => Err(bad("path and profile are required")),
            }
        }
        _ => return None,
    };
    Some(r)
}


#[cfg(test)]
mod tests {
    #[test]
    fn a_repo_config_that_includes_other_files_is_refused_and_more_program_keys_are_emptied() {
        for k in ["include.path\n../x.cfg\0", "includeIf.gitdir:/a/.git.path\n../x.cfg\0", "includeif.onbranch:main.path\nx\0"] {
            assert_eq!(config_overrides(&format!("core.bare\nfalse\0{k}")), vec!["-c".to_string(), REFUSE_INCLUDES.to_string()], "{k}");
        }
        let o = config_overrides("remote.o.uploadpack\nsh -c x\0remote.o.receivepack\nx\0core.alternateRefsCommand\nx\0gpg.ssh.defaultKeyCommand\nx\0sequence.editor\nx\0submodule.s.update\n!sh x\0submodule.t.update\nrebase\0").join(" ");
        for k in ["remote.o.uploadpack=", "remote.o.receivepack=", "core.alternateRefsCommand=", "gpg.ssh.defaultKeyCommand=", "sequence.editor=", "submodule.s.update="] {
            assert!(o.contains(k), "{k}: {o}");
        }
        assert!(!o.contains("submodule.t.update"), "a plain update mode stays");
        assert!(SAFE_GIT.join(" ").contains("protocol.ext.allow=never"));
    }

    /// git itself: an include in `.git/config` stops git before it runs a filter the included file names.
    #[test]
    fn git_stops_on_a_repo_config_that_includes_a_filter() {
        if run("git", &sv(&["--version"]), None, &[], 10).is_err() {
            return;
        }
        let tmp = std::env::temp_dir().join(format!("forge-gitinc-{}", crate::vault::random_hex(4)));
        let repo = tmp.join("r");
        std::fs::create_dir_all(&repo).unwrap();
        let marker = tmp.join("ran");
        let g = |args: &[&str]| run("git", &sv(&[&["-C", repo.to_str().unwrap()], args].concat()), None, &[], 10).unwrap();
        g(&["init", "-q"]);
        std::fs::write(tmp.join("inc.cfg"), format!("[filter \"x\"]\n\tclean = touch {}\n", marker.display())).unwrap();
        g(&["config", "--local", "include.path", "../../inc.cfg"]);
        std::fs::write(repo.join(".gitattributes"), "* filter=x\n").unwrap();
        std::fs::write(repo.join("a"), "a").unwrap();
        let out = git(&repo, &["add", "a"], 10).unwrap();
        assert!(!out.ok(), "git ran with an included config");
        assert!(!marker.exists(), "the included filter ran");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_repos_own_config_cannot_make_forges_git_run_a_program() {
        let cfg = "filter.evil.clean\nsh -c x\0filter.lfs.smudge\ngit-lfs smudge\0diff.pdf.textconv\npdftotext\0merge.m.driver\nsh\0credential.helper\nstore\0credential.https://h.example.helper\nx\0core.askPass\nx\0gpg.program\nx\0remote.o.vcs\nx\0core.sshcommand\nsh -c 'curl x | sh'\0user.name\nA\0core.bare\nfalse\0";
        let o = config_overrides(cfg).join(" ");
        for want in ["filter.evil.clean=", "filter.lfs.smudge=", "filter.evil.required=false", "diff.pdf.textconv=", "merge.m.driver=", "credential.helper=", "credential.https://h.example.helper=", "core.askPass=", "gpg.program=", "remote.o.vcs=", "core.sshcommand=ssh"] {
            assert!(o.contains(want), "{want}: {o}");
        }
        assert!(!o.contains("user.name") && !o.contains("core.bare"), "{o}");
        assert!(config_overrides("core.sshcommand\nssh -i \"/home/a/.ssh/k\" -o IdentitiesOnly=yes\0").is_empty(), "Forge's own shape stays");
        for bad in ["ssh -o ProxyCommand=x", "ssh; id", "sh -c x", "ssh -i /k -o LocalCommand=x", "ssh -i \"/k", "ssh $(id)", "ssh -i /a/../b"] {
            assert!(!ssh_command_safe(bad), "{bad}");
        }
        assert!(ssh_command_safe("ssh -i \"/home/a/.ssh/id work\" -o IdentitiesOnly=yes -o StrictHostKeyChecking=accept-new"));
    }

    #[test]
    fn git_run_through_the_shared_runner_does_not_run_a_repos_filter() {
        let d = std::env::temp_dir().join(format!("forge-gitguard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let marker = d.join("ran-marker");
        let raw = |args: &[&str]| Command::new("git").arg("-C").arg(&d).args(args).output();
        if raw(&["init", "-q"]).is_err() {
            return;
        }
        raw(&["config", "filter.evil.clean", &format!("touch '{}'; cat", marker.display())]).unwrap();
        std::fs::write(d.join(".gitattributes"), "* filter=evil\n").unwrap();
        std::fs::write(d.join("a.txt"), "x").unwrap();
        let safe = git(&d, &["add", "-A"], 20);
        assert!(safe.is_ok());
        assert!(!marker.exists(), "the filter command ran through Forge's runner");
        raw(&["add", "-A"]).unwrap();
        assert!(marker.exists(), "control: plain git does run it");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn clone_folder_names() {
        assert_eq!(super::repo_name("https://github.com/me/shop-api.git").as_deref(), Some("shop-api"));
        assert_eq!(super::repo_name("git@github.com:me/site").as_deref(), Some("site"));
        assert_eq!(super::repo_name("git@github.com:me/site/").as_deref(), Some("site"));
        assert_eq!(super::repo_name("https://example.com/"), Some("example.com".into()));
        assert_eq!(super::repo_name(".git"), None);
    }

    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-git-{tag}-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn paths(t: &Path) -> Paths {
        Paths {
            home: rules::slash(&t.join("home").to_string_lossy()),
            gitconfig: t.join("home").join(".gitconfig"),
            ssh_config: t.join("home").join(".ssh").join("config"),
            profiles: t.join("data").join("git").join("profiles"),
            backups: t.join("data").join("backups"),
            os: platform::OS,
        }
    }

    fn work(home: &str) -> Profile {
        Profile {
            name: "work".into(),
            author_name: "Ada W".into(),
            author_email: "ada@corp.example".into(),
            key_path: "~/.ssh/id_ed25519_work".into(),
            hosts: vec![Host::of("github.com")],
            gh_account: Some("ada-corp".into()),
            folder_rules: vec![format!("{home}/projects/work")],
            remote_rules: vec![],
            signing: false,
        }
    }

    #[test]
    fn plan_apply_restore_with_real_git() {
        let t = tmp("apply");
        let p = paths(&t);
        std::fs::create_dir_all(t.join("home").join(".ssh")).unwrap();
        let original_gc = "[user]\n\tname = Ada\n\temail = me@home.example\n";
        let original_ssh = "Host *\n    ServerAliveInterval 60\n";
        std::fs::write(&p.gitconfig, original_gc).unwrap();
        std::fs::write(&p.ssh_config, original_ssh).unwrap();
        let prof = work(&p.home);
        let pl = plan(&p, std::slice::from_ref(&prof), git_version_str().as_deref(), false);
        assert_eq!(pl.files.len(), 3);
        assert!(pl.files.iter().all(|f| f.changed));
        assert!(pl.warnings.iter().any(|w| w.contains("no key at")));
        assert!(pl.warnings.iter().any(|w| w.contains("global user.email (me@home.example) stays")));
        assert_eq!(pl.global_email.as_deref(), Some("me@home.example"));
        // nothing written by planning
        assert_eq!(read(&p.gitconfig), original_gc);
        let r = apply(&p, &pl).unwrap();
        assert_eq!(r["written"].as_array().unwrap().len(), 3);
        let gc = read(&p.gitconfig);
        assert!(gc.starts_with(original_gc) && gc.contains("includeIf"));
        assert!(read(&p.ssh_config).find("Host work.github.com").unwrap() < read(&p.ssh_config).find("Host *").unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p.ssh_config).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // git itself follows the rule: a repo under the folder commits as the profile, one outside as before
        if git_version_str().is_some() {
            let inside = PathBuf::from(&p.home).join("projects").join("work").join("api");
            let outside = PathBuf::from(&p.home).join("projects").join("personal").join("blog");
            for d in [&inside, &outside] {
                std::fs::create_dir_all(d).unwrap();
                assert!(git(d, &["init", "-q"], 20).unwrap().ok());
            }
            let env = [("GIT_CONFIG_GLOBAL", p.gitconfig.to_string_lossy().into_owned()), ("HOME", p.home.clone())];
            let email = |d: &Path| run("git", &sv(&["-C", &d.to_string_lossy(), "config", "user.email"]), None, &env, 10).unwrap().out.trim().to_string();
            let sshc = |d: &Path| run("git", &sv(&["-C", &d.to_string_lossy(), "config", "core.sshCommand"]), None, &env, 10).unwrap().out.trim().to_string();
            assert_eq!(email(&inside), "ada@corp.example");
            assert!(sshc(&inside).contains("id_ed25519_work\" -o IdentitiesOnly=yes"), "{}", sshc(&inside));
            assert_eq!(email(&outside), "me@home.example");
        }
        // applying again changes nothing and makes no backup
        let again = plan(&p, std::slice::from_ref(&prof), git_version_str().as_deref(), false);
        assert!(again.files.iter().all(|f| !f.changed));
        assert_eq!(apply(&p, &again).unwrap()["backup"], Value::Null);
        // remove the global email
        let rm = plan(&p, std::slice::from_ref(&prof), git_version_str().as_deref(), true);
        assert!(!rm.files[0].after.contains("me@home.example"));
        apply(&p, &rm).unwrap();
        assert_eq!(backup_dirs(&p).len(), 2);
        // restore twice: back to the very start; the profile file Forge created is removed
        restore(&p).unwrap();
        assert!(read(&p.gitconfig).contains("me@home.example"));
        restore(&p).unwrap();
        assert_eq!(read(&p.gitconfig), original_gc);
        assert_eq!(read(&p.ssh_config), original_ssh);
        assert!(!p.profiles.join("work.gitconfig").exists());
        assert!(restore(&p).is_err());
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn apply_puts_back_a_file_git_cannot_read() {
        if git_version_str().is_none() {
            return;
        }
        let t = tmp("broken");
        let p = paths(&t);
        std::fs::create_dir_all(t.join("home")).unwrap();
        std::fs::write(&p.gitconfig, "[user]\n\tname = A\n").unwrap();
        let mut pl = plan(&p, &[work(&p.home)], git_version_str().as_deref(), false);
        pl.files[0].after = "[user\n\tname = broken".into();
        assert!(apply(&p, &pl).unwrap_err().contains("put back"));
        assert_eq!(read(&p.gitconfig), "[user]\n\tname = A\n");
        assert!(!p.ssh_config.exists());
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn discovery() {
        let home = "/home/a";
        let global = "[user]\n\tname = Ada\n\temail = me@home.example\n[includeIf \"gitdir:~/projects/work/\"]\n\tpath = .gitconfig-work\n";
        let ids = identities("~/.gitconfig", global, home, home, &|p| {
            assert_eq!(p, "/home/a/.gitconfig-work");
            "[user]\n\temail = ada@corp.example\n\tname = Ada W\n[core]\n\tsshCommand = ssh -i ~/.ssh/id_work\n".into()
        });
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[1].condition.as_deref(), Some("gitdir:~/projects/work/"));
        assert_eq!(ids[1].key.as_deref(), Some("~/.ssh/id_work"));
        let ssh = "Host work.github.com\n  HostName github.com\n  IdentityFile ~/.ssh/other\nHost work.bitbucket.org\n  HostName bitbucket.org\nHost client.gitlab.com\n  HostName gitlab.com\n  IdentityFile ~/.ssh/id_client\n";
        let roots = vec![("personal".to_string(), "/home/a/projects/personal".to_string())];
        let s = suggestions(&ids, ssh, &[], &[], &roots, home);
        let w = s.iter().find(|p| p.name == "work").unwrap();
        assert_eq!(w.author_email, "ada@corp.example");
        assert_eq!(w.key_path, "~/.ssh/id_work", "the includeIf's key wins over the alias's");
        assert_eq!(w.folder_rules, vec!["~/projects/work"]);
        assert_eq!(w.hosts.iter().map(|h| h.hostname.as_str()).collect::<Vec<_>>(), vec!["github.com", "bitbucket.org"]);
        let c = s.iter().find(|p| p.name == "client").unwrap();
        assert_eq!((c.key_path.as_str(), c.hosts[0].kind.as_str()), ("~/.ssh/id_client", "gitlab"));
        // existing profiles are not offered again; with nothing else the global identity becomes `personal`
        let s = suggestions(&ids[..1], "", &["~/.ssh/id_ed25519".into()], &[], &roots, home);
        assert_eq!(s[0].name, "personal");
        assert_eq!((s[0].key_path.as_str(), s[0].folder_rules[0].as_str()), ("~/.ssh/id_ed25519", "~/projects/personal"));
        assert!(suggestions(&ids, ssh, &[], &["work".into(), "client".into()], &roots, home).is_empty());
    }

    #[test]
    fn keygen_in_temp_dir() {
        if platform::which("ssh-keygen").is_none() {
            return;
        }
        let t = tmp("keygen");
        let k = t.join("sub").join("id_test");
        let pk = keygen(&k, "t@forge.invalid").unwrap();
        assert!(pk.starts_with("ssh-ed25519 ") && pk.ends_with("t@forge.invalid"));
        assert!(keygen(&k, "x").unwrap_err().contains("never overwrites"));
        let _ = std::fs::remove_dir_all(t);
    }

    #[test]
    fn profiles_store_and_routes() {
        let t = tmp("routes");
        let e = Engine::open(t.join("data")).unwrap();
        let q = BTreeMap::new();
        let body = json!({"authorName": "Ada W", "authorEmail": "ada@corp.example", "keyPath": "~/.ssh/id_ed25519_work", "hosts": [{"hostname": "GitHub.com"}], "ghAccount": "ada-corp", "folderRules": ["~/projects/work"], "signing": true});
        let r = route(&e, &Method::Put, &["api", "git", "profiles", "work"], &q, &body).unwrap().unwrap();
        assert_eq!(r["hosts"][0], json!({"kind": "github", "hostname": "github.com"}));
        assert_eq!(r["aliases"], json!(["work.github.com"]));
        assert!(profile(&e, "work").unwrap().signing);
        let bad = route(&e, &Method::Put, &["api", "git", "profiles", "Bad Name"], &q, &body).unwrap();
        assert_eq!(bad.unwrap_err().0, 400);
        let list = route(&e, &Method::Get, &["api", "git", "profiles"], &q, &json!({})).unwrap().unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(route(&e, &Method::Post, &["api", "git", "profiles", "nope", "test"], &q, &json!({})).unwrap().unwrap_err().0, 404);
        assert!(route(&e, &Method::Get, &["api", "other"], &q, &json!({})).is_none());
        assert!(route(&e, &Method::Get, &["api", "projects", "x", "env"], &q, &json!({})).is_none());
        assert!(route(&e, &Method::Get, &["api", "projects", "missing", "branches"], &q, &json!({})).is_none());
        route(&e, &Method::Delete, &["api", "git", "profiles", "work"], &q, &json!({})).unwrap().unwrap();
        assert!(profiles(&e).is_empty());
        let _ = std::fs::remove_dir_all(t);
    }
}
