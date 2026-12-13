//! Auto setup (PLAN-v5 §2.1) and clone-and-join (§2.4).
//!
//! Auto setup reads what is already on this computer (the global gitconfig and its includeIf files, `~/.ssh/*.pub`
//! only, gh and glab sign-ins, credential helpers, every project's remotes) and proposes profiles: author, key,
//! hosts, folder rules, each with why. Applying saves them and writes git and SSH config through the existing Apply
//! (backup kept).
//!
//! Clone: pick a signed-in account, search its repos, clone into the projects folder its profile owns, with that
//! profile (author, SSH alias), and add it as a project.

use super::accounts::{self, Account};
use super::hosts::{HostKind, Http, Repo};
use crate::engine::Engine;
use crate::ext::git::rules::{self, Host, Profile};
use crate::ext::git::{self as xg};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use tiny_http::Method;

/// `glab auth status` -> (host, user) pairs.
pub fn parse_glab_status(text: &str) -> Vec<(String, String)> {
    let mut v = vec![];
    for l in text.lines() {
        if let Some(i) = l.find("Logged in to ") {
            let rest = &l[i + 13..];
            if let Some((host, who)) = rest.split_once(" as ") {
                let user = who.split_whitespace().next().unwrap_or("").trim_matches(['(', ')', '.', ',']);
                if !user.is_empty() {
                    v.push((host.trim().to_string(), user.to_string()));
                }
            }
        }
    }
    v
}

/// Credential helpers the global config names (`credential.helper`, also per URL).
pub fn credential_helpers(global_text: &str) -> Vec<Value> {
    rules::parse_gitconfig(global_text)
        .into_iter()
        .filter(|e| e.section == "credential" && e.key == "helper" && !e.value.trim().is_empty())
        .map(|e| json!({"for": e.sub, "helper": e.value}))
        .collect()
}

/// One proposed profile and why.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Proposal {
    pub profile: Profile,
    pub reasons: Vec<String>,
}

fn under(folder: &str, path: &str, home: &str) -> bool {
    let f = rules::slash(&rules::expand_home(folder, home)).trim_end_matches('/').to_string();
    let p = rules::slash(path);
    !f.is_empty() && (p == f || p.starts_with(&format!("{f}/")))
}

/// Adds what the remotes and sign-ins say to the suggestions from the gitconfig and SSH config: every host a
/// project pushes to is on the profile that owns the project's folder (or the only / first one), a single gh account
/// goes on the profile without one.
pub fn enrich(suggestions: Vec<Profile>, existing: &[Profile], remotes: &[(String, String)], gh: &[String], glab: &[(String, String)], home: &str) -> Vec<Proposal> {
    let mut out: Vec<Proposal> = suggestions
        .into_iter()
        .map(|p| {
            let mut reasons = vec![];
            if !p.folder_rules.is_empty() {
                reasons.push(format!("repos in {} use it", p.folder_rules.join(", ")));
            }
            if !p.author_email.is_empty() {
                reasons.push(format!("commits as {}", p.author_email));
            }
            Proposal { profile: p, reasons }
        })
        .collect();
    let covered = |h: &str, out: &[Proposal]| existing.iter().chain(out.iter().map(|x| &x.profile)).any(|p| p.hosts.iter().any(|x| x.hostname == h));
    for (path, url) in remotes {
        let Some(r) = rules::parse_remote(url) else { continue };
        if HostKind::parse(&r.host).is_none() || covered(&r.host, &out) {
            continue;
        }
        let i = out.iter().position(|x| x.profile.folder_rules.iter().any(|f| under(f, path, home))).or(if out.is_empty() { None } else { Some(0) });
        if let Some(i) = i {
            let pr = &mut out[i];
            if !pr.profile.hosts.iter().any(|h| h.hostname == r.host) {
                pr.profile.hosts.push(Host::of(&r.host));
                pr.reasons.push(format!("{} pushes to {}", Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), r.host));
            }
        }
    }
    if gh.len() == 1 {
        let n = out.iter().filter(|x| x.profile.gh_account.is_none()).count();
        if n == 1
            && let Some(p) = out.iter_mut().find(|x| x.profile.gh_account.is_none())
        {
            p.profile.gh_account = Some(gh[0].clone());
            p.reasons.push(format!("gh is signed in as {}", gh[0]));
        }
    }
    for (host, user) in glab {
        if let Some(p) = out.iter_mut().find(|x| x.profile.hosts.iter().any(|h| &h.hostname == host)) {
            p.reasons.push(format!("glab is signed in to {host} as {user}"));
        }
    }
    out
}

/// What auto setup found and proposes.
pub fn propose(e: &Engine) -> Value {
    let mut d = xg::discover(e);
    let paths = xg::Paths::real(e);
    let gtext = std::fs::read_to_string(&paths.gitconfig).unwrap_or_default();
    let glab = if crate::platform::which("glab").is_some() {
        xg::run("glab", &xg::sv(&["auth", "status"]), None, &[], 15).map(|o| parse_glab_status(&format!("{}\n{}", o.out, o.err))).unwrap_or_default()
    } else {
        vec![]
    };
    let repos: Vec<String> = super::sync::all_repos(e).into_iter().flat_map(|(_, rs)| rs).collect();
    let remotes: Vec<(String, String)> = repos.iter().cloned().zip(super::sync::par_map(&repos, |r| xg::repo_remote(Path::new(r)))).filter_map(|(r, u)| Some((r, u?))).collect();
    let gh: Vec<String> = d["ghAccounts"].as_array().into_iter().flatten().filter_map(|x| x.as_str().map(String::from)).collect();
    let sug: Vec<Profile> = serde_json::from_value(d["suggestions"].clone()).unwrap_or_default();
    let existing = xg::profiles(e);
    let proposals = enrich(sug, &existing, &remotes, &gh, &glab, &paths.home);
    d["glab"] = json!(glab.iter().map(|(h, u)| json!({"host": h, "user": u})).collect::<Vec<_>>());
    d["credentialHelpers"] = json!(credential_helpers(&gtext));
    d["remotes"] = json!(remotes.iter().filter_map(|(p, u)| rules::parse_remote(u).map(|r| json!({"path": p, "url": u, "host": r.host, "repo": r.path}))).collect::<Vec<_>>());
    d["proposals"] = json!(proposals);
    d["accounts"] = json!(accounts::list(e).iter().map(|a| json!({"id": a.id, "host": a.host, "login": a.login})).collect::<Vec<_>>());
    d
}

/// Saves the profiles (validated) and writes them to git and SSH config with a backup (the existing Apply).
pub fn apply(e: &Engine, profiles: &Value) -> Result<Value, String> {
    let list: Vec<Value> = profiles.as_array().cloned().ok_or("profiles: a list")?;
    if list.is_empty() {
        return Err("no profiles to apply".into());
    }
    let q = BTreeMap::new();
    let mut saved = vec![];
    for p in &list {
        let name = p["name"].as_str().filter(|n| rules::valid_name(n)).ok_or("each profile needs a name: lowercase letters, digits and dashes")?;
        match xg::route(e, &Method::Put, &["api", "git", "profiles", name], &q, p) {
            Some(Ok(_)) => saved.push(name.to_string()),
            Some(Err((_, x))) => return Err(format!("{name}: {x}")),
            None => return Err("profiles route missing".into()),
        }
    }
    let written = match xg::route(e, &Method::Post, &["api", "git", "apply"], &q, &json!({})) {
        Some(Ok(v)) => v,
        Some(Err((_, x))) => return Err(format!("saved {}, but writing git config failed: {x}", saved.join(", "))),
        None => Value::Null,
    };
    Ok(json!({"saved": saved, "written": written}))
}

// clone and join -------------------------------------------------------------------------------------------------------

/// Repos the signed-in accounts can reach (one account, or all of them).
pub fn search(e: &Engine, http: &dyn Http, account: Option<&str>, query: &str) -> Result<Value, String> {
    let list: Vec<Account> = match account {
        Some(a) => vec![accounts::get(e, a)?],
        None => accounts::list(e),
    };
    if list.is_empty() {
        return Err("sign in to GitHub, GitLab or Bitbucket first (Forge > Git > Accounts)".into());
    }
    let mut out = vec![];
    let mut errors = vec![];
    for a in &list {
        match accounts::with_host(e, http, a, |h| h.search_repos(query)) {
            Ok(r) => out.extend(r.into_iter().take(50).map(|r| json!({"account": a.id, "host": a.host, "repo": r}))),
            Err(x) => errors.push(json!({"account": a.id, "error": x})),
        }
    }
    Ok(json!({"repos": out, "errors": errors}))
}

/// The profile for a repo of an account: on that host and tied to that account, else the one whose folder the
/// default projects folder is.
pub fn profile_for_account(profiles: &[Profile], a: &Account, all: &[Account]) -> Option<Profile> {
    let kind = a.kind_of_host()?;
    profiles.iter().find(|p| p.hosts.iter().any(|h| h.hostname == kind.hostname()) && accounts::account_for(p, kind, all).is_some_and(|x| x.id == a.id)).cloned()
}

/// Clones `repo` (`owner/name` of a signed-in account, or a `url`) with the right profile and adds it as a project.
pub fn clone(e: &Engine, http: &dyn Http, a: &Value) -> Result<Value, String> {
    let s = |k: &str| a.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|x| !x.is_empty());
    let all = accounts::list(e);
    let acct: Option<Account> = match s("account") {
        Some(id) => Some(accounts::get(e, id)?),
        None => None,
    };
    let (url, acct) = match (s("url"), s("repo")) {
        (Some(u), _) => (u.to_string(), acct),
        (None, Some(full)) => {
            let candidates: Vec<Account> = match &acct {
                Some(x) => vec![x.clone()],
                None => all.clone(),
            };
            let name = full.rsplit('/').next().unwrap_or(full);
            let mut found: Option<(Repo, Account)> = None;
            for c in candidates {
                if let Ok(list) = accounts::with_host(e, http, &c, |h| h.search_repos(name))
                    && let Some(r) = list.into_iter().find(|r| r.full_name.eq_ignore_ascii_case(full))
                {
                    found = Some((r, c));
                    break;
                }
            }
            let (r, c) = found.ok_or_else(|| format!("no signed-in account can see {full}"))?;
            (if r.ssh_url.is_empty() { r.https_url } else { r.ssh_url }, Some(c))
        }
        _ => return Err("give repo (owner/name) or url".into()),
    };
    let profiles = xg::profiles(e);
    let profile = match s("profile") {
        Some(p) => Some(profiles.iter().find(|x| x.name == p).cloned().ok_or_else(|| format!("no git profile {p}"))?),
        None => acct.as_ref().and_then(|x| profile_for_account(&profiles, x, &all)),
    };
    // The projects folder of that profile: a root named like it, or one of its folder rules.
    let home = rules::slash(&crate::platform::home().to_string_lossy());
    let where_ = s("where").map(String::from).or_else(|| {
        let p = profile.as_ref()?;
        let roots = e.roots();
        roots
            .iter()
            .find(|(n, _)| n == &p.name)
            .or_else(|| roots.iter().find(|(_, path)| p.folder_rules.iter().any(|f| under(f, &rules::slash(&path.to_string_lossy()), &home) || under(&rules::slash(&path.to_string_lossy()), &rules::expand_home(f, &home), &home))))
            .map(|(n, _)| n.clone())
    });
    let mut body = json!({"url": url});
    if let Some(w) = &where_ {
        body["where"] = json!(w);
    }
    if let Some(n) = s("name") {
        body["name"] = json!(n);
    }
    let q = BTreeMap::new();
    let r = match xg::route(e, &Method::Post, &["api", "git", "clone"], &q, &body) {
        Some(Ok(v)) => v,
        Some(Err((_, x))) => return Err(x),
        None => return Err("clone route missing".into()),
    };
    // The folder's own rule may pick another profile: the account's one wins, remote through its alias.
    if let (Some(p), Some(path)) = (&profile, r["path"].as_str())
        && r["profile"].as_str() != Some(p.name.as_str())
    {
        let _ = xg::route(e, &Method::Post, &["api", "git", "repo", "fix"], &q, &json!({"path": path, "profile": p.name, "rewriteRemote": true}));
    }
    Ok(json!({"project": r["project"], "path": r["path"], "via": r["via"], "profile": profile.map(|p| p.name).or(r["profile"].as_str().map(String::from)), "account": acct.map(|a| a.id)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glab_and_helpers() {
        let t = "gitlab.com\n  ✓ Logged in to gitlab.com as bob (/home/bob/.config/glab-cli/config.yml)\n  ✓ Git operations for gitlab.com configured to use ssh protocol.\n";
        assert_eq!(parse_glab_status(t), vec![("gitlab.com".to_string(), "bob".to_string())]);
        let g = "[credential]\n\thelper = manager\n[credential \"https://gitlab.com\"]\n\thelper = !glab auth git-credential\n";
        let h = credential_helpers(g);
        assert_eq!(h.len(), 2);
        assert_eq!(h[1]["for"], "https://gitlab.com");
    }

    #[test]
    fn proposals_take_hosts_from_remotes() {
        let home = "/home/ada";
        let sug = vec![
            Profile { name: "work".into(), author_email: "ada@acme.io".into(), folder_rules: vec!["~/projects/work".into()], hosts: vec![Host::of("github.com")], ..Default::default() },
            Profile { name: "personal".into(), author_email: "ada@home.io".into(), hosts: vec![Host::of("github.com")], ..Default::default() },
        ];
        let remotes = vec![
            ("/home/ada/projects/work/api".to_string(), "git@gitlab.com:acme/api.git".to_string()),
            ("/home/ada/projects/fun/x".to_string(), "https://bitbucket.org/ada/x.git".to_string()),
            ("/home/ada/projects/fun/y".to_string(), "git@git.example.com:y.git".to_string()),
        ];
        let p = enrich(sug, &[], &remotes, &["ada".into()], &[("gitlab.com".into(), "ada-acme".into())], home);
        let hosts = |i: usize| p[i].profile.hosts.iter().map(|h| h.hostname.as_str()).collect::<Vec<_>>();
        assert_eq!(hosts(0), vec!["github.com", "gitlab.com", "bitbucket.org"]);
        assert_eq!(hosts(1), vec!["github.com"]);
        // Two profiles without a gh account: one gh account is not guessed onto either.
        assert!(p.iter().all(|x| x.profile.gh_account.is_none()));
        assert!(p[0].reasons.iter().any(|r| r.contains("api pushes to gitlab.com")) && p[0].reasons.iter().any(|r| r.contains("glab")), "{:?}", p[0].reasons);
        let one = enrich(vec![Profile { name: "me".into(), hosts: vec![Host::of("github.com")], ..Default::default() }], &[], &[], &["ada".into()], &[], home);
        assert_eq!(one[0].profile.gh_account.as_deref(), Some("ada"));
    }
}
