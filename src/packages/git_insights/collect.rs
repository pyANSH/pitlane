//! Where the insights' data comes from: `git log` of every project's repos (all branches and worktrees), cached in
//! SQLite, plus the commit activity the GitHub / GitLab APIs report for each signed-in account (commits made on other
//! machines count too). Refreshed on a timer and on demand.

use super::stats::{self, RemoteDay, Row};
use crate::engine::Engine;
use crate::ext::git as xg;
use crate::packages::git::{accounts, hosts::Http, sync};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS insights_commits (
  project_id TEXT NOT NULL,
  sha TEXT NOT NULL,
  parents TEXT NOT NULL DEFAULT '',
  author_email TEXT NOT NULL,
  author_name TEXT NOT NULL DEFAULT '',
  at INTEGER NOT NULL,
  tz INTEGER NOT NULL DEFAULT 0,
  subject TEXT NOT NULL DEFAULT '',
  PRIMARY KEY(project_id, sha)
);
CREATE INDEX IF NOT EXISTS insights_commits_at ON insights_commits(at);
CREATE TABLE IF NOT EXISTS insights_remote (
  account TEXT NOT NULL,
  host TEXT NOT NULL,
  day TEXT NOT NULL,
  repo TEXT NOT NULL,
  count INTEGER NOT NULL,
  PRIMARY KEY(account, day, repo)
);
CREATE TABLE IF NOT EXISTS insights_state (
  project_id TEXT PRIMARY KEY,
  heads TEXT NOT NULL DEFAULT '',
  refreshed_at INTEGER NOT NULL,
  error TEXT
);
";

/// How many commits per repo are read (newest first).
pub const MAX_COMMITS: usize = 20_000;

pub const LOG_FORMAT: &str = "%H%x1f%P%x1f%ae%x1f%an%x1f%at%x1f%ai%x1f%s%x1e";

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Commit {
    pub sha: String,
    pub parents: Vec<String>,
    pub email: String,
    pub name: String,
    pub at: i64,
    pub tz: i32,
    pub subject: String,
}

/// `+0130` / `-0500` -> minutes.
pub fn tz_minutes(s: &str) -> i32 {
    let s = s.trim();
    let (sign, d) = match s.as_bytes().first() {
        Some(b'-') => (-1, &s[1..]),
        Some(b'+') => (1, &s[1..]),
        _ => return 0,
    };
    if d.len() != 4 || !d.bytes().all(|c| c.is_ascii_digit()) {
        return 0;
    }
    sign * (d[..2].parse::<i32>().unwrap_or(0) * 60 + d[2..].parse::<i32>().unwrap_or(0))
}

/// `git log --format=LOG_FORMAT` -> commits.
pub fn parse_log(out: &str) -> Vec<Commit> {
    out.split('\u{1e}')
        .filter_map(|rec| {
            let f: Vec<&str> = rec.trim_start_matches('\n').split('\u{1f}').collect();
            if f.len() < 7 || f[0].len() < 7 {
                return None;
            }
            Some(Commit {
                sha: f[0].into(),
                parents: f[1].split_whitespace().map(String::from).collect(),
                email: f[2].trim().to_ascii_lowercase(),
                name: f[3].into(),
                at: f[4].trim().parse().unwrap_or(0),
                tz: tz_minutes(f[5].rsplit(' ').next().unwrap_or("")),
                subject: f[6].chars().take(200).collect(),
            })
        })
        .collect()
}

/// The HEADs git log should start from: every ref, plus the detached HEADs of worktrees.
fn worktree_heads(dir: &Path) -> Vec<String> {
    let o = xg::git(dir, &["worktree", "list", "--porcelain"], 15).ok().filter(|o| o.ok()).map(|o| o.out).unwrap_or_default();
    let mut v = vec![];
    let mut head: Option<String> = None;
    for l in o.lines() {
        if let Some(h) = l.strip_prefix("HEAD ") {
            head = Some(h.to_string());
        } else if l == "detached"
            && let Some(h) = head.take()
        {
            v.push(h);
        }
    }
    v
}

/// The refs of a repo, as one string: unchanged means nothing to read again.
fn heads(dir: &Path) -> String {
    let refs = xg::git(dir, &["for-each-ref", "--format=%(objectname)"], 15).ok().filter(|o| o.ok()).map(|o| o.out).unwrap_or_default();
    format!("{refs}{}", worktree_heads(dir).join("\n"))
}

/// Reads a project's repos into `insights_commits` (unless their refs did not move). Answers how many commits it
/// read.
pub fn refresh_project(e: &Engine, p: &crate::store::Project, force: bool) -> Result<usize, String> {
    let repos = sync::project_repos(e, p);
    let all_heads: String = repos.iter().map(|r| heads(Path::new(r))).collect::<Vec<_>>().join("|");
    let old: Option<String> = e.store.with(|c| c.query_row("SELECT heads FROM insights_state WHERE project_id=?", [&p.id], |r| r.get(0))).ok();
    if !force && old.as_deref() == Some(all_heads.as_str()) {
        return Ok(0);
    }
    let mut n = 0;
    let mut err = None;
    for r in &repos {
        let d = Path::new(r);
        let mut args = vec!["log".to_string(), "--all".into(), format!("--max-count={MAX_COMMITS}"), format!("--format={LOG_FORMAT}")];
        args.extend(worktree_heads(d));
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        match xg::git(d, &a, 120) {
            Ok(o) if o.ok() => {
                let commits = parse_log(&o.out);
                n += commits.len();
                e.store.with(|c| {
                    c.execute_batch("BEGIN")?;
                    let r = (|| {
                        let mut st = c.prepare("INSERT OR IGNORE INTO insights_commits(project_id, sha, parents, author_email, author_name, at, tz, subject) VALUES(?,?,?,?,?,?,?,?)")?;
                        for x in &commits {
                            st.execute(rusqlite::params![p.id, x.sha, x.parents.join(" "), x.email, x.name, x.at, x.tz, x.subject])?;
                        }
                        Ok::<_, rusqlite::Error>(())
                    })();
                    c.execute_batch(if r.is_ok() { "COMMIT" } else { "ROLLBACK" })?;
                    r
                })?;
            }
            // A repo with no commits yet says so on stderr: not an error worth keeping.
            Ok(o) if o.err.contains("does not have any commits") || o.err.contains("bad default revision") => {}
            Ok(o) => err = Some(o.why()),
            Err(x) => err = Some(x),
        }
    }
    e.store.with(|c| {
        c.execute(
            "INSERT INTO insights_state(project_id, heads, refreshed_at, error) VALUES(?,?,?,?) ON CONFLICT(project_id) DO UPDATE SET heads=excluded.heads, refreshed_at=excluded.refreshed_at, error=excluded.error",
            rusqlite::params![p.id, all_heads, crate::store::now(), err],
        )
    })?;
    Ok(n)
}

/// Asks every signed-in account's host for its commit activity since `since` (`YYYY-MM-DD`).
pub fn refresh_remote(e: &Engine, http: &dyn Http, since: &str) -> Value {
    let mut out = vec![];
    for a in accounts::list(e) {
        let r = accounts::with_host(e, http, &a, |h| h.commit_activity(since));
        match r {
            Ok(days) => {
                let _ = e.store.with(|c| {
                    c.execute("DELETE FROM insights_remote WHERE account=? AND day>=?", rusqlite::params![a.id, since])?;
                    for d in &days {
                        c.execute("INSERT OR REPLACE INTO insights_remote(account, host, day, repo, count) VALUES(?,?,?,?,?)", rusqlite::params![a.id, a.kind_of_host().map(|k| k.hostname()).unwrap_or(""), d.day, d.repo, d.count])?;
                    }
                    Ok(())
                });
                out.push(json!({"account": a.id, "days": days.len()}));
            }
            Err(x) => out.push(json!({"account": a.id, "error": x})),
        }
    }
    json!(out)
}

/// Every project's repos, then the hosts.
pub fn refresh_all(e: &Engine, http: &dyn Http, force: bool, remote: bool) -> Value {
    let mut local = 0;
    for p in e.store.projects() {
        local += refresh_project(e, &p, force).unwrap_or(0);
    }
    let since = stats::date(stats::day_of(crate::store::now() / 1000, 0) - 366);
    let r = if remote { refresh_remote(e, http, &since) } else { json!([]) };
    json!({"read": local, "remote": r})
}

/// What the stats need, from the cache: commits with project, host and profile; remote days with host and profile.
pub struct Data {
    pub rows: Vec<Row>,
    pub remote: Vec<RemoteDay>,
    pub names: HashMap<String, String>,
    pub profiles: Vec<String>,
    pub hosts: Vec<String>,
}

/// `authors`: other e-mail -> the e-mail it counts as.
pub fn load(e: &Engine, authors: &HashMap<String, String>) -> Data {
    let profiles = xg::profiles(e);
    let by_email: HashMap<String, String> = profiles.iter().filter(|p| !p.author_email.is_empty()).map(|p| (p.author_email.to_ascii_lowercase(), p.name.clone())).collect();
    let mut host_of: HashMap<String, String> = HashMap::new();
    let mut names = HashMap::new();
    for p in e.store.projects() {
        names.insert(p.id.clone(), p.name.clone());
        let h = sync::project_repos(e, &p).first().and_then(|r| xg::repo_remote(Path::new(r))).and_then(|u| xg::rules::parse_remote(&u)).map(|r| r.host).unwrap_or_default();
        host_of.insert(p.id.clone(), h);
    }
    let raw: Vec<(String, String, i64, i32)> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT project_id, author_email, at, tz FROM insights_commits")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect()
        })
        .unwrap_or_default();
    let rows = raw
        .into_iter()
        .filter(|(p, ..)| names.contains_key(p))
        .map(|(project, email, at, tz)| {
            let email = authors.get(&email).cloned().unwrap_or(email).to_ascii_lowercase();
            Row { host: host_of.get(&project).cloned().unwrap_or_default(), profile: by_email.get(&email).cloned().unwrap_or_default(), project, email, at, tz }
        })
        .collect();
    let accts = accounts::list(e);
    let raw_r: Vec<(String, String, String, u32)> = e
        .store
        .with(|c| {
            let mut st = c.prepare("SELECT account, host, day, SUM(count) FROM insights_remote GROUP BY account, host, day")?;
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect()
        })
        .unwrap_or_default();
    let remote = raw_r
        .into_iter()
        .filter_map(|(acct, host, day, count)| {
            let a = accts.iter().find(|a| a.id == acct);
            let profile = a
                .and_then(|a| profiles.iter().find(|p| a.kind_of_host().is_some_and(|k| accounts::account_for(p, k, &accts).is_some_and(|x| x.id == a.id))))
                .map(|p| p.name.clone())
                .unwrap_or_default();
            Some(RemoteDay { host, profile, day: stats::day_index(&day)?, count })
        })
        .collect();
    let mut hosts: Vec<String> = host_of.values().filter(|h| !h.is_empty()).cloned().collect();
    hosts.sort();
    hosts.dedup();
    Data { rows, remote, names, profiles: profiles.into_iter().map(|p| p.name).collect(), hosts }
}

/// The commit graph of a project's main repo: the newest `limit` commits across every branch and worktree, with
/// lanes, branch labels and each commit's profile.
pub fn graph(e: &Engine, p: &crate::store::Project, limit: usize) -> Result<Value, String> {
    let repo = sync::project_repos(e, p).into_iter().next().ok_or_else(|| format!("{} is not a git repo", p.name))?;
    let d = Path::new(&repo);
    let mut args = vec!["log".to_string(), "--all".into(), "--topo-order".into(), format!("--max-count={}", limit.clamp(10, 2000)), "--format=%H%x1f%P%x1f%ae%x1f%an%x1f%at%x1f%ai%x1f%s%x1f%D%x1e".into()];
    args.extend(worktree_heads(d));
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let o = xg::git(d, &a, 60)?;
    if !o.ok() {
        return Ok(json!({"repo": repo, "commits": [], "lanes": []}));
    }
    let profiles = xg::profiles(e);
    let mut list = vec![];
    let mut shape = vec![];
    for rec in o.out.split('\u{1e}') {
        let f: Vec<&str> = rec.trim_start_matches('\n').split('\u{1f}').collect();
        if f.len() < 8 || f[0].len() < 7 {
            continue;
        }
        let parents: Vec<String> = f[1].split_whitespace().map(String::from).collect();
        let email = f[2].trim().to_ascii_lowercase();
        let profile = profiles.iter().find(|p| p.author_email.eq_ignore_ascii_case(&email)).map(|p| p.name.clone());
        let refs: Vec<String> = f[7].split(", ").map(|r| r.trim().trim_start_matches("HEAD -> ").to_string()).filter(|r| !r.is_empty() && r != "HEAD" && !r.ends_with("/HEAD")).collect();
        shape.push((f[0].to_string(), parents.clone()));
        list.push(json!({"sha": &f[0][..f[0].len().min(10)], "parents": parents.len(), "author": f[3], "email": email, "at": f[4].trim().parse::<i64>().unwrap_or(0) * 1000, "subject": f[6].chars().take(120).collect::<String>(), "refs": refs, "profile": profile}));
    }
    let lanes = stats::lanes(&shape);
    let width = lanes.iter().map(|l| l.pass.iter().chain(l.out.iter()).chain(l.into.iter()).copied().chain([l.col]).max().unwrap_or(0) + 1).max().unwrap_or(1);
    Ok(json!({"repo": repo, "commits": list, "lanes": lanes, "width": width, "profiles": profiles.iter().map(|p| p.name.clone()).collect::<Vec<_>>()}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_parsing() {
        let out = "abcdef1234\u{1f}p1 p2\u{1f}Ada@X.io\u{1f}Ada\u{1f}1700000000\u{1f}2023-11-14 22:13:20 +0130\u{1f}Merge it\u{1e}\nbbbbbbb999\u{1f}\u{1f}b@y\u{1f}B\u{1f}1600000000\u{1f}2020-09-13 12:26:40 -0500\u{1f}init\u{1e}\n";
        let c = parse_log(out);
        assert_eq!(c.len(), 2);
        assert_eq!((c[0].parents.len(), c[0].email.as_str(), c[0].tz), (2, "ada@x.io", 90));
        assert_eq!((c[1].parents.len(), c[1].tz, c[1].at), (0, -300, 1_600_000_000));
        assert_eq!(tz_minutes("bad"), 0);
    }

    #[test]
    fn reads_a_real_repo_with_branches_and_worktrees() {
        let tmp = std::env::temp_dir().join(format!("forge-insights-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::packages::install(&e, "git-insights", None).unwrap();
        let repo = tmp.join("app");
        std::fs::create_dir_all(&repo).unwrap();
        let g = |a: &[&str]| assert!(xg::git(&repo, a, 30).unwrap().ok(), "{a:?}");
        g(&["init", "-q"]);
        std::fs::write(repo.join("a"), "1").unwrap();
        g(&["add", "."]);
        g(&["commit", "-q", "-m", "one"]);
        g(&["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("b"), "2").unwrap();
        g(&["add", "."]);
        g(&["commit", "-q", "-m", "two"]);
        g(&["checkout", "-q", "-"]);
        // A detached worktree with its own commit counts too.
        let wt = tmp.join("wt");
        g(&["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
        std::fs::write(wt.join("c"), "3").unwrap();
        assert!(xg::git(&wt, &["add", "."], 30).unwrap().ok());
        assert!(xg::git(&wt, &["commit", "-q", "-m", "three"], 30).unwrap().ok());
        let p = e.add_project(&repo.to_string_lossy()).unwrap();
        assert_eq!(refresh_project(&e, &p, false).unwrap(), 3);
        // Refs did not move: nothing read again.
        assert_eq!(refresh_project(&e, &p, false).unwrap(), 0);
        let d = load(&e, &HashMap::new());
        assert_eq!(d.rows.len(), 3);
        let gr = graph(&e, &p, 100).unwrap();
        assert_eq!(gr["commits"].as_array().unwrap().len(), 3, "{gr}");
        assert_eq!(gr["lanes"].as_array().unwrap().len(), 3);
        assert!(gr["commits"].as_array().unwrap().iter().any(|c| c["refs"].as_array().unwrap().iter().any(|r| r == "feature")));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
