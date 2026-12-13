//! Package `worktrees` (PLAN-v5 §3, §11 "seeded DB per worktree", "limits per project"): Forge owns every worktree.
//! `worktree_new` / `forge worktree new` makes branch + worktree from the environment's base branch, with its own
//! ports and database tenant (an instance, `instances.rs`) and an owner; worktrees made by plain `git worktree add`,
//! Claude Code, T3 or others are adopted by a background scan. Each shows ahead / behind its base and remote,
//! uncommitted files, last commit, owner, running, stale, its last Check. Merge previews conflicts
//! (`git merge-tree`), checkpoints the base, then merges / squashes / rebases in order, stopping at the first
//! conflict (which can go to an agent); agents need the person's approval. Cleanup removes worktree, instance and
//! merged branch, in bulk for merged or stale ones. Logic: `core.rs`; window: `ui/worktrees.rs`.
//!
//!   GET    /api/worktrees[?project=]           every worktree with status
//!   POST   /api/worktrees {project, name, env?, owner?}   a new one (the person's)
//!   POST   /api/worktrees/scan                 adopt / forget now
//!   POST   /api/worktrees/merge {ids, mode, handConflicts?, cleanup?}
//!   POST   /api/worktrees/cleanup {project?, what: merged|stale}
//!   GET    /api/worktrees/:id/preview          diff stats and conflicts
//!   POST   /api/worktrees/:id/check {qaReview?}
//!   POST   /api/worktrees/:id/handoff {kind: qa-review|conflicts}
//!   DELETE /api/worktrees/:id[?keepBranch=1]

pub mod core;
#[cfg(test)]
mod tests;

use super::{Check, Field, Kind, Migration, Package, PageHook, Routed, UiHooks};
use crate::authority::ToolGate;
use crate::engine::Engine;
use crate::mcp::{arg, b, s, tool};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use tiny_http::Method;

pub struct Worktrees;

const TOOLS: &[&str] = &["worktree_new", "worktrees", "worktree_check", "worktree_merge", "worktree_remove"];

impl Package for Worktrees {
    fn name(&self) -> &'static str {
        "worktrees"
    }
    fn title(&self) -> &'static str {
        "Worktrees"
    }
    fn summary(&self) -> &'static str {
        "Forge-owned worktrees: base branch per environment, ahead/behind, QA, merge and cleanup."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn needs(&self) -> &'static [&'static str] {
        &["git"]
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "base_branches", kind: Kind::Map, default: "{ dev: develop, staging: staging, prod: main }", about: "the branch each environment's worktrees start from" },
            Field { key: "max_worktrees", kind: Kind::Int, default: "20", about: "most worktrees at once (per project)" },
            Field { key: "stale_after_days", kind: Kind::Int, default: "7", about: "a worktree with no commit for this long counts as stale" },
            Field { key: "check_commands", kind: Kind::List, default: "[]", about: "commands Check runs in a worktree (empty: picked from the stack, e.g. npm test, cargo test)" },
            Field { key: "seed_script", kind: Kind::Text, default: "", about: "command that fills a new worktree's own database (runs in the worktree with its database URLs)" },
            Field { key: "seed_from_checkpoint", kind: Kind::Bool, default: "false", about: "seed a new worktree's database from the latest checkpoint's dump instead (checkpoints package)" },
            Field { key: "merge_mode", kind: Kind::OneOf(&["merge", "squash", "rebase"]), default: "merge", about: "how Merge puts a branch into its base" },
            Field { key: "secrets", kind: Kind::Secrets, default: "[]", about: "vault names it uses (names only)" },
        ]
    }
    fn needs_setup(&self) -> bool {
        true
    }
    fn setup_brief(&self) -> &'static str {
        "- [ ] List the repo's long-lived branches (`git branch -r`) and pick the base branch for dev, staging and prod.\n\
         - [ ] Save them with package_config_set {name: \"worktrees\", values: {base_branches: {...}}}.\n\
         - [ ] List existing worktrees (`git worktree list`) and note in the log which ones Forge should adopt.\n\
         - [ ] Finish with package_config_set {done: true}: done means every environment has an existing base branch."
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration { id: "1", sql: core::SCHEMA }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["worktree_items"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        TOOLS
    }
    fn tools(&self) -> Vec<Value> {
        tools()
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        call(e, name, a)
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "worktrees", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, body: &Value) -> Routed {
        route(e, m, seg, q, body)
    }
    fn background(&self, e: &Engine) {
        core::background(e);
    }
    fn cli_verbs(&self) -> &'static [&'static str] {
        &["worktree", "worktrees"]
    }
    fn cli(&self, _cmd: &str, rest: &[&str]) -> Option<i32> {
        Some(cli(rest))
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[PageHook { id: "worktrees", title: "Worktrees" }], project_tab: Some("Worktrees"), settings: None }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["worktrees"]
    }
    fn checks(&self, _e: &Engine, config: &Map<String, Value>) -> Vec<Check> {
        let mut v = vec![];
        match config.get("base_branches").and_then(|x| x.as_object()) {
            Some(m) if !m.is_empty() && m.values().all(|b| b.as_str().is_some_and(|s| !s.trim().is_empty() && !s.contains(char::is_whitespace) && !s.starts_with('-'))) => v.push(Check::ok("base branches")),
            _ => v.push(Check::fail("base branches", "base_branches must name a branch for each environment, e.g. { dev: develop, prod: main }")),
        }
        match config.get("max_worktrees").and_then(|x| x.as_i64()) {
            Some(n) if n >= 1 => v.push(Check::ok("limit")),
            _ => v.push(Check::fail("limit", "max_worktrees must be 1 or more")),
        }
        v
    }
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::worktrees::page(app, ui);
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::worktrees::project_tab(app, ui, p);
    }
}

// MCP ------------------------------------------------------------------------------------------------------------------

pub fn tools() -> Vec<Value> {
    let pid = s("Forge project id of the main project (list_projects shows them)");
    let id = s("worktree id (`worktrees` lists them), e.g. shop:fix-login");
    vec![
        tool(
            "worktree_new",
            "Make a worktree Forge owns: branch `name` from the environment's base branch (base_branches in .forge/worktrees.md), checked out under Forge's folder, with its own ports and database (seeded when configured) and you as owner. Start it with start by the returned instance id. Refused beyond the project's max_worktrees.",
            json!({"projectId": pid.clone(), "name": s("the new branch's name, e.g. agent/fix-login"), "env": s("dev (default), staging or prod: which base branch it starts from"), "owner": s("who owns it (your agent name)"), "thread": s("the T3 / Claude Code thread id working in it")}),
            &["projectId", "name"],
        ),
        tool(
            "worktrees",
            "Every worktree of a project (or all projects), including ones made outside Forge (adopted, owner unknown): branch, base, ahead/behind base and remote, uncommitted files, last commit, owner, running, stale, last Check result, merged.",
            json!({"projectId": pid.clone(), "rescan": b("scan the repos for new or gone worktrees first")}),
            &[],
        ),
        tool(
            "worktree_check",
            "Run the project's checks (check_commands, else its tests) in a worktree and record the result on it. qaReview: also hand a QA review of the branch to an agent.",
            json!({"id": id.clone(), "wait": b("wait for the result (default: runs in the background; worktrees shows it)"), "qaReview": b("hand a QA review to an agent too")}),
            &["id"],
        ),
        tool(
            "worktree_merge",
            "Merge worktrees into their base branches, in the order given, stopping at the first conflict. preview: only show commits, diff stats and conflicts (changes nothing). mode: merge, squash, rebase (default: the config's merge_mode) or pr (open a pull request instead). The base is checkpointed first; Forge never pushes. Merging asks the person.",
            json!({"id": id.clone(), "ids": {"type": "array", "items": {"type": "string"}, "description": "several worktree ids, merged in this order"}, "mode": s("merge | squash | rebase | pr"), "preview": b("only preview"), "handConflicts": b("hand a conflict to an agent"), "cleanup": b("remove each worktree, its instance and merged branch after its merge")}),
            &[],
        ),
        tool(
            "worktree_remove",
            "Remove a worktree: its instance (ports, own database), its folder (never with uncommitted changes) and its branch when merged. Or, with projectId and merged / stale: every merged or stale worktree of the project. Asks the person.",
            json!({"id": id, "projectId": pid, "merged": b("remove every merged worktree of the project"), "stale": b("remove every stale worktree of the project"), "keepBranch": b("keep the branch even when merged")}),
            &[],
        ),
    ]
}

fn flag(a: &Value, k: &str) -> bool {
    a.get(k).and_then(|v| v.as_bool()).unwrap_or(false)
}

fn mode_of(e: &Engine, a: &Value, ids: &[String]) -> String {
    if let Some(m) = arg(a, "mode") {
        return m.to_string();
    }
    let p = ids.first().and_then(|i| core::item(e, i).ok()).and_then(|it| e.store.project(&it.project));
    core::settings(e, p.as_ref()).merge_mode
}

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    let req = |k: &str| crate::mcp::req(a, k);
    Some(match name {
        "worktree_new" => (|| {
            let p = req("projectId")?;
            let n = req("name")?;
            let (owner, kind) = match (arg(a, "thread"), arg(a, "owner")) {
                (Some(t), _) => (t.to_string(), "thread"),
                (None, Some(o)) => (o.to_string(), if crate::authority::is_person() { "person" } else { "agent" }),
                (None, None) => (if crate::authority::is_person() { "person" } else { "agent" }.to_string(), if crate::authority::is_person() { "person" } else { "agent" }),
            };
            core::new(e, p, n, core::NewOpts { env: arg(a, "env").unwrap_or("dev").to_string(), owner, owner_kind: kind.into(), base: None })
        })(),
        "worktrees" => {
            let scanned = flag(a, "rescan").then(|| core::scan(e));
            core::list(e, arg(a, "projectId")).map(|mut v| {
                if let Some(s) = scanned {
                    v["scan"] = s;
                }
                v
            })
        }
        "worktree_check" => req("id").and_then(|id| core::check(e, id, flag(a, "wait"), flag(a, "qaReview"))),
        "worktree_merge" => {
            let ids = core::ids_of(a);
            if flag(a, "preview") {
                if ids.is_empty() {
                    return Some(Err("give id or ids".into()));
                }
                ids.iter().map(|i| core::preview(e, i)).collect::<Result<Vec<_>, _>>().map(|v| json!({"previews": v}))
            } else {
                let mode = mode_of(e, a, &ids);
                core::merge(e, &ids, &core::MergeOpts { mode, hand_conflicts: flag(a, "handConflicts"), cleanup: flag(a, "cleanup") })
            }
        }
        "worktree_remove" => {
            let keep = flag(a, "keepBranch");
            match (arg(a, "id"), flag(a, "merged"), flag(a, "stale")) {
                (Some(id), _, _) => core::remove(e, id, core::RemoveOpts { delete_branch: !keep }),
                (None, true, _) => core::cleanup(e, arg(a, "projectId"), "merged"),
                (None, _, true) => core::cleanup(e, arg(a, "projectId"), "stale"),
                _ => Err("give id, or projectId with merged: true or stale: true".into()),
            }
        }
        _ => return None,
    })
}

/// The gate of the package's tools (`authority::Rule::Worktree`): reads, new and Check are free; a merge into a base
/// branch and a removal ask the person (previews and pull requests don't).
pub fn gate(e: &Engine, name: &str, a: &Value) -> ToolGate {
    use crate::approvals::Spec;
    match name {
        "worktree_merge" => {
            let ids = core::ids_of(a);
            if flag(a, "preview") || arg(a, "mode") == Some("pr") {
                return ToolGate::Free;
            }
            if ids.is_empty() {
                return ToolGate::Refuse("give id or ids".into());
            }
            let mut its = vec![];
            for i in &ids {
                match core::item(e, i) {
                    Ok(it) => its.push(it),
                    Err(m) => return ToolGate::Refuse(m),
                }
            }
            let mode = mode_of(e, a, &ids);
            let bases: Vec<String> = its.iter().filter_map(|i| i.base.clone()).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            let mut sp = Spec::new("worktree", &format!("merge {} into {}", if its.len() == 1 { its[0].branch.clone().unwrap_or_else(|| its[0].id.clone()) } else { format!("{} worktrees", its.len()) }, bases.join(", ")));
            sp.project = Some(its[0].project.clone());
            sp.target = format!("merge:{}", ids.join(","));
            for it in &its {
                let pv = core::preview(e, &it.id).unwrap_or_else(|m| json!({"note": m}));
                let what = if pv["clean"] == false { format!("conflicts in {}", pv["conflicts"].as_array().map(|x| x.len()).unwrap_or(0)) } else { "no conflicts".to_string() };
                sp.lines.push(format!("{} -> {} ({mode}): {} commits, {} files, {what}", it.branch.as_deref().unwrap_or(&it.id), it.base.as_deref().unwrap_or("?"), pv["ahead"], pv["files"]));
            }
            sp.lines.push("The base branch is checkpointed first; nothing is pushed.".into());
            ToolGate::Ask(Box::new(sp))
        }
        "worktree_remove" => {
            let mut sp = match (arg(a, "id"), flag(a, "merged"), flag(a, "stale")) {
                (Some(id), _, _) => match core::item(e, id) {
                    Ok(it) => {
                        let mut sp = Spec::new("worktree", &format!("remove the worktree {}", it.branch.as_deref().unwrap_or(&it.id)));
                        sp.project = Some(it.project.clone());
                        sp.lines.push(format!("{} (owner {}): its folder, its instance and own database{}", it.path, it.owner, if flag(a, "keepBranch") { "" } else { ", and the branch if it is merged" }));
                        sp
                    }
                    Err(m) => return ToolGate::Refuse(m),
                },
                (None, m, st) if m || st => {
                    let what = if m { "merged" } else { "stale" };
                    let mut sp = Spec::new("worktree", &format!("remove every {what} worktree{}", arg(a, "projectId").map(|p| format!(" of {p}")).unwrap_or_default()));
                    sp.project = arg(a, "projectId").map(String::from);
                    sp.lines.push("Worktrees with uncommitted changes stay.".into());
                    sp
                }
                _ => return ToolGate::Refuse("give id, or projectId with merged: true or stale: true".into()),
            };
            sp.target = format!("remove:{}", arg(a, "id").unwrap_or(if flag(a, "merged") { "merged" } else { "stale" }));
            ToolGate::Ask(Box::new(sp))
        }
        _ => ToolGate::Free,
    }
}

// HTTP (the window) ----------------------------------------------------------------------------------------------------

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, body: &Value) -> Routed {
    let bad = |x: String| (400, x);
    let bf = |k: &str| body.get(k).and_then(|v| v.as_bool()).unwrap_or(false) || q.get(k).is_some_and(|v| v == "1" || v == "true");
    let bs = |k: &str| body.get(k).and_then(|v| v.as_str()).map(String::from).or_else(|| q.get(k).cloned()).filter(|x| !x.is_empty());
    Some(match (m, seg) {
        (Method::Get, ["api", "worktrees"]) => core::list(e, bs("project").as_deref()).map_err(bad),
        (Method::Post, ["api", "worktrees"]) => (|| {
            let p = bs("project").ok_or("project is required")?;
            let n = bs("name").ok_or("name is required")?;
            let person = crate::authority::is_person();
            core::new(e, &p, &n, core::NewOpts { env: bs("env").unwrap_or_else(|| "dev".into()), owner: bs("owner").unwrap_or_else(|| if person { "person" } else { "agent" }.into()), owner_kind: if person { "person" } else { "agent" }.into(), base: None })
        })()
        .map_err(bad),
        (Method::Post, ["api", "worktrees", "scan"]) => Ok(core::scan(e)),
        (Method::Post, ["api", "worktrees", "merge"]) => {
            let ids = core::ids_of(body);
            let mode = mode_of(e, body, &ids);
            core::merge(e, &ids, &core::MergeOpts { mode, hand_conflicts: bf("handConflicts"), cleanup: bf("cleanup") }).map_err(bad)
        }
        (Method::Post, ["api", "worktrees", "cleanup"]) => core::cleanup(e, bs("project").as_deref(), &bs("what").unwrap_or_default()).map_err(bad),
        (Method::Get, ["api", "worktrees", id, "preview"]) => core::preview(e, id).map_err(bad),
        (Method::Post, ["api", "worktrees", id, "check"]) => core::check(e, id, false, bf("qaReview")).map_err(bad),
        (Method::Post, ["api", "worktrees", id, "handoff"]) => (|| {
            let it = core::item(e, id)?;
            match bs("kind").as_deref() {
                Some("conflicts") => {
                    let pv = core::preview(e, id)?;
                    let files: Vec<String> = pv["conflicts"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
                    let brief = format!(
                        "Merge conflicts: branch {b} into {base}.\nConflicting files: {f}\n- [ ] In the worktree {p}, merge {base} into {b} and resolve the conflicts\n- [ ] Run the project's checks\n- [ ] Commit the resolution on {b}; the person merges it in Forge",
                        b = it.branch.as_deref().unwrap_or("?"),
                        base = it.base.as_deref().unwrap_or("?"),
                        f = files.join(", "),
                        p = it.path
                    );
                    Ok(core::hand_to_agent(e, &it, "conflicts", &brief))
                }
                _ => core::check(e, id, false, true).map(|v| v["handoff"].clone()),
            }
        })()
        .map_err(bad),
        (Method::Delete, ["api", "worktrees", id]) => core::remove(e, id, core::RemoveOpts { delete_branch: !bf("keepBranch") }).map_err(bad),
        _ => return None,
    })
}

// CLI ------------------------------------------------------------------------------------------------------------------

const USAGE: &str = "usage: forge worktree new <name> [--env dev|staging|prod] [--project <id>] [--owner <who>]\n       forge worktree list [--project <id>] [--rescan]\n       forge worktree check <id> [--qa]\n       forge worktree preview <id>...\n       forge worktree merge <id>... [--mode merge|squash|rebase|pr] [--cleanup]\n       forge worktree remove <id> [--keep-branch]\n       forge worktree remove-merged|remove-stale [--project <id>]";

fn opt<'a>(rest: &'a [&str], k: &str) -> Option<&'a str> {
    rest.iter().position(|x| *x == k).and_then(|i| rest.get(i + 1)).copied()
}

fn positional<'a>(rest: &'a [&str]) -> Vec<&'a str> {
    let mut v = vec![];
    let mut skip = false;
    for x in rest {
        if skip {
            skip = false;
        } else if matches!(*x, "--env" | "--project" | "--owner" | "--mode") {
            skip = true;
        } else if !x.starts_with("--") {
            v.push(*x);
        }
    }
    v
}

fn cli(rest: &[&str]) -> i32 {
    let port = crate::client::resolve_port(crate::api::PORT);
    let c = crate::client::Client::new(port);
    if let Err(x) = c.ensure(port) {
        eprintln!("forge: {x}");
        return 1;
    }
    let mcp = |name: &str, args: Value| -> Result<Value, String> {
        let r = c.send_mcp(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}}), None)?;
        let res = &r["result"];
        if res["isError"] == true {
            return Err(res["content"][0]["text"].as_str().unwrap_or("failed").to_string());
        }
        Ok(res["structuredContent"].clone())
    };
    // The project: --project, else the registered project whose folder holds the current one.
    let project = |rest: &[&str]| -> Option<String> {
        if let Some(p) = opt(rest, "--project") {
            return Some(p.to_string());
        }
        let cwd = crate::instances::norm(&std::env::current_dir().ok()?);
        let all = c.get("/api/projects/all").ok()?;
        all.as_array()?
            .iter()
            .filter_map(|p| Some((p["id"].as_str()?.to_string(), p["path"].as_str()?.to_string())))
            .filter(|(_, path)| cwd == *path || cwd.starts_with(&format!("{path}/")))
            .max_by_key(|(_, path)| path.len())
            .map(|x| x.0)
    };
    let pending = |v: &Value, done: &str| {
        if v["pending"] == true {
            println!("Waiting for you in the Forge window: allow it there (approval {}).", v["approvalId"].as_str().unwrap_or(""));
        } else {
            println!("{done}");
        }
    };
    let pos = positional(rest);
    let r: Result<(), String> = match pos.as_slice() {
        ["new", name] => project(rest).ok_or_else(|| "give --project <id> (or run it inside a project's folder)".to_string()).and_then(|p| {
            mcp("worktree_new", json!({"projectId": p, "name": name, "env": opt(rest, "--env").unwrap_or("dev"), "owner": opt(rest, "--owner")})).map(|v| {
                println!("{}  {}  (from {})", v["id"].as_str().unwrap_or(""), v["path"].as_str().unwrap_or(""), v["base"].as_str().unwrap_or(""));
                for n in v["notes"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
                    println!("  {n}");
                }
            })
        }),
        [] | ["list"] => mcp("worktrees", json!({"projectId": project(rest), "rescan": rest.contains(&"--rescan")})).map(|v| {
            for w in v["worktrees"].as_array().into_iter().flatten() {
                let n = |k: &str| w[k].as_u64().map(|x| x.to_string()).unwrap_or_else(|| "-".into());
                println!(
                    "{:<32} {:<24} base {:<10} +{} -{}  dirty {}  {}{}{}  owner {}",
                    w["id"].as_str().unwrap_or(""),
                    w["branch"].as_str().unwrap_or("(detached)"),
                    w["base"].as_str().unwrap_or("-"),
                    n("ahead"),
                    n("behind"),
                    n("dirty"),
                    if w["running"] == true { "running " } else { "" },
                    if w["merged"] == true { "merged " } else if w["stale"] == true { "stale " } else { "" },
                    w["check"]["state"].as_str().map(|s| format!("check {s} ")).unwrap_or_default(),
                    w["owner"].as_str().unwrap_or("")
                );
            }
        }),
        ["check", id] => mcp("worktree_check", json!({"id": id, "wait": true, "qaReview": rest.contains(&"--qa")})).map(|v| {
            println!("{}: {}", id, v["check"]["state"].as_str().unwrap_or("?"));
            for r in v["check"]["results"].as_array().into_iter().flatten() {
                println!("  {} {}", if r["ok"] == true { "ok  " } else { "FAIL" }, r["command"].as_str().unwrap_or(""));
            }
        }),
        ["preview", ids @ ..] if !ids.is_empty() => mcp("worktree_merge", json!({"ids": ids, "preview": true})).map(|v| {
            for p in v["previews"].as_array().into_iter().flatten() {
                println!("{} -> {}: {} commits, {} files (+{} -{}), {}", p["branch"].as_str().unwrap_or(""), p["base"].as_str().unwrap_or(""), p["ahead"], p["files"], p["insertions"], p["deletions"], if p["clean"] == false { format!("conflicts: {}", p["conflicts"]) } else { "no conflicts".into() });
            }
        }),
        ["merge", ids @ ..] if !ids.is_empty() => mcp("worktree_merge", json!({"ids": ids, "mode": opt(rest, "--mode"), "cleanup": rest.contains(&"--cleanup")})).map(|v| {
            if v["pending"] == true {
                return pending(&v, "");
            }
            for m in v["merged"].as_array().into_iter().flatten() {
                println!("merged {} into {} ({})", m["branch"].as_str().unwrap_or(""), m["base"].as_str().unwrap_or(""), m["mode"].as_str().unwrap_or(""));
            }
            if let Some(s) = v["stoppedAt"].as_str() {
                println!("stopped at {s}: {}", v["error"].as_str().unwrap_or(""));
            }
            for p in v["pullRequests"].as_array().into_iter().flatten() {
                println!("{}", p["error"].as_str().unwrap_or(""));
            }
        }),
        ["remove", id] => mcp("worktree_remove", json!({"id": id, "keepBranch": rest.contains(&"--keep-branch")})).map(|v| pending(&v, &v["done"].as_array().map(|d| d.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("\n")).unwrap_or_default())),
        [w @ ("remove-merged" | "remove-stale")] => {
            let what = if *w == "remove-merged" { "merged" } else { "stale" };
            mcp("worktree_remove", json!({"projectId": project(rest), what: true})).map(|v| pending(&v, &format!("removed {}, kept {}", v["removed"].as_array().map(|x| x.len()).unwrap_or(0), v["kept"].as_array().map(|x| x.len()).unwrap_or(0))))
        }
        _ => Err(USAGE.into()),
    };
    match r {
        Ok(()) => 0,
        Err(x) => {
            eprintln!("forge: {x}");
            1
        }
    }
}
