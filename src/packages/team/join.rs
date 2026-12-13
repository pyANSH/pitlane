//! Join links (PLAN-v5 §11 "Easy to join"): `forge://join/<base64url(json)>` carrying the repo URL, its branch, the
//! project file's hash, who sent it and their Forge public key (so the new dev can send nothing back but keys can come
//! to them). Joining clones the repo through the git package (right profile, SSH alias), imports it, compares the
//! project file with the hash in the link and applies it: services added, missing keys asked for.

use super::{keys, projectfile};
use crate::engine::Engine;
use serde_json::{Value, json};
use std::path::Path;

pub const PREFIX: &str = "forge://join/";

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Link {
    pub repo: String,
    pub branch: Option<String>,
    pub hash: Option<String>,
    pub from: Option<String>,
    /// The sender's Forge public key (base64url).
    pub key: Option<String>,
}

fn ok_repo(r: &str) -> bool {
    !r.is_empty() && r.len() <= 500 && !r.starts_with('-') && !r.contains(char::is_whitespace) && !r.chars().any(|c| c.is_control()) && (r.contains("://") || r.contains('@') || r.contains(':'))
}

pub fn encode(l: &Link) -> String {
    let mut m = serde_json::Map::new();
    m.insert("repo".into(), json!(l.repo));
    for (k, v) in [("branch", &l.branch), ("hash", &l.hash), ("from", &l.from), ("key", &l.key)] {
        if let Some(v) = v {
            m.insert(k.into(), json!(v));
        }
    }
    format!("{PREFIX}{}", keys::b64(&serde_json::to_vec(&Value::Object(m)).unwrap_or_default()))
}

pub fn parse(s: &str) -> Result<Link, String> {
    let s = s.trim();
    let body = s.strip_prefix(PREFIX).ok_or("that is not a Forge join link (it starts with forge://join/)")?;
    if body.len() > 4000 {
        return Err("that join link is too long".into());
    }
    let bytes = keys::unb64(body).ok_or("that join link is damaged")?;
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| "that join link is damaged".to_string())?;
    let st = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::trim).filter(|x| !x.is_empty()).map(String::from);
    let repo = st("repo").ok_or("that join link has no repository")?;
    if !ok_repo(&repo) {
        return Err("that join link's repository doesn't look like a git link".into());
    }
    let branch = st("branch");
    if let Some(b) = &branch
        && (b.starts_with('-') || b.contains(char::is_whitespace) || b.contains(".."))
    {
        return Err("that join link's branch name is not valid".into());
    }
    let hash = st("hash");
    if let Some(h) = &hash
        && (h.len() != 64 || !h.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Err("that join link's project file hash is damaged".into());
    }
    let key = st("key");
    if let Some(k) = &key {
        keys::parse_public(k)?;
    }
    Ok(Link { repo, branch, hash, from: st("from").map(|f| f.chars().filter(|c| !c.is_control()).take(80).collect()), key })
}

/// The link for a project: its origin URL, branch, project file hash and this Forge's key.
pub fn link_for(e: &Engine, project: &str) -> Result<Value, String> {
    let p = e.project(project)?;
    let repo = Path::new(&p.path);
    let out = |args: &[&str]| crate::ext::git::git(repo, args, 10).ok().filter(|o| o.ok()).map(|o| o.out.trim().to_string()).filter(|s| !s.is_empty());
    let url = out(&["remote", "get-url", "origin"]).ok_or_else(|| format!("{} has no remote (origin): publish it first, then make the link", p.name))?;
    if !ok_repo(&url) {
        return Err("the remote URL can't go in a link".into());
    }
    let hash = match projectfile::read(e, &p) {
        Some((Ok(_), h)) => Some(h),
        Some((Err(x), _)) => return Err(format!("the project file has a problem: {x}")),
        None => return Err("write the project file first (Team tab), commit and push it: the link points at it".into()),
    };
    let key = keys::public(e).ok().map(|k| keys::b64(&k));
    let l = Link { repo: url, branch: out(&["rev-parse", "--abbrev-ref", "HEAD"]).filter(|b| b != "HEAD"), hash, from: Some(crate::engine::my_name(e)), key };
    Ok(json!({"link": encode(&l), "repo": l.repo, "branch": l.branch, "hash": l.hash}))
}

/// How a repo arrives: the git package's clone (profile, SSH alias, import). Tests pass their own.
pub type Cloner<'a> = &'a dyn Fn(&Engine, &str) -> Result<String, String>;

/// The real clone: `POST /api/git/clone {url}` of the git package. Returns the new project's id.
pub fn git_clone(e: &Engine, url: &str) -> Result<String, String> {
    let r = crate::ext::git::route(e, &tiny_http::Method::Post, &["api", "git", "clone"], &Default::default(), &json!({"url": url})).unwrap_or_else(|| Err((404, "the git package is not there".into())));
    let v = r.map_err(|(_, m)| m)?;
    v["project"]["id"].as_str().map(String::from).ok_or_else(|| "the clone made no project".into())
}

/// Joins: clone, branch, compare, apply.
pub fn join(e: &Engine, link: &str, clone: Cloner) -> Result<Value, String> {
    let l = parse(link)?;
    let id = clone(e, &l.repo)?;
    let p = e.project(&id)?;
    let mut warnings = vec![];
    if let Some(b) = &l.branch {
        let repo = Path::new(&p.path);
        let cur = crate::ext::git::git(repo, &["rev-parse", "--abbrev-ref", "HEAD"], 10).ok().map(|o| o.out.trim().to_string());
        if cur.as_deref() != Some(b.as_str()) {
            match crate::ext::git::git(repo, &["checkout", b], 60) {
                Ok(o) if o.ok() => {}
                Ok(o) => warnings.push(format!("could not switch to {b}: {}", o.why())),
                Err(x) => warnings.push(format!("could not switch to {b}: {x}")),
            }
        }
    }
    let file = projectfile::read(e, &p);
    let same = match (&file, &l.hash) {
        (Some((_, h)), Some(want)) => h == want,
        (None, _) => {
            warnings.push("the repository has no project file: Forge set it up from what it found".into());
            false
        }
        (Some(_), None) => true,
    };
    if file.is_some() && !same {
        warnings.push("the project file changed since the link was made: Forge reads the one in the repository".into());
    }
    let applied = if file.is_some() { Some(projectfile::apply(e, &p, true)?) } else { None };
    e.store.add_event("team.joined", Some(&p.id), Some(&l.repo), &format!("Joined {} from {}", p.name, l.from.as_deref().unwrap_or("a link")));
    Ok(json!({"project": p.id, "name": p.name, "hashMatches": same, "warnings": warnings, "applied": applied, "from": l.from, "senderKey": l.key.as_deref().map(|k| keys::parse_public(k).map(|b| keys::fingerprint(&b)).unwrap_or_default())}))
}
