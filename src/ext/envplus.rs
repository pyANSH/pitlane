//! envplus: env beyond milestone 1 (v2 env.ts, envvault.ts, migrations 0023/0024) and `forge import-v2`.
//!
//! - Environments per project (dev, staging, prod, plus ones you add), standalone, combined (builds on another:
//!   env_bases) or a one-time copy. MCP: `add_environment` only.
//! - Layers: a group's shared env (`group:<id>`), the project's (`project:<id>`), a service's own
//!   (`service:<service id>`); the engine's env_for reads all three.
//! - History: versions per layer and environment (names, names changed, reason; values sealed in env_snapshots),
//!   diff by names, restore. A watch every 5 minutes records changes made elsewhere as "changed outside".
//! - Copy values between environments, export a layer to a .env file, delete .env files after import: UI only.
//! - Profiles (`profiles`): an environment's safety, hooks and per-service overrides. MCP `environment_profile`.

pub(crate) mod connmap;
pub(crate) mod dotenv;
pub(crate) mod family;
pub(crate) mod files;
mod importv2;
pub(crate) mod layers;
pub(crate) mod profiles;
pub(crate) mod resmap;

use super::Routed;
use crate::engine::Engine;
use crate::mcp::{arg, req, s, tool};
use layers::Layer;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tiny_http::Method;

pub use layers::SCHEMA;
#[allow(unused_imports)]
pub use layers::{chain, env_choices, env_name, find_env, layered_values};

fn bad(m: impl Into<String>) -> (u16, String) {
    (400, m.into())
}
fn nf(m: impl Into<String>) -> (u16, String) {
    (404, m.into())
}

/// A field from the query string first, then the body.
fn field<'a>(q: &'a BTreeMap<String, String>, b: &'a Value, k: &str) -> Option<&'a str> {
    q.get(k).map(String::as_str).filter(|x| !x.is_empty()).or_else(|| arg(b, k))
}

fn env_of(q: &BTreeMap<String, String>, b: &Value) -> Result<String, (u16, String)> {
    let env = field(q, b, "env").unwrap_or("dev");
    if layers::valid_slug(env) { Ok(env.to_string()) } else { Err(bad(format!("`{env}` is not an environment slug"))) }
}

fn num(s: &str) -> Result<i64, (u16, String)> {
    s.parse().map_err(|_| bad(format!("`{s}` is not a version number")))
}

fn layer_routes(e: &Engine, m: &Method, rest: &[&str], l: &Layer, q: &BTreeMap<String, String>, b: &Value) -> Routed {
    use Method::*;
    let env = match env_of(q, b) {
        Ok(x) => x,
        Err(x) => return Some(Err(x)),
    };
    let r = match (m, rest) {
        (Get, ["versions"]) => Ok(layers::list_versions(e, l, &env)),
        (Post, ["versions"]) => layers::save_now(e, l, &env, field(q, b, "note").unwrap_or("")).map(|n| json!({"n": n})).map_err(bad),
        (Get, ["versions", n, "diff"]) => {
            let against = match q.get("against").map(String::as_str).filter(|x| !x.is_empty() && *x != "now") {
                Some(a) => match num(a) {
                    Ok(a) => Some(a),
                    Err(x) => return Some(Err(x)),
                },
                None => None,
            };
            num(n).and_then(|n| layers::version_diff(e, l, &env, n, against).map_err(nf))
        }
        (Post, ["versions", n, "restore"]) => num(n).and_then(|n| layers::restore(e, l, &env, n).map_err(bad)),
        (Post, ["export"]) => {
            let Some(path) = field(q, b, "path") else { return Some(Err(bad("give the file's full path"))) };
            let inherited = b.get("inherited").and_then(|v| v.as_bool()).unwrap_or(true);
            let overwrite = b.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false);
            layers::export(e, l, &env, path, inherited, overwrite).map_err(bad)
        }
        _ => return None,
    };
    Some(r)
}

/// `POST /api/projects/:id/environments {name, slug?, mode?, from?, safety?}`: a new environment, and how Forge treats
/// it when `safety` is given (the window's "New environment" sends `local` or `shared`, so a QA or demo environment
/// isn't guarded like production). Only the person makes one less protected than its name's default: that is
/// checked before anything is added.
fn add_with_safety(e: &Engine, p: &crate::store::Project, name: &str, b: &Value) -> layers::R<Value> {
    let safety = arg(b, "safety").filter(|s| !s.is_empty());
    let window = crate::api::is_window_request();
    if let Some(s) = safety {
        let want = profiles::Safety::parse(s).ok_or_else(|| format!("safety `{s}`: local, shared or production"))?;
        let slug = arg(b, "slug").map(String::from).unwrap_or_else(|| layers::slug_of_name(name.trim()));
        if !window && want < profiles::default_safety(&slug) {
            return Err(format!("{slug} would be {}: only the person can make an environment less protected, in the Forge window", want.as_str()));
        }
    }
    let mut r = layers::add_environment(e, p, name, arg(b, "slug"), arg(b, "mode"), arg(b, "from").or(arg(b, "copyFrom")))?;
    if let (Some(s), Some(slug)) = (safety, r["slug"].as_str().map(String::from)) {
        profiles::set(e, p, &slug, &json!({"safety": s}), window)?;
        r["safety"] = json!(s);
    }
    Ok(r)
}

fn strings(b: &Value, k: &str) -> Option<Vec<String>> {
    b.get(k).and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    use Method::*;
    match seg {
        ["api", "projects", _, "environments"] | ["api", "projects", _, "environments", _] | ["api", "projects", _, "environments", _, "profile"] => {}
        ["api", "projects", _, "environments", _, "map"] | ["api", "projects", _, "environments", _, "map", "apply"] => {}
        ["api", "projects", _, "connections"] => {}
        ["api", "projects", _, "env", "layers" | "copy" | "files" | "versions" | "export", ..] => {}
        ["api", "groups", _, "env", ..] => {}
        ["api", "env-files", ..] => return files_routes(e, m, &seg[2..], q, b),
        _ => return None,
    }
    // groups ----------------------------------------------------------------------------------------------------------
    if let ["api", "groups", gid, "env", rest @ ..] = seg {
        let Some(g) = e.store.groups().into_iter().find(|g| g.id == *gid) else { return Some(Err(nf(format!("no group `{gid}`")))) };
        let l = Layer::Group(g.id.clone());
        let env = match env_of(q, b) {
            Ok(x) => x,
            Err(x) => return Some(Err(x)),
        };
        return match (m, rest) {
            (Get, []) => {
                let members: Vec<String> = e.group_projects(&g.id).into_iter().map(|p| p.id).collect();
                let mut envs: Vec<String> = e.vault.envs(&l.owner());
                for p in family::members(e, &g) {
                    for x in layers::env_slugs(e, &p) {
                        if !envs.contains(&x) {
                            envs.push(x);
                        }
                    }
                }
                let names = e.vault.names(&l.owner(), &env).unwrap_or_default();
                Some(Ok(json!({"group": {"id": g.id, "name": g.name, "parent": g.parent}, "env": env, "envs": envs, "projects": members, "names": names})))
            }
            (Put, [name]) => Some(layers::set_value(e, &l, &env, name, b.get("value").and_then(|v| v.as_str()).unwrap_or("")).map_err(bad)),
            (Delete, [name]) if *name != "versions" => Some(layers::remove_value(e, &l, &env, name).map_err(bad)),
            _ => layer_routes(e, m, rest, &l, q, b),
        };
    }
    let pid = seg[2];
    let p = match e.project(pid) {
        Ok(p) => p,
        Err(x) => return Some(Err(nf(x))),
    };
    let r = match (m, &seg[3..]) {
        // environments ------------------------------------------------------------------------------------------------
        (Get, ["environments"]) => Ok(layers::environments(e, &p)),
        (Post, ["environments"]) => match arg(b, "name") {
            None => Err(bad("`name` is required")),
            Some(name) => add_with_safety(e, &p, name, b).map_err(bad),
        },
        (Put, ["environments", slug]) if b.get("name").is_some() => layers::rename_environment(e, &p, slug, b["name"].as_str().unwrap_or("")).map_err(bad),
        (Put, ["environments", slug]) => layers::set_base(e, &p, slug, b.get("base").and_then(|v| v.as_str())).map_err(bad),
        (Delete, ["environments", slug]) => layers::delete_environment(e, &p, slug).map_err(bad),
        // `?check=1`: also what would stop a start there now (`blockers`, `notes`) and the progress record, as the
        // `environment_profile` tool's check. A worktree instance's names (values that still point at main) are in
        // this live answer only for the window (`Engine::readiness`); everyone else gets the count-free sentence.
        (Get, ["environments", slug, "profile"]) => match find_env(e, &p, slug) {
            Some(env) => {
                let mut v = profiles::view(e, &p, &env);
                if q.get("check").is_some_and(|x| x == "1" || x == "true") {
                    let (b, notes) = e.readiness(&p, &env);
                    v["blockers"] = json!(b);
                    v["notes"] = json!(notes);
                    v["progress"] = e.progress(&p.id);
                }
                Ok(v)
            }
            None => Err(nf(format!("{} has no {slug} environment", p.name))),
        },
        // What each env name stands for and where its value comes from there (names only); the person's picks and
        // the one-click set up.
        (Get, ["environments", slug, "map"]) => match find_env(e, &p, slug) {
            Some(env) => Ok(resmap::plan(e, &p, &env, &BTreeMap::new()).to_json()),
            None => Err(nf(format!("{} has no {slug} environment", p.name))),
        },
        // What the code connects to, as an agent labelled it (report_connections).
        (Get, ["connections"]) => Ok(connmap::view(e, &p)),
        (Put, ["environments", slug, "map"]) => match find_env(e, &p, slug) {
            Some(env) => resmap::save(e, &p, &env, b.get("choices"), b.get("kinds")).map(|x| x.to_json()).map_err(bad),
            None => Err(nf(format!("{} has no {slug} environment", p.name))),
        },
        (Post, ["environments", slug, "map", "apply"]) => match find_env(e, &p, slug) {
            Some(env) => resmap::apply(e, &p, &env, &resmap::choices_of(b.get("choices"))).map_err(bad),
            None => Err(nf(format!("{} has no {slug} environment", p.name))),
        },
        (Put, ["environments", slug, "profile"]) => match find_env(e, &p, slug) {
            Some(env) => profiles::set(e, &p, &env, b, crate::api::is_window_request()).map_err(bad),
            None => Err(nf(format!("{} has no {slug} environment", p.name))),
        },

        // layers: names and lengths, set and remove through the history ---------------------------------------------
        (Get, ["env", "layers"]) => env_of(q, b).map(|env| layers::layers_view(e, &p, &env)),
        (Put, ["env", "layers", name]) | (Delete, ["env", "layers", name]) => (|| {
            let env = env_of(q, b)?;
            let l = Layer::parse(e, &p, field(q, b, "layer")).map_err(bad)?;
            if *m == Put {
                layers::set_value(e, &l, &env, name, b.get("value").and_then(|v| v.as_str()).unwrap_or("")).map_err(bad)
            } else {
                layers::remove_value(e, &l, &env, name).map_err(bad)
            }
        })(),

        // copy between environments (preview shows names and new / differs / same only) --------------------------
        (Post, ["env", "copy", rest @ ..]) if rest.is_empty() || rest == ["preview"] => (|| {
            let (from, to) = (arg(b, "from").unwrap_or(""), arg(b, "to").unwrap_or(""));
            if !layers::valid_slug(from) || !layers::valid_slug(to) || from == to {
                return Err(bad("pick two different environments"));
            }
            let l = Layer::parse(e, &p, arg(b, "layer")).map_err(bad)?;
            let mut ls = vec![l.clone()];
            if b.get("allLayers").and_then(|v| v.as_bool()) == Some(true) && matches!(l, Layer::Project(_)) {
                ls = layers::project_layers(e, &p).into_iter().filter(|x| !matches!(x, Layer::Group(_))).collect();
            }
            let rows = layers::copy_plan(e, &ls, from, to).map_err(bad)?;
            if rest.is_empty() {
                let keys = strings(b, "keys");
                let confirm = b.get("confirm").and_then(|v| v.as_bool()) == Some(true);
                layers::copy_apply(e, rows, from, to, b.get("overwrite").and_then(|v| v.as_bool()).unwrap_or(false), keys.as_deref(), confirm).map_err(bad)
            } else {
                let mut v = layers::copy_preview(&rows);
                // The window asks first when values would go to a less protected environment (send `confirm: true`).
                v["needsConfirm"] = json!(layers::copy_downward(e, &rows, from, to));
                Ok(v)
            }
        })(),

        // env files: in the folder and in the vault ------------------------------------------------------------------
        (Get, ["env", "files"]) => Ok(files::files_view(e, &p)),
        (Post, ["env", "files", "move", "preview"]) => Ok(files::move_plan(e, &p, &files::reqs_from(e, &p, b.get("files").unwrap_or(&Value::Null)))),
        (Post, ["env", "files", "move"]) => {
            let reqs = files::reqs_from(e, &p, b.get("files").unwrap_or(&Value::Null));
            if reqs.is_empty() {
                Err(bad("no env files to move"))
            } else {
                Ok(files::move_files(e, &p, &reqs, &move_opts(b, "you")))
            }
        }
        (Get, ["env", "files", "versions"]) => match field(q, b, "file") {
            None => Err(bad("`file` is required")),
            Some(f) => files::versions(e, &p, f),
        },
        (Post, ["env", "files", "restore", rest @ ..]) if rest.is_empty() || rest == ["preview"] => (|| {
            let f = arg(b, "file").ok_or_else(|| bad("`file` is required"))?;
            let n = b.get("n").and_then(|v| v.as_i64());
            let merged = arg(b, "mode") == Some("merged");
            let add_new = b.get("addNew").and_then(|v| v.as_bool()).unwrap_or(false);
            if rest == ["preview"] {
                return files::restore_plan(e, &p, f, n, merged, add_new);
            }
            let existing = match arg(b, "existing") {
                Some("replace") => files::Existing::Replace,
                Some("side") => files::Existing::SideBySide,
                _ => files::Existing::Refuse,
            };
            files::restore(e, &p, f, n, merged, add_new, existing, arg(b, "expectFp"))
        })(),
        (Post, ["env", "files", "remove-from-folder"]) => match arg(b, "file") {
            None => Err(bad("`file` is required")),
            Some(f) => files::remove_from_folder(e, &p, f),
        },
        (Post, ["env", "files", "forget"]) => match arg(b, "file") {
            None => Err(bad("`file` is required")),
            Some(f) => files::forget(e, &p, f, b.get("sure").and_then(|v| v.as_bool()).unwrap_or(false)),
        },
        (Post, ["env", "files", "gitignore"]) => match arg(b, "file") {
            None => Err(bad("`file` is required")),
            Some(f) => files::safe_path(std::path::Path::new(&p.path), f)
                .and_then(|_| if files::is_env_name(f.rsplit('/').next().unwrap_or(f)) || f.contains(".forge-restored") { Ok(()) } else { Err(format!("{f} isn't an env file")) })
                .and_then(|_| files::ensure_ignored(std::path::Path::new(&p.path), f))
                .map(|added| {
                    e.bump();
                    json!({"added": added.is_some()})
                })
                .map_err(bad),
        },
        (Post, ["env", "files", "asks", "dismiss"]) => match arg(b, "file") {
            None => Err(bad("`file` is required")),
            Some(f) => {
                files::dismiss_ask(e, &p.id, f);
                Ok(json!({"ok": true}))
            }
        },

        // versions and export of one layer -------------------------------------------------------------------------
        (_, ["env", rest @ ..]) if matches!(rest.first(), Some(&"versions") | Some(&"export")) => {
            let l = match Layer::parse(e, &p, field(q, b, "layer")) {
                Ok(l) => l,
                Err(x) => return Some(Err(bad(x))),
            };
            return layer_routes(e, m, rest, &l, q, b);
        }
        _ => return None,
    };
    Some(r)
}

fn move_opts(b: &Value, source: &'static str) -> files::MoveOpts {
    files::MoveOpts {
        conflicts: if arg(b, "conflicts") == Some("file") { files::Conflicts::UseFile } else { files::Conflicts::KeepForge },
        gitignore: b.get("gitignore").and_then(|v| v.as_bool()).unwrap_or(true),
        source,
    }
}

/// `/api/env-files/...`: across projects, Undo, files of removed projects.
fn files_routes(e: &Engine, m: &Method, rest: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    use Method::*;
    let r = match (m, rest) {
        (Get, []) => Ok(files::all_projects(e, q.get("state").map(String::as_str).unwrap_or("all"))),
        (Post, ["move"]) => {
            let opt = move_opts(b, "you");
            let mut ops = vec![];
            let mut out = vec![];
            for x in b.get("projects").and_then(|v| v.as_array()).into_iter().flatten() {
                let Some(p) = x["id"].as_str().and_then(|id| e.store.project(id)) else { continue };
                let reqs = files::reqs_from(e, &p, &x["files"]);
                if reqs.is_empty() {
                    continue;
                }
                let r = files::move_files(e, &p, &reqs, &opt);
                if let Some(op) = r["op"].as_str() {
                    ops.push(op.to_string());
                }
                out.push(json!({"id": p.id, "name": p.name, "files": r["files"]}));
            }
            Ok(json!({"op": if ops.is_empty() { Value::Null } else { json!(ops.join(",")) }, "projects": out}))
        }
        (Post, ["undo", op]) => files::undo_move(e, op),
        (Get, ["orphans"]) => Ok(json!({"orphans": files::orphans(e)})),
        (Post, ["orphans", id, what @ ("put-back" | "forget")]) => match id.parse::<i64>() {
            Ok(id) => files::orphan_action(e, id, *what == "put-back"),
            Err(_) => Err(bad("not an id")),
        },
        _ => return None,
    };
    Some(r)
}

pub fn tools() -> Vec<Value> {
    vec![
        tool(
            "move_env_files",
            "Move a project's env files into Forge's vault: Forge keeps an exact copy of each file (comments and all), puts its values into the project's settings (the right service and environment, so the app keeps running) and takes the file out of the folder. Names Forge already has keep Forge's value. Undo is in the Forge window. Give `files` (paths from env_files) or `all: true`. You get names only, never values. Putting a file back is the person's call: ask with request_env_restore.",
            json!({"projectId": s("Forge project id"), "files": {"type": "array", "items": {"type": "string"}, "description": "paths like .env or apps/api/.env.local"}, "all": {"type": "boolean", "description": "every env file still in the folder"}}),
            &["projectId"],
        ),
        tool(
            "request_env_restore",
            "Ask the person to put an env file Forge keeps back into the project folder (Forge never writes it back on an agent's word: a file on disk is readable by anything). Returns where they'll see the ask; carry on without it.",
            json!({"projectId": s("Forge project id"), "file": s("the file's path, like apps/api/.env"), "why": s("one line shown to the person")}),
            &["projectId", "file"],
        ),
        tool(
        "add_environment",
        "Add an environment to a project (staging, qa, demo...). mode `combined` (default when `from` is given): it builds on `from` and gets its values at run, with its own set on top, so only the differences need setting. mode `standalone`: it starts empty and has only its own values. mode `copy`: a one-time copy of `from`'s values that then lives on its own. Pick what fits; ask the user when it isn't clear. Values are never shown; set them with set_env_from_user.",
        json!({
            "projectId": s("Forge project id"),
            "name": s("environment name, like QA or Staging EU"),
            "slug": s("lowercase slug (letters, digits, -); made from the name when left out"),
            "mode": {"type": "string", "enum": ["combined", "standalone", "copy"], "description": "how it relates to `from`"},
            "from": s("the environment it builds on or copies (dev, staging...)"),
        }),
        &["projectId", "name"],
        ),
        tool(
            "environment_map",
            MAP_DESC,
            json!({
                "projectId": s("Forge project id"),
                "environment": s("environment name or slug (local, dev, sandbox...)"),
                "action": {"type": "string", "enum": ["read", "set", "apply"], "description": "read (default), set (save picks), apply (do it)"},
                "choices": {"type": "object", "description": "need id (or one of its names) -> container | link:<projectId>/<service> | copy:<env> | ask | leave | keep"},
                "kinds": {"type": "object", "description": format!("set: need id -> {}", resmap::KINDS)},
            }),
            &["projectId", "environment"],
        ),
        tool(
            "report_connections",
            REPORT_DESC,
            json!({
                "projectId": s("Forge project id"),
                "summary": s("one or two lines about what the project talks to"),
                "connections": {"type": "array", "description": "the whole list (replaces the last report)", "items": {"type": "object", "properties": {
                    "id": s("lowercase slug, unique in the list: main-db, search, payments-api"),
                    "label": s("what it is for, in a few words: Main database, Product search"),
                    "kind": {"type": "string", "description": format!("one of: {}", resmap::KINDS)},
                    "names": {"type": "array", "description": "env var names that configure it (none when hard-coded)", "items": {"type": "object", "properties": {"name": s("env var name"), "part": s("url, host, address, port, user, password, database, bucket, region, key id, secret, token, profile or other")}, "required": ["name"]}},
                    "services": {"type": "array", "items": {"type": "string"}, "description": "the project's services that use it"},
                    "usedIn": {"type": "array", "items": {"type": "string"}, "description": "up to 12 path:line where the code uses it"},
                    "hardcoded": {"type": "array", "items": {"type": "string"}, "description": "up to 12 path:line where an address is hard-coded (no values)"},
                    "note": s("one line"),
                }, "required": ["id", "label", "kind"]}},
            }),
            &["projectId", "connections"],
        ),
        tool(
            "environment_profile",
            "Read or change what an environment of a project owns besides its values. Give only projectId and environment to read. safety: local (hooks run, its own databases), shared (a database others use: hooks never run) or production (only the person starts it, in the Forge window); you can raise it, never lower it. Hooks and service changes can be changed here only for local environments. hooks: the whole list, run in order before the services start, local environments only, e.g. [{name: \"migrate\", service: \"api\", command: \"npm run migrate\", timeoutSeconds: 600}]. services: per-service changes in this environment, {name: {enabled: false}} or {name: {command, port}}; null removes one. check: true also says what would stop a start there now, and how a start or switch in progress is going. Names only, never values.",
            json!({
                "projectId": s("Forge project id"),
                "environment": s("environment name or slug (local, dev, sandbox...)"),
                "safety": {"type": "string", "enum": ["local", "shared", "production"], "description": "how careful Forge is there"},
                "hooks": {"type": "array", "items": {"type": "object", "properties": {"name": {"type": "string"}, "service": {"type": "string"}, "command": {"type": "string"}, "timeoutSeconds": {"type": "number"}}, "required": ["name", "service", "command"]}, "description": "the whole list (replaces the old one); [] removes them"},
                "services": {"type": "object", "description": "service name -> {enabled, command, port} (null: back to normal)"},
                "check": {"type": "boolean", "description": "also list what would stop a start there now (asks Docker)"},
            }),
            &["projectId", "environment"],
        ),
    ]
}

/// `environment_map`'s description (one place: the tool list and the docs read it).
const MAP_DESC: &str = "What each env name of a project stands for, and where its value comes from in one environment, without values. Kinds: postgres/mysql/mongo (a URL, or split parts like DB_HOST, DB_PORT, DB_USER, DB_PASSWORD, DB_NAME grouped as one need), redis, search (OpenSearch/Elasticsearch), s3, kafka, rabbitmq, nats, mail, meilisearch, clickhouse, sqlite, memcached, aws (credentials), service (another app over HTTP/gRPC), api (an outside API), secret (an API key), config (a plain setting) or other; each with confidence and the evidence in words (the name, Forge's connections, AWS tunnels, dependency files, example env files, and the connections an agent labelled with report_connections: label, usedIn, hardcoded). Per need: status (ready, partly, missing), where the value is now, and sources: container (Forge's own one on this computer, local environments only; split names are made from its URL), link:<projectId>/<service> (another Forge service on this computer, local environments only), copy:<env> (the same value another environment has), ask (the person types it in the Forge window), leave, keep. action read (default): the plan. action set: save picks for this environment (choices: {need id or name: source}) and what a need really is (kinds: {need id: kind}); the person can then set it up in one click in the Forge window. action apply: do it (choices for this run may be given). You may apply in a local environment; a shared or production environment, or any copy between environments, asks the person in the Forge window.";

/// `report_connections`'s description.
const REPORT_DESC: &str = "Label everything a project's code connects to, after reading the code (code_search, code_outline, then the files): databases (SQLite files too), caches, search, queues and streams, object storage, mail, analytics stores, other services of this system over HTTP/gRPC, and outside APIs. One entry each: id (slug), label, kind, the env var names that configure it with the part each holds, the services that use it, usedIn and hardcoded as path:line. Send the whole list once; it replaces the last one. Never put a value anywhere (no passwords, keys, tokens or URLs with credentials): such a report is refused. environment_map then shows each connection with its label and offers sources per environment.";

/// The setters `environment_profile` takes (any of them makes it a change, not a read).
pub const PROFILE_SETTERS: &[&str] = &["safety", "hooks", "services"];

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    match name {
        "environment_profile" => Some((|| {
            let p = e.project(req(a, "projectId")?)?;
            let said = req(a, "environment")?;
            let env = find_env(e, &p, said).ok_or_else(|| format!("{} has no environment called {said}", p.name))?;
            let mut v = if PROFILE_SETTERS.iter().any(|k| a.get(*k).is_some()) { profiles::set(e, &p, &env, a, false)? } else { profiles::view(e, &p, &env) };
            if a.get("check").and_then(|x| x.as_bool()) == Some(true) {
                let (b, notes) = e.readiness(&p, &env);
                v["blockers"] = json!(b);
                v["notes"] = json!(notes);
                v["progress"] = e.progress(&p.id);
            }
            Ok(v)
        })()),
        "report_connections" => Some(connmap::report(e, a)),
        "environment_map" => Some((|| {
            let p = e.project(req(a, "projectId")?)?;
            let said = req(a, "environment")?;
            let env = find_env(e, &p, said).ok_or_else(|| format!("{} has no environment called {said}", p.name))?;
            match arg(a, "action").unwrap_or("read") {
                "read" => Ok(resmap::plan(e, &p, &env, &resmap::choices_of(a.get("choices"))).to_json()),
                "set" => resmap::save(e, &p, &env, a.get("choices"), a.get("kinds")).map(|x| x.to_json()),
                "apply" => {
                    if a.get("kinds").is_some_and(|k| k.is_object()) {
                        resmap::save(e, &p, &env, None, a.get("kinds"))?;
                    }
                    resmap::apply(e, &p, &env, &resmap::choices_of(a.get("choices")))
                }
                x => Err(format!("action `{x}`: read, set or apply")),
            }
        })()),
        "add_environment" => Some((|| {
            let p = e.project(req(a, "projectId")?)?;
            layers::add_environment(e, &p, req(a, "name")?, arg(a, "slug"), arg(a, "mode"), arg(a, "from"))
        })()),
        "move_env_files" => Some((|| {
            let p = e.project(req(a, "projectId")?)?;
            let list = match (a.get("files").and_then(|v| v.as_array()), a.get("all").and_then(|v| v.as_bool())) {
                // Paths only: where values go (section, environment) is the person's choice in the window, so
                // `{file, layer, env}` objects from an agent are not taken.
                (Some(f), _) if !f.is_empty() => Value::Array(f.iter().filter(|x| x.is_string()).cloned().collect()),
                (_, Some(true)) => json!("all"),
                _ => return Err("give `files` (paths from env_files) or `all: true`".into()),
            };
            let reqs = files::reqs_from(e, &p, &list);
            if reqs.is_empty() {
                return Ok(json!({"files": [], "note": "No env files left in the folder to move."}));
            }
            let opt = files::MoveOpts { conflicts: files::Conflicts::KeepForge, gitignore: true, source: "claude" };
            let mut r = files::move_files(e, &p, &reqs, &opt);
            // The op id is the person's Undo, not the agent's.
            if let Some(o) = r.as_object_mut() {
                o.remove("op");
                o.insert("note".into(), json!("The person can undo this from the Forge window. Values stay out of your reach; the app gets them when it starts."));
            }
            Ok(r)
        })()),
        "request_env_restore" => Some((|| {
            let p = e.project(req(a, "projectId")?)?;
            files::ask_restore(e, &p, req(a, "file")?, arg(a, "why"))
        })()),
        _ => None,
    }
}

/// The watch: every 5 minutes, layers changed outside these routes get a version ("changed outside").
pub fn background(e: &Engine) {
    let me = e.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(90));
        loop {
            layers::watch_tick(&me);
            std::thread::sleep(Duration::from_secs(300));
        }
    });
}

pub fn cli(cmd: &str, rest: &[&str]) -> Option<i32> {
    match cmd {
        "import-v2" => Some(importv2::cli(rest)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_custom_environment_has_its_own_keys_and_only_production_is_guarded() {
        use crate::authority::{Caller, with_caller};
        let tmp = std::env::temp_dir().join(format!("forge-envplus-c-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("shop");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("package.json"), r#"{"scripts":{"dev":"node x.js"}}"#).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        e.add_project(&proj.to_string_lossy()).unwrap();
        // A project from before: values in the built-in three and no environment of its own.
        for env in ["dev", "staging", "prod"] {
            e.vault.set("project:shop", env, "API_URL", &format!("https://{env}.example")).unwrap();
        }
        let q = BTreeMap::new();
        let call_r = |m: Method, path: &str, b: Value| {
            let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
            route(&e, &m, &seg, &q, &b).unwrap()
        };
        let slugs = |e: &Engine| layers::env_slugs(e, &e.project("shop").unwrap());
        assert_eq!(slugs(&e), ["dev", "staging", "prod"]);
        // An agent can't add one less protected than its name's default, and nothing is added when refused.
        let r = call_r(Method::Post, "/api/projects/shop/environments", json!({"name": "QA", "safety": "local"}));
        assert!(r.unwrap_err().1.contains("only the person"));
        assert!(!slugs(&e).contains(&"qa".to_string()));
        // The window's "New environment": local, so it starts like dev does.
        let r = with_caller(Caller::Window, || call_r(Method::Post, "/api/projects/shop/environments", json!({"name": "QA", "safety": "local"}))).unwrap();
        assert_eq!((r["slug"].as_str(), r["safety"].as_str()), (Some("qa"), Some("local")));
        with_caller(Caller::Window, || call_r(Method::Post, "/api/projects/shop/environments", json!({"name": "Demo", "safety": "shared"}))).unwrap();
        assert_eq!(slugs(&e), ["dev", "staging", "prod", "demo", "qa"], "the built-in three stay, with their values");
        assert_eq!(e.vault.names("project:shop", "prod").unwrap().len(), 1);
        let p = e.project("shop").unwrap();
        assert_eq!(profiles::safety(&e, "shop", "qa"), profiles::Safety::Local);
        assert_eq!(profiles::safety(&e, "shop", "demo"), profiles::Safety::Shared);
        assert_eq!(profiles::safety(&e, "shop", "prod"), profiles::Safety::Production);
        let agent = crate::engine::StartOpts::default();
        assert!(e.production_guard(&p, "qa", agent).is_ok() && e.production_guard(&p, "demo", agent).is_ok());
        assert!(e.production_guard(&p, "prod", agent).is_err(), "production stays the person's");
        // Its own keys, apart from the others'.
        e.vault.set("project:shop", "qa", "API_URL", "https://qa.example").unwrap();
        assert_eq!(e.vault.values("project:shop", "qa").unwrap().get("API_URL").map(String::as_str), Some("https://qa.example"));
        assert_eq!(e.vault.values("project:shop", "dev").unwrap().get("API_URL").map(String::as_str), Some("https://dev.example"));
        // Picked by name where environments are picked (switch_environment, start).
        let v = crate::mcp::call(&e, "switch_environment", &json!({"projectId": "shop", "environment": "QA", "select": true})).unwrap();
        assert_eq!(v["selected"], true, "{v}");
        assert_eq!(e.project("shop").unwrap().run_env, "qa");
        // Renamed: the slug and its values stay.
        with_caller(Caller::Window, || call_r(Method::Put, "/api/projects/shop/environments/qa", json!({"name": "Acceptance"}))).unwrap();
        assert_eq!(layers::find_env(&e, &e.project("shop").unwrap(), "acceptance").as_deref(), Some("qa"));
        // Deleted: never dev, never the one it runs in; then its values go with it.
        assert!(call_r(Method::Delete, "/api/projects/shop/environments/dev", json!({})).is_err());
        assert!(call_r(Method::Delete, "/api/projects/shop/environments/qa", json!({})).is_err(), "it runs in qa");
        crate::mcp::call(&e, "switch_environment", &json!({"projectId": "shop", "environment": "dev", "select": true})).unwrap();
        with_caller(Caller::Window, || call_r(Method::Delete, "/api/projects/shop/environments/qa", json!({}))).unwrap();
        assert!(!slugs(&e).contains(&"qa".to_string()));
        assert!(e.vault.values("project:shop", "qa").unwrap().is_empty());
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn routes_and_tool() {
        let tmp = std::env::temp_dir().join(format!("forge-envplus-r-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("site");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("package.json"), r#"{"scripts":{"dev":"node x.js"}}"#).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        e.add_project(&proj.to_string_lossy()).unwrap();
        let q = BTreeMap::new();
        let call_r = |m: Method, path: &str, b: Value| {
            let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
            route(&e, &m, &seg, &q, &b)
        };
        assert!(call_r(Method::Get, "/api/projects/site/stuff", json!({})).is_none());
        assert!(call_r(Method::Get, "/api/state", json!({})).is_none());
        // MCP: names only come back.
        let r = call(&e, "add_environment", &json!({"projectId": "site", "name": "QA", "from": "dev"})).unwrap().unwrap();
        assert_eq!(r["mode"], "combined");
        let r = call_r(Method::Get, "/api/projects/site/environments", json!({})).unwrap().unwrap();
        let qa = r["environments"].as_array().unwrap().iter().find(|x| x["slug"] == "qa").unwrap().clone();
        assert_eq!(qa["base"], "dev");
        // A rename goes through the same route as "builds on" and leaves that alone.
        let r = call_r(Method::Put, "/api/projects/site/environments/qa", json!({"name": "Acceptance"})).unwrap().unwrap();
        assert_eq!(r["name"], "Acceptance");
        let v = call_r(Method::Get, "/api/projects/site/environments", json!({})).unwrap().unwrap();
        let qa = v["environments"].as_array().unwrap().iter().find(|x| x["slug"] == "qa").unwrap().clone();
        assert_eq!((qa["name"].as_str(), qa["base"].as_str()), (Some("Acceptance"), Some("dev")));
        assert!(call_r(Method::Put, "/api/projects/site/environments/qa", json!({"name": ""})).unwrap().is_err(), "no name, no clearing the base");
        call_r(Method::Put, "/api/projects/site/env/layers/TOKEN", json!({"env": "dev", "value": "tok-123456", "layer": "service:app"})).unwrap().unwrap();
        let v = call_r(Method::Get, "/api/projects/site/env/layers", json!({"env": "qa"})).unwrap().unwrap();
        assert!(!v.to_string().contains("tok-123456"));
        assert_eq!(v["effective"]["app"], json!(["TOKEN"]), "qa inherits dev's");
        let v = call_r(Method::Get, "/api/projects/site/env/versions", json!({"env": "dev", "layer": "service:app"})).unwrap().unwrap();
        assert_eq!(v["versions"][0]["reason"], "TOKEN set");
        let d = call_r(Method::Get, "/api/projects/site/env/versions/1/diff", json!({"env": "dev", "layer": "service:app"})).unwrap().unwrap();
        assert_eq!(d["added"], json!([]));
        let p = call_r(Method::Post, "/api/projects/site/env/copy/preview", json!({"from": "dev", "to": "qa", "allLayers": true})).unwrap().unwrap();
        assert_eq!(p["rows"][0]["key"], "service:app/TOKEN");
        assert!(!p.to_string().contains("tok-123456"));
        assert!(call_r(Method::Post, "/api/projects/site/env/copy", json!({"from": "dev", "to": "dev"})).unwrap().is_err());
        // Groups.
        e.create_group("Team", &["site".to_string()]).unwrap();
        call_r(Method::Put, "/api/groups/team/env/SHARED", json!({"env": "dev", "value": "g1"})).unwrap().unwrap();
        let g = call_r(Method::Get, "/api/groups/team/env", json!({"env": "dev"})).unwrap().unwrap();
        assert_eq!(g["names"][0]["name"], "SHARED");
        assert_eq!(g["projects"], json!(["site"]));
        let v = call_r(Method::Get, "/api/groups/team/env/versions", json!({"env": "dev"})).unwrap().unwrap();
        assert_eq!(v["versions"].as_array().unwrap().len(), 1);
        assert!(call_r(Method::Get, "/api/groups/nope/env", json!({})).unwrap().is_err());
        assert!(tools().iter().any(|t| t["name"] == "add_environment"));
        assert!(cli("nope", &[]).is_none());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
