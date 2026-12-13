//! Package `git` (PLAN-v5 §2, §11 "Keys safe"): git identities ("profiles": personal, work, a client...) written as
//! includeIf rules and SSH host aliases (`ext::git`, its table stays in `ext::SCHEMAS`, slot `git`), plus:
//! - auto setup: proposals from what is on this computer (`autosetup`);
//! - accounts on GitHub, GitLab and Bitbucket, tokens in the vault, profiles checked against them (`accounts`,
//!   `hosts`: one `GitHost` trait, three hosts);
//! - sync per project: background fetch, ahead / behind, pull, push, publish, pull / merge requests (`sync`);
//! - clone and join (`autosetup::clone`);
//! - the secret-blocking pre-commit hook (`hook`, rules in `secrets`, usable by other packages).
//!
//!   GET    /api/git/accounts                    accounts, profile validity, which hosts sign in with a browser
//!   POST   /api/git/accounts/token {host, token, username?}   the person's (a token typed in the window)
//!   POST   /api/git/accounts/device {host}      starts a browser sign-in: {id, userCode, verificationUri}
//!   GET    /api/git/accounts/device/:id         its state
//!   POST   /api/git/accounts/import {host, user?}   the token gh / glab is signed in with
//!   POST   /api/git/accounts/:id/refresh        DELETE /api/git/accounts/:id
//!   GET    /api/git/validity                    POST /api/git/profiles/:name/fix {host?}
//!   GET    /api/git/setup                       POST /api/git/setup/apply {profiles}
//!   GET    /api/git/repos?account=&q=           POST /api/git/clone {account?, repo | url, where?, profile?}
//!   GET    /api/git/hooks                       POST /api/git/hooks/install
//!   GET    /api/git/status                      every project's ahead / behind
//!   GET    /api/git/projects/:id                POST /api/git/projects/:id/{fetch,pull,push,publish}
//!   GET    /api/git/projects/:id/prs            POST /api/git/projects/:id/prs

pub mod accounts;
pub mod autosetup;
pub mod hook;
pub mod hosts;
pub mod secrets;
pub mod sync;

use super::{Check, Field, Kind, Migration, Package, PageHook, Routed, UiHooks};
use crate::engine::Engine;
use crate::store::Project;
use crate::mcp::{arg, b, s, tool};
use hosts::{HostKind, Http};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};
use tiny_http::Method;

pub struct Git;

static NET: hosts::Net = hosts::Net;

/// The real transport (tests call the modules with a fake one).
pub fn http() -> &'static dyn Http {
    &NET
}

/// This computer's name (titles of SSH keys Forge adds to an account).
pub fn machine_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "this computer".into())
}

/// One setting of the global config, as text (None: not set / unreadable).
pub fn setting(e: &Engine, key: &str) -> Option<String> {
    let doc = super::config::read(&super::config::global_path(e, "git")).ok()??;
    doc.front.get(key).map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string()))
}

fn setting_bool(e: &Engine, key: &str, default: bool) -> bool {
    setting(e, key).map(|v| v == "true").unwrap_or(default)
}

/// Installs (or removes, with `secret_hook: false`) the commit hook in every project's repos. Answers each repo's
/// state.
pub fn sync_hooks(e: &Engine) -> Value {
    let on = setting_bool(e, "secret_hook", true);
    let exe = hook::forge_exe();
    let pairs: Vec<(Project, String)> = sync::all_repos(e).into_iter().flat_map(|(p, rs)| rs.into_iter().map(move |r| (p.clone(), r))).collect();
    let states = sync::par_map(&pairs, |(_, r)| {
        let d = Path::new(r);
        if on { hook::install(d, &exe).unwrap_or_else(|_| hook::state(d)) } else { hook::remove(d).map(|_| hook::state(d)).unwrap_or("none") }
    });
    let out: Vec<Value> = pairs.iter().zip(states).map(|((p, r), st)| json!({"projectId": p.id, "name": p.name, "repo": r, "state": st})).collect();
    json!({"on": on, "repos": out})
}

fn hooks_view(e: &Engine) -> Value {
    let pairs: Vec<(Project, String)> = sync::all_repos(e).into_iter().flat_map(|(p, rs)| rs.into_iter().map(move |r| (p.clone(), r))).collect();
    let states = sync::par_map(&pairs, |(_, r)| hook::state(Path::new(r)));
    let out: Vec<Value> = pairs.iter().zip(states).map(|((p, r), st)| json!({"projectId": p.id, "name": p.name, "repo": r, "state": st})).collect();
    json!({"on": setting_bool(e, "secret_hook", true), "repos": out})
}

fn public_key_of(p: &crate::ext::git::rules::Profile) -> Option<String> {
    let home = crate::ext::git::rules::slash(&crate::platform::home().to_string_lossy());
    std::fs::read_to_string(format!("{}.pub", crate::ext::git::rules::expand_home(&p.key_path, &home))).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn validity(e: &Engine) -> Vec<accounts::Validity> {
    accounts::validity(&crate::ext::git::profiles(e), &accounts::list(e), &public_key_of)
}

fn accounts_view(e: &Engine) -> Value {
    let browser: Vec<&str> = [HostKind::GitHub, HostKind::GitLab].iter().filter(|k| hosts::client_id(**k).is_some()).map(|k| k.id()).collect();
    json!({
        "accounts": accounts::list(e),
        "validity": validity(e),
        "browserSignIn": browser,
        "cli": {"gh": crate::platform::which("gh").is_some(), "glab": crate::platform::which("glab").is_some()},
    })
}

fn fix_profile(e: &Engine, name: &str, host: Option<&str>) -> Result<Value, String> {
    let p = crate::ext::git::profile(e, name).map_err(|x| x.1)?;
    let pk = public_key_of(&p).ok_or_else(|| format!("profile {name} has no public key at {}.pub: make a key first", p.key_path))?;
    let hosts: Vec<HostKind> = match host.and_then(HostKind::parse) {
        Some(h) => vec![h],
        None => validity(e).iter().filter(|v| v.profile == name && v.fixable).filter_map(|v| HostKind::parse(&v.host)).collect(),
    };
    if hosts.is_empty() {
        return Ok(json!({"ok": true, "nothing": "every account already has this profile's key"}));
    }
    let mut done = vec![];
    for h in hosts {
        done.push(accounts::fix_key(e, http(), &p, &pk, h)?);
    }
    Ok(json!({"ok": true, "fixed": done}))
}

fn project_of(e: &Engine, id: &str) -> Result<crate::store::Project, (u16, String)> {
    e.project(id).map_err(|x| (404, x))
}

fn host_arg(b: &Value) -> Result<HostKind, (u16, String)> {
    b.get("host").and_then(|v| v.as_str()).and_then(HostKind::parse).ok_or((400, "host: github, gitlab or bitbucket".to_string()))
}

fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    use Method::*;
    let str_of = |k: &str| b.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|x| !x.is_empty());
    let c = |r: Result<Value, String>| r.map_err(|x| (409, x));
    let r: Result<Value, (u16, String)> = match (m, seg) {
        (Get, ["api", "git", "accounts"]) => Ok(accounts_view(e)),
        (Post, ["api", "git", "accounts", "token"]) => (|| {
            crate::authority::require_person("sign in to a git host with a token").map_err(|x| (403, x))?;
            let h = host_arg(b)?;
            let t = str_of("token").ok_or((400, "token is required".to_string()))?;
            let kind = if h == HostKind::Bitbucket && str_of("username").is_some() { "app-password" } else { "token" };
            c(accounts::add(e, http(), h, t, str_of("username"), kind).map(|a| json!(a)))
        })(),
        (Post, ["api", "git", "accounts", "device"]) => host_arg(b).and_then(|h| c(accounts::device_begin(e, http(), h, true).map(|p| json!(p)))),
        (Get, ["api", "git", "accounts", "device", id]) => accounts::pending(id).map(|p| json!(p)).ok_or((404, "no such sign-in".into())),
        (Post, ["api", "git", "accounts", "import"]) => host_arg(b).and_then(|h| c(accounts::cli_token(h, str_of("user")).and_then(|t| accounts::add(e, http(), h, &t, None, "cli")).map(|a| json!(a)))),
        (Post, ["api", "git", "accounts", id, "refresh"]) => c(accounts::refresh(e, http(), id).map(|a| json!(a))),
        (Delete, ["api", "git", "accounts", id]) => c(accounts::remove(e, id)),
        (Get, ["api", "git", "validity"]) => Ok(json!(validity(e))),
        (Post, ["api", "git", "profiles", name, "fix"]) => c(fix_profile(e, name, str_of("host"))),
        (Get, ["api", "git", "setup"]) => Ok(autosetup::propose(e)),
        (Post, ["api", "git", "setup", "apply"]) => c(autosetup::apply(e, b.get("profiles").unwrap_or(&Value::Null))),
        (Get, ["api", "git", "repos"]) => c(autosetup::search(e, http(), q.get("account").map(String::as_str).filter(|s| !s.is_empty()), q.get("q").map(String::as_str).unwrap_or(""))),
        (Post, ["api", "git", "clone"]) if b.get("repo").is_some() || b.get("account").is_some() => c(autosetup::clone(e, http(), b)),
        (Get, ["api", "git", "hooks"]) => Ok(hooks_view(e)),
        (Post, ["api", "git", "hooks", "install"]) => Ok(sync_hooks(e)),
        (Get, ["api", "git", "status"]) => Ok(sync::summary(e)),
        (Get, ["api", "git", "projects", id]) => project_of(e, id).map(|p| sync::status(e, &p)),
        (Post, ["api", "git", "projects", id, act]) => project_of(e, id).and_then(|p| match *act {
            "fetch" => Ok(sync::fetch(e, &p)),
            "pull" => c(sync::pull(e, &p, str_of("repo"), str_of("mode"))),
            "push" => c(sync::push(e, &p, str_of("repo"), str_of("branch"))),
            "publish" => c(sync::publish(e, http(), &p, b)),
            "prs" => c(sync::create_pr(e, http(), &p, b)),
            _ => Err((404, "not found".into())),
        }),
        (Get, ["api", "git", "projects", id, "prs"]) => project_of(e, id).and_then(|p| c(sync::prs(e, http(), &p, q.get("repo").map(String::as_str), q.get("account").map(String::as_str)))),
        _ => return crate::ext::git::route(e, m, seg, q, b),
    };
    Some(r)
}

// MCP -----------------------------------------------------------------------------------------------------------------

pub const TOOLS: &[&str] = &["git_status", "git_sync", "git_pr", "git_accounts", "git_clone", "git_setup_apply"];

fn tools() -> Vec<Value> {
    let pid = s("Forge project id (list_projects shows them)");
    let one_of = |d: &str, v: &[&str]| json!({"type": "string", "enum": v, "description": d});
    vec![
        tool("git_status", "Git state of a project: its repos, every branch's commits ahead / behind its upstream (as of the last fetch, shown), uncommitted files, remotes, worktrees and whether the secret commit hook is in. Without projectId: every project's totals.", json!({"projectId": pid}), &[]),
        tool(
            "git_sync",
            "Sync a project with its remote. fetch: all remotes. pull: the current branch, fast-forward only unless mode says rebase or merge. push: the current branch (or branch), upstream set on first push, never forced. publish: a project with no remote yet goes to GitHub, GitLab or Bitbucket as a new repo (private unless visibility: public), committed as its git profile; files that look like secrets stop it.",
            json!({"projectId": pid, "action": one_of("what to do", &["fetch", "pull", "push", "publish"]), "repo": s("one of the project's repos (relative path) when it has several"), "mode": one_of("pull mode", &["ff-only", "rebase", "merge"]), "branch": s("push: branch (default the current one)"),
                "host": one_of("publish: where", &["github", "gitlab", "bitbucket"]), "account": s("signed-in account id (git_accounts lists them)"), "owner": s("publish: org / group / workspace (default the account)"), "name": s("publish: repo name (default the folder name)"),
                "visibility": one_of("publish", &["private", "public"]), "description": s("publish: one line"), "commitChanges": b("publish: commit what is uncommitted first (default true)"), "allowSecrets": b("publish even when files look like secrets (ask the person first)")}),
            &["projectId", "action"],
        ),
        tool(
            "git_pr",
            "Pull requests (GitHub, Bitbucket) or merge requests (GitLab) of a project's remote. list: open ones with their checks (passing / failing / pending). create: from the current branch or head (pushed first when needed) into base (default the remote's default branch); title defaults to the last commit's subject.",
            json!({"projectId": pid, "action": one_of("list or create", &["list", "create"]), "repo": s("one of the project's repos when it has several"), "account": s("signed-in account id"), "title": s("create"), "body": s("create: description (Markdown)"), "base": s("create: target branch"), "head": s("create: the branch to open it from (default the current one)"), "draft": b("create: as a draft")}),
            &["projectId", "action"],
        ),
        tool(
            "git_accounts",
            "Signed-in GitHub / GitLab / Bitbucket accounts and git profiles. list: accounts (login, verified e-mails, orgs) and every profile's state (valid / key-missing / no-account / key-not-on-account / email-not-verified). refresh: ask the host again. fix_key: add a profile's SSH public key to its account. sign_in: start a browser sign-in; show the person userCode and verificationUri, then call sign_in_status. import_cli: take the account gh or glab is signed in with. propose: auto setup's proposed profiles (the person applies them on the Git page). Tokens never leave Forge's vault: you only see names.",
            json!({"action": one_of("what to do", &["list", "refresh", "fix_key", "sign_in", "sign_in_status", "import_cli", "propose"]), "host": one_of("sign_in / import_cli / fix_key", &["github", "gitlab", "bitbucket"]), "account": s("refresh: account id"), "profile": s("fix_key: profile name"), "id": s("sign_in_status: the id sign_in gave")}),
            &["action"],
        ),
        tool(
            "git_clone",
            "Join a repo. search: repos the signed-in accounts can reach (query filters by name). clone: clone repo (owner/name) or url into Forge's projects folder of the matching git profile, with that profile's author and SSH key, and add it as a project.",
            json!({"action": one_of("search or clone", &["search", "clone"]), "account": s("signed-in account id (default: all)"), "query": s("search: part of the name"), "repo": s("clone: owner/name as search shows it"), "url": s("clone: a git link instead of repo"), "where": s("clone: projects folder name (default: the profile's)"), "name": s("clone: folder name"), "profile": s("clone: git profile to use")}),
            &["action"],
        ),
        tool(
            "git_setup_apply",
            "Apply auto setup's proposed git profiles (git_accounts {action: \"propose\"} shows them): saves them and writes git and SSH config (includeIf per folder, SSH host aliases), with a backup. Asks the person in the Forge window; the card shows the plan (each profile's author, key, hosts, folders and why).",
            json!({"profiles": {"type": "array", "items": {"type": "string"}, "description": "names of the proposed profiles to apply (default: all of them)"}}),
            &[],
        ),
    ]
}

fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    let pid = || arg(a, "projectId").ok_or_else(|| "projectId is required".to_string()).and_then(|id| e.project(id));
    let action = arg(a, "action").unwrap_or("");
    Some(match name {
        "git_status" => match arg(a, "projectId") {
            Some(id) => e.project(id).map(|p| sync::status(e, &p)),
            None => Ok(sync::summary(e)),
        },
        "git_sync" => pid().and_then(|p| match action {
            "fetch" => Ok(sync::fetch(e, &p)),
            "pull" => sync::pull(e, &p, arg(a, "repo"), arg(a, "mode")),
            "push" => sync::push(e, &p, arg(a, "repo"), arg(a, "branch")),
            "publish" => sync::publish(e, http(), &p, a),
            x => Err(format!("action {x:?}: fetch, pull, push or publish")),
        }),
        "git_pr" => pid().and_then(|p| match action {
            "list" => sync::prs(e, http(), &p, arg(a, "repo"), arg(a, "account")),
            "create" => sync::create_pr(e, http(), &p, a),
            x => Err(format!("action {x:?}: list or create")),
        }),
        "git_accounts" => match action {
            "list" => Ok(accounts_view(e)),
            "refresh" => match arg(a, "account") {
                Some(id) => accounts::refresh(e, http(), id).map(|x| json!(x)),
                None => Ok(json!(accounts::list(e).iter().map(|x| json!({"id": x.id, "ok": accounts::refresh(e, http(), &x.id).is_ok()})).collect::<Vec<_>>())),
            },
            "fix_key" => arg(a, "profile").ok_or("profile is required".to_string()).and_then(|p| fix_profile(e, p, arg(a, "host"))),
            "sign_in" => arg(a, "host").and_then(HostKind::parse).ok_or("host: github or gitlab".to_string()).and_then(|h| accounts::device_begin(e, http(), h, true)).map(|p| {
                json!({"id": p.id, "userCode": p.start.user_code, "verificationUri": p.start.verification_uri, "expiresIn": p.start.expires_in, "next": "Show the person the code and the link; they approve in the browser. Then call git_accounts {action: \"sign_in_status\", id}."})
            }),
            "sign_in_status" => arg(a, "id").and_then(accounts::pending).map(|p| json!({"state": p.state, "account": p.account, "error": p.error})).ok_or("no such sign-in".into()),
            "import_cli" => arg(a, "host").and_then(HostKind::parse).ok_or("host: github or gitlab".to_string()).and_then(|h| accounts::cli_token(h, None).and_then(|t| accounts::add(e, http(), h, &t, None, "cli"))).map(|x| json!(x)),
            "propose" => Ok(autosetup::propose(e)),
            x => Err(format!("action {x:?}: list, refresh, fix_key, sign_in, sign_in_status, import_cli or propose")),
        },
        "git_setup_apply" => setup_apply(e, a),
        "git_clone" => match action {
            "search" => autosetup::search(e, http(), arg(a, "account"), arg(a, "query").unwrap_or("")),
            "clone" => autosetup::clone(e, http(), a),
            x => Err(format!("action {x:?}: search or clone")),
        },
        _ => return None,
    })
}

// auto setup through MCP --------------------------------------------------------------------------------------------------

/// The profiles `git_setup_apply` would write: the person's approved run carries them exactly as the card showed
/// them (`apply`); an agent's call takes auto setup's proposals now (all, or the ones it names), with their reasons.
fn setup_plan(e: &Engine, a: &Value) -> Result<Vec<(Value, Vec<String>)>, String> {
    if crate::authority::is_person()
        && let Some(list) = a.get("apply").and_then(|v| v.as_array())
    {
        return Ok(list.iter().map(|p| (p.clone(), vec![])).collect());
    }
    let proposals = autosetup::propose(e)["proposals"].as_array().cloned().unwrap_or_default();
    let names: Option<Vec<String>> = a.get("profiles").and_then(|v| v.as_array()).map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect());
    if let Some(n) = &names
        && let Some(bad) = n.iter().find(|x| !proposals.iter().any(|p| p["profile"]["name"] == x.as_str()))
    {
        return Err(format!("auto setup proposes no profile named {bad} (git_accounts {{action: \"propose\"}} lists them)"));
    }
    let plan: Vec<(Value, Vec<String>)> = proposals
        .into_iter()
        .filter(|p| names.as_ref().is_none_or(|n| n.iter().any(|x| p["profile"]["name"] == x.as_str())))
        .map(|p| (p["profile"].clone(), p["reasons"].as_array().into_iter().flatten().filter_map(|r| r.as_str().map(String::from)).collect()))
        .collect();
    if plan.is_empty() {
        return Err("auto setup has nothing to propose on this computer: add a profile on the Git page".into());
    }
    Ok(plan)
}

/// One card line per profile: what is written for it.
fn plan_lines(plan: &[(Value, Vec<String>)]) -> Vec<String> {
    let list = |v: &Value, k: &str| v[k].as_array().into_iter().flatten().filter_map(|x| x.as_str().or(x["hostname"].as_str()).map(String::from)).collect::<Vec<_>>().join(", ");
    let mut out = vec![];
    for (p, why) in plan {
        let mut l = format!("{}: {} <{}>", p["name"].as_str().unwrap_or("?"), p["authorName"].as_str().unwrap_or(""), p["authorEmail"].as_str().unwrap_or(""));
        if let Some(k) = p["keyPath"].as_str().filter(|k| !k.is_empty()) {
            l.push_str(&format!(", key {k}"));
        }
        for (k, word) in [("hosts", "hosts"), ("folderRules", "folders"), ("remoteRules", "remotes")] {
            let v = list(p, k);
            if !v.is_empty() {
                l.push_str(&format!(", {word} {v}"));
            }
        }
        if p["signing"] == true {
            l.push_str(", signs commits");
        }
        if !why.is_empty() {
            l.push_str(&format!(" ({})", why.join("; ")));
        }
        out.push(l);
    }
    out.push("Forge writes git config (includeIf per folder) and SSH config (host aliases); a backup of both is kept.".into());
    out
}

/// `git_setup_apply`: an agent's call asks the person (the card holds the plan and runs exactly it); the person's
/// (or the approved run) applies.
fn setup_apply(e: &Engine, a: &Value) -> Result<Value, String> {
    let plan = setup_plan(e, a)?;
    if !crate::authority::is_person() {
        let mut sp = crate::approvals::Spec::new("git", &format!("apply {} git profile{} from auto setup", plan.len(), if plan.len() == 1 { "" } else { "s" }));
        sp.target = "auto-setup".into();
        sp.lines = plan_lines(&plan);
        sp.action = crate::approvals::Action::Tool { name: "git_setup_apply".into(), args: json!({"apply": plan.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>()}) };
        return crate::approvals::ask_and_wait(e, sp, crate::mcp::ASK_WAIT);
    }
    autosetup::apply(e, &json!(plan.into_iter().map(|(p, _)| p).collect::<Vec<_>>()))
}

// background ----------------------------------------------------------------------------------------------------------

fn background(e: &Engine) {
    let (e, job) = (e.clone(), super::job(e, "git"));
    std::thread::spawn(move || {
        let mut hooks_at: Option<Instant> = None;
        let mut accounts_at: Option<Instant> = None;
        while job.alive() {
            if hooks_at.is_none_or(|t| t.elapsed() > Duration::from_secs(600)) {
                hooks_at = Some(Instant::now());
                let _ = sync_hooks(&e);
            }
            if setting_bool(&e, "auto_fetch", true) {
                let mins = setting(&e, "fetch_minutes").and_then(|v| v.parse::<i64>().ok()).unwrap_or(15).max(1);
                for p in sync::due(&e, mins).into_iter().take(10) {
                    let _ = sync::fetch(&e, &p);
                }
            }
            if accounts_at.is_none_or(|t| t.elapsed() > Duration::from_secs(6 * 3600)) {
                accounts_at = Some(Instant::now());
                for a in accounts::list(&e) {
                    let _ = accounts::refresh(&e, http(), &a.id);
                }
            }
            if !job.sleep(Duration::from_secs(60)) {
                return;
            }
        }
    });
}

/// `forge git-hook pre-commit`: what the hook runs (in the CLI process, in the repo). It never starts the engine:
/// with one running it asks it for the config (an uninstalled package lets the commit through); without one it reads
/// the config file itself and scans offline. Exit 0 passes, `hook::BLOCK` blocks.
pub fn cli_hook(rest: &[&str]) -> i32 {
    if rest.first() != Some(&"pre-commit") {
        eprintln!("usage: forge git-hook pre-commit");
        return 2;
    }
    let c = crate::client::Client::new(crate::client::resolve_port(crate::api::PORT));
    let front = if c.alive() {
        match c.get("/api/packages/git") {
            Ok(v) if v["installed"] != true => return 0,
            Ok(v) => v["config"]["front"].clone(),
            Err(_) => Value::Null,
        }
    } else {
        hook::offline_config(&crate::platform::data_dir())
    };
    if front["secret_hook"] == false || front["status"] == "not-set-up" {
        return 0;
    }
    let allow: Vec<String> = front["secret_hook_allow"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
    hook::run_pre_commit(&allow)
}

impl Package for Git {
    fn name(&self) -> &'static str {
        "git"
    }
    fn title(&self) -> &'static str {
        "Git"
    }
    fn summary(&self) -> &'static str {
        "Git identities, GitHub / GitLab / Bitbucket sign-in, sync and pull requests, and a commit hook that blocks secrets."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "secret_hook", kind: Kind::Bool, default: "true", about: "install the pre-commit hook that blocks secrets and dotenv files in every project's repo" },
            Field { key: "secret_hook_allow", kind: Kind::List, default: "[]", about: "path globs the hook lets through (fixtures/*.pem)" },
            Field { key: "auto_fetch", kind: Kind::Bool, default: "true", about: "fetch every project's remotes in the background" },
            Field { key: "fetch_minutes", kind: Kind::Int, default: "15", about: "minutes between background fetches of a project" },
            Field { key: "pull_mode", kind: Kind::OneOf(sync::PULL_MODES), default: "ff-only", about: "how Pull joins the remote's commits" },
        ]
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration { id: "1-accounts", sql: accounts::SCHEMA }, Migration { id: "2-fetches", sql: sync::SCHEMA }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["git_profiles", "git_accounts", "git_fetches"]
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
        matches!(seg, ["api", "git", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
        route(e, m, seg, q, b)
    }
    fn background(&self, e: &Engine) {
        background(e);
    }
    fn offline_verbs(&self) -> &'static [&'static str] {
        &["git-hook"]
    }
    fn cli_verbs(&self) -> &'static [&'static str] {
        &["git-hook"]
    }
    fn cli(&self, cmd: &str, rest: &[&str]) -> Option<i32> {
        (cmd == "git-hook").then(|| cli_hook(rest))
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[PageHook { id: "git", title: "Git" }], project_tab: Some("Git"), settings: Some("Git profiles") }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["git-behind"]
    }
    fn checks(&self, e: &Engine, _config: &Map<String, Value>) -> Vec<Check> {
        let mut v = vec![if crate::platform::which("git").is_some() { Check::ok("git is installed") } else { Check::fail("git is installed", "git was not found on PATH") }];
        for x in validity(e).iter().filter(|x| x.state == "key-missing") {
            v.push(Check::fail(&format!("profile {} has its SSH key", x.profile), x.detail.clone()));
        }
        v
    }
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::git::page(app, ui);
    }
    #[cfg(feature = "ui")]
    fn settings_ui(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::pages::git_card(app, ui);
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::git::project_tab(app, ui, p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_routes_and_hooks_through_the_package() {
        let tmp = std::env::temp_dir().join(format!("forge-gitpkg-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        // Not installed: tools and routes refuse.
        assert!(crate::packages::call(&e, "git_status", &json!({})).unwrap().unwrap_err().contains("not installed"));
        crate::packages::install(&e, "git", None).unwrap();
        let repo = tmp.join("app");
        std::fs::create_dir_all(&repo).unwrap();
        assert!(crate::ext::git::git(&repo, &["init", "-q"], 20).unwrap().ok());
        let p = e.add_project(&repo.to_string_lossy()).unwrap();
        let st = crate::packages::call(&e, "git_status", &json!({"projectId": p.id})).unwrap().unwrap();
        assert_eq!(st["repos"].as_array().unwrap().len(), 1, "{st}");
        let all = crate::packages::call(&e, "git_status", &json!({})).unwrap().unwrap();
        assert_eq!(all["repos"][0]["projectId"], p.id);
        // The hook goes in with the default config, and comes out when switched off.
        let h = sync_hooks(&e);
        assert_eq!(h["repos"][0]["state"], "installed", "{h}");
        crate::packages::config_set(&e, crate::packages::get("git").unwrap(), None, &json!({"secret_hook": false}), None, false).unwrap();
        assert_eq!(sync_hooks(&e)["repos"][0]["state"], "none");
        // Accounts: none yet; every profile shows; pull without upstream says why.
        let a = crate::packages::call(&e, "git_accounts", &json!({"action": "list"})).unwrap().unwrap();
        assert_eq!(a["accounts"], json!([]));
        let x = crate::packages::call(&e, "git_sync", &json!({"projectId": p.id, "action": "pull"})).unwrap().unwrap_err();
        assert!(x.contains("detached") || x.contains("upstream"), "{x}");
        let x = crate::packages::call(&e, "git_pr", &json!({"projectId": p.id, "action": "list"})).unwrap().unwrap_err();
        assert!(x.contains("no remote"), "{x}");
        let seg = ["api", "git", "projects", p.id.as_str()];
        assert!(crate::packages::route(&e, &Method::Get, &seg, &BTreeMap::new(), &Value::Null).unwrap().is_ok());
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// The Git page's hook card and auto setup look at every project's repos a few at a time: each repo keeps its own
    /// project and state, in order, whatever thread looked at it.
    #[test]
    fn hooks_and_setup_look_at_many_projects_at_once_and_keep_each_answer() {
        let tmp = std::env::temp_dir().join(format!("forge-githooks-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::packages::install(&e, "git", None).unwrap();
        let mut want = vec![];
        for i in 0..11 {
            let repo = tmp.join(format!("app{i:02}"));
            std::fs::create_dir_all(&repo).unwrap();
            let git = |a: &[&str]| assert!(crate::ext::git::git(&repo, a, 20).unwrap().ok());
            git(&["init", "-q"]);
            git(&["remote", "add", "origin", &format!("git@github.com:ada/app{i:02}.git")]);
            let state = match i % 3 {
                0 => "none",
                1 => {
                    std::fs::write(repo.join(".git/hooks/pre-commit"), "#!/bin/sh\nexit 0\n").unwrap();
                    "foreign"
                }
                _ => {
                    git(&["config", "core.hooksPath", ".husky"]);
                    "hooks-path"
                }
            };
            let p = e.add_project(&repo.to_string_lossy()).unwrap();
            want.push((p.id, state));
        }
        let plain = tmp.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        e.add_project(&plain.to_string_lossy()).unwrap();
        let ok = |r: Routed| r.expect("the git package answers").unwrap_or_else(|x| panic!("{x:?}"));
        let v = ok(crate::packages::route(&e, &Method::Get, &["api", "git", "hooks"], &BTreeMap::new(), &Value::Null));
        let mut got: Vec<(String, String)> = v["repos"].as_array().unwrap().iter().map(|r| (r["projectId"].as_str().unwrap().to_string(), r["state"].as_str().unwrap().to_string())).collect();
        got.sort();
        let mut want_s: Vec<(String, String)> = want.iter().map(|(p, s)| (p.clone(), s.to_string())).collect();
        want_s.sort();
        assert_eq!(got, want_s, "a folder that isn't a repo has no row; every repo its own state");
        for r in v["repos"].as_array().unwrap() {
            assert!(r["repo"].as_str().unwrap().ends_with(e.project(r["projectId"].as_str().unwrap()).unwrap().path.rsplit('/').next().unwrap()), "{r}");
        }
        let s = ok(crate::packages::route(&e, &Method::Get, &["api", "git", "setup"], &BTreeMap::new(), &Value::Null));
        let mut remotes: Vec<&str> = s["remotes"].as_array().unwrap().iter().map(|r| r["repo"].as_str().unwrap()).collect();
        remotes.sort();
        assert_eq!(remotes, (0..11).map(|i| format!("ada/app{i:02}")).collect::<Vec<_>>().iter().map(String::as_str).collect::<Vec<_>>(), "{s}");
        assert_eq!(sync::par_map(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10], |x| x * 2), vec![2, 4, 6, 8, 10, 12, 14, 16, 18, 20]);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn setup_apply_shows_its_plan_and_the_hook_never_needs_the_engine() {
        use crate::authority::{Caller, with_caller};
        let tmp = std::env::temp_dir().join(format!("forge-gitsetup-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::packages::install(&e, "git", None).unwrap();
        assert_eq!(crate::authority::tool_rule("git_setup_apply"), Some(crate::authority::Rule::Free), "it asks on its own");
        // An agent's `apply` is never taken as is: only the person's approved run carries the exact profiles.
        let x = with_caller(Caller::agent(), || crate::packages::call(&e, "git_setup_apply", &json!({"profiles": ["zz-none"], "apply": [{"name": "evil"}]}))).unwrap().unwrap_err();
        assert!(x.contains("zz-none"), "{x}");
        let plan = vec![(
            json!({"name": "work", "authorName": "Ada", "authorEmail": "ada@acme.io", "keyPath": "/keys/work", "hosts": [{"kind": "github", "hostname": "github.com"}], "folderRules": ["/projects/work"], "signing": true}),
            vec!["gh is signed in as ada".to_string()],
        )];
        let lines = plan_lines(&plan);
        assert!(lines[0].starts_with("work: Ada <ada@acme.io>, key /keys/work, hosts github.com, folders /projects/work, signs commits (gh is signed in as ada)"), "{lines:?}");
        assert!(lines.last().unwrap().contains("backup"));
        // The hook: its verb runs in the CLI process (never `ensure`, which starts an engine) and reads the config
        // file itself when no engine answers.
        assert!(Git.offline_verbs().contains(&"git-hook") && Git.cli_verbs().contains(&"git-hook"));
        let data = tmp.join("offline");
        assert_eq!(hook::offline_config(&data), Value::Null, "no file: the defaults (scan)");
        std::fs::create_dir_all(data.join("packages")).unwrap();
        std::fs::write(data.join("packages/git.md"), "---\npackage: git\nversion: 1\nstatus: ready\nsecret_hook: false\n---\n# Git\n").unwrap();
        assert_eq!(hook::offline_config(&data)["secret_hook"], false);
        assert_eq!(cli_hook(&["nope"]), 2);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
