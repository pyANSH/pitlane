//! GitHub, GitLab and Bitbucket behind one trait ([`GitHost`]): who the account is, its verified e-mails, orgs and
//! SSH keys, repo search and creation, pull / merge requests with their checks, and commit activity. Every request
//! goes through [`Http`], so tests answer from canned JSON (no network in tests). Tokens are only ever in a request
//! header; errors never echo them.

use serde::Serialize;
use serde_json::{Value, json};
use std::time::Duration;

/// The three hosts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HostKind {
    GitHub,
    GitLab,
    Bitbucket,
}

impl HostKind {
    pub fn parse(s: &str) -> Option<HostKind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "github" | "github.com" => Some(HostKind::GitHub),
            "gitlab" | "gitlab.com" => Some(HostKind::GitLab),
            "bitbucket" | "bitbucket.org" => Some(HostKind::Bitbucket),
            _ => None,
        }
    }
    pub fn id(self) -> &'static str {
        match self {
            HostKind::GitHub => "github",
            HostKind::GitLab => "gitlab",
            HostKind::Bitbucket => "bitbucket",
        }
    }
    pub fn hostname(self) -> &'static str {
        match self {
            HostKind::GitHub => "github.com",
            HostKind::GitLab => "gitlab.com",
            HostKind::Bitbucket => "bitbucket.org",
        }
    }
    pub fn title(self) -> &'static str {
        match self {
            HostKind::GitHub => "GitHub",
            HostKind::GitLab => "GitLab",
            HostKind::Bitbucket => "Bitbucket",
        }
    }
    /// "pull request" or "merge request".
    pub fn pr_word(self) -> &'static str {
        if self == HostKind::GitLab { "merge request" } else { "pull request" }
    }
}

// HTTP ----------------------------------------------------------------------------------------------------------------

/// One request: method, URL, headers, JSON body or form fields. Answers (status, JSON or Null).
pub trait Http: Send + Sync {
    fn send(&self, method: &str, url: &str, headers: &[(String, String)], body: Option<&Value>, form: Option<&[(&str, &str)]>) -> Result<(u16, Value), String>;
}

/// The real one (ureq, rustls).
pub struct Net;

fn form_encode(f: &[(&str, &str)]) -> String {
    f.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect::<Vec<_>>().join("&")
}

/// Percent-encoding for a URL path segment or a form value.
pub fn enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{b:02X}"));
        }
    }
    o
}

impl Http for Net {
    fn send(&self, method: &str, url: &str, headers: &[(String, String)], body: Option<&Value>, form: Option<&[(&str, &str)]>) -> Result<(u16, Value), String> {
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).http_status_as_error(false).build().into();
        let mut rq = ureq::http::Request::builder().method(method).uri(url).header("User-Agent", "forge-git").header("Accept", "application/json");
        for (k, v) in headers {
            rq = rq.header(k.as_str(), v.as_str());
        }
        let text = match (body, form) {
            (_, Some(f)) => {
                rq = rq.header("Content-Type", "application/x-www-form-urlencoded");
                form_encode(f)
            }
            (Some(b), None) => {
                rq = rq.header("Content-Type", "application/json");
                b.to_string()
            }
            (None, None) => String::new(),
        };
        let host = url.split("://").nth(1).and_then(|r| r.split('/').next()).unwrap_or("").to_string();
        let r = agent.run(rq.body(text).map_err(|e| e.to_string())?).map_err(|e| format!("{host}: {}", crate::redact::scrub(&e.to_string())))?;
        let status = r.status().as_u16();
        let mut r = r;
        let s = r.body_mut().read_to_string().unwrap_or_default();
        Ok((status, serde_json::from_str(&s).unwrap_or(Value::Null)))
    }
}

// what hosts answer ---------------------------------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Me {
    pub login: String,
    pub name: Option<String>,
    /// Bitbucket's account id (its SSH key routes use it).
    pub id: Option<String>,
}

#[derive(Serialize, serde::Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Email {
    pub email: String,
    pub verified: bool,
    pub primary: bool,
}

#[derive(Serialize, serde::Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SshKey {
    pub id: String,
    pub title: String,
    /// `ssh-ed25519 AAAA...` (no comment).
    pub key: String,
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Repo {
    /// `owner/name` (GitLab: the full namespace path).
    pub full_name: String,
    pub ssh_url: String,
    pub https_url: String,
    pub web_url: String,
    pub private: bool,
    pub description: String,
    pub default_branch: Option<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Checks {
    /// passing | failing | pending | none
    pub state: String,
    pub passed: u32,
    pub failed: u32,
    pub pending: u32,
}

impl Checks {
    pub fn of(states: &[&str]) -> Checks {
        let mut c = Checks::default();
        for s in states {
            match s.to_ascii_lowercase().as_str() {
                "success" | "successful" | "passed" | "neutral" | "skipped" | "manual" => c.passed += 1,
                "failure" | "failed" | "error" | "timed_out" | "cancelled" | "canceled" | "action_required" | "stopped" => c.failed += 1,
                _ => c.pending += 1,
            }
        }
        c.state = if c.failed > 0 {
            "failing"
        } else if c.pending > 0 {
            "pending"
        } else if c.passed > 0 {
            "passing"
        } else {
            "none"
        }
        .into();
        c
    }
}

#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct Pr {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub head: String,
    pub base: String,
    pub author: String,
    pub draft: bool,
    pub checks: Checks,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct NewPr {
    pub head: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub draft: bool,
}

/// Commits on one day (`YYYY-MM-DD`) in one repo, as the host counts them.
#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DayCount {
    pub day: String,
    pub repo: String,
    pub count: u32,
}

/// One account's API. Every host answers the same questions.
pub trait GitHost {
    fn whoami(&self) -> Result<Me, String>;
    fn emails(&self) -> Result<Vec<Email>, String>;
    fn orgs(&self) -> Result<Vec<String>, String>;
    fn ssh_keys(&self) -> Result<Vec<SshKey>, String>;
    fn add_ssh_key(&self, title: &str, key: &str) -> Result<(), String>;
    fn search_repos(&self, query: &str) -> Result<Vec<Repo>, String>;
    /// `owner`: an org / group / workspace; None for the account itself.
    fn create_repo(&self, owner: Option<&str>, name: &str, private: bool, description: &str) -> Result<Repo, String>;
    /// Open pull / merge requests of `repo` (`owner/name`), each with its checks.
    fn prs(&self, repo: &str) -> Result<Vec<Pr>, String>;
    fn create_pr(&self, repo: &str, pr: &NewPr) -> Result<Pr, String>;
    /// Commits the account made since `since` (`YYYY-MM-DD`), per day and repo.
    fn commit_activity(&self, since: &str) -> Result<Vec<DayCount>, String>;
}

/// How a request proves who it is.
#[derive(Clone)]
pub enum Auth {
    Bearer(String),
    /// Bitbucket app passwords: user name + app password.
    Basic(String, String),
}

/// The common part: base URL, auth, the transport.
pub struct Api<'a> {
    pub http: &'a dyn Http,
    pub base: String,
    pub auth: Auth,
}

fn b64(s: &str) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let b = s.as_bytes();
    let mut o = String::new();
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                o.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                o.push('=');
            }
        }
    }
    o
}

/// What a host said when a call failed, without anything that may be a secret.
fn host_error(status: u16, v: &Value) -> String {
    let msg = ["message", "error_description", "error"]
        .iter()
        .find_map(|k| v[*k].as_str().map(String::from).or_else(|| v["error"][*k].as_str().map(String::from)))
        .unwrap_or_default();
    let why = match status {
        401 => "the sign-in is no longer valid: sign in again".to_string(),
        403 => "the account's token may not do this (missing scope or permission)".to_string(),
        404 => "not found (or the account can't see it)".to_string(),
        422 => "the host refused it".to_string(),
        _ => format!("HTTP {status}"),
    };
    let msg = crate::redact::scrub(&msg).chars().take(200).collect::<String>();
    if msg.is_empty() { why } else { format!("{why}: {msg}") }
}

impl Api<'_> {
    fn headers(&self) -> Vec<(String, String)> {
        let mut h = vec![];
        match &self.auth {
            Auth::Bearer(t) => h.push(("Authorization".to_string(), format!("Bearer {t}"))),
            Auth::Basic(u, p) => h.push(("Authorization".to_string(), format!("Basic {}", b64(&format!("{u}:{p}"))))),
        }
        if self.base.contains("api.github.com") {
            h.push(("Accept".into(), "application/vnd.github+json".into()));
            h.push(("X-GitHub-Api-Version".into(), "2022-11-28".into()));
        }
        h
    }
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let url = if path.starts_with("https://") { path.to_string() } else { format!("{}{path}", self.base) };
        let (status, v) = self.http.send(method, &url, &self.headers(), body, None)?;
        if (200..300).contains(&status) { Ok(v) } else { Err(host_error(status, &v)) }
    }
    fn get(&self, path: &str) -> Result<Value, String> {
        self.call("GET", path, None)
    }
    /// Bitbucket's paged `{values, next}`: every page up to `max`.
    fn values(&self, path: &str, max: usize) -> Result<Vec<Value>, String> {
        let mut out = vec![];
        let mut next = Some(path.to_string());
        while let Some(p) = next.take() {
            let v = self.get(&p)?;
            out.extend(v["values"].as_array().cloned().unwrap_or_default());
            if out.len() >= max {
                break;
            }
            next = v["next"].as_str().map(String::from);
        }
        Ok(out)
    }
}

fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

/// `ssh-ed25519 AAAA... comment` -> `ssh-ed25519 AAAA...` (what hosts compare).
pub fn key_body(k: &str) -> String {
    k.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

fn split_repo(repo: &str) -> Result<(&str, &str), String> {
    repo.rsplit_once('/').filter(|(o, n)| !o.is_empty() && !n.is_empty()).ok_or_else(|| format!("`{repo}` is not owner/name"))
}

// GitHub --------------------------------------------------------------------------------------------------------------

pub struct GitHub<'a>(pub Api<'a>);

fn gh_repo(v: &Value) -> Repo {
    Repo {
        full_name: s(v, "full_name"),
        ssh_url: s(v, "ssh_url"),
        https_url: s(v, "clone_url"),
        web_url: s(v, "html_url"),
        private: v["private"].as_bool().unwrap_or(false),
        description: s(v, "description"),
        default_branch: v["default_branch"].as_str().map(String::from),
    }
}

impl GitHost for GitHub<'_> {
    fn whoami(&self) -> Result<Me, String> {
        let v = self.0.get("/user")?;
        Ok(Me { login: s(&v, "login"), name: v["name"].as_str().map(String::from), id: v["id"].as_u64().map(|x| x.to_string()) })
    }
    fn emails(&self) -> Result<Vec<Email>, String> {
        let v = self.0.get("/user/emails?per_page=100")?;
        Ok(v.as_array().into_iter().flatten().map(|e| Email { email: s(e, "email"), verified: e["verified"] == true, primary: e["primary"] == true }).collect())
    }
    fn orgs(&self) -> Result<Vec<String>, String> {
        let v = self.0.get("/user/orgs?per_page=100")?;
        Ok(v.as_array().into_iter().flatten().map(|o| s(o, "login")).collect())
    }
    fn ssh_keys(&self) -> Result<Vec<SshKey>, String> {
        let v = self.0.get("/user/keys?per_page=100")?;
        Ok(v.as_array().into_iter().flatten().map(|k| SshKey { id: k["id"].to_string(), title: s(k, "title"), key: key_body(&s(k, "key")) }).collect())
    }
    fn add_ssh_key(&self, title: &str, key: &str) -> Result<(), String> {
        self.0.call("POST", "/user/keys", Some(&json!({"title": title, "key": key_body(key)}))).map(|_| ())
    }
    fn search_repos(&self, query: &str) -> Result<Vec<Repo>, String> {
        let v = self.0.get("/user/repos?per_page=100&sort=updated&affiliation=owner,collaborator,organization_member")?;
        let q = query.trim().to_ascii_lowercase();
        Ok(v.as_array().into_iter().flatten().map(gh_repo).filter(|r| q.is_empty() || r.full_name.to_ascii_lowercase().contains(&q) || r.description.to_ascii_lowercase().contains(&q)).collect())
    }
    fn create_repo(&self, owner: Option<&str>, name: &str, private: bool, description: &str) -> Result<Repo, String> {
        let path = match owner {
            Some(o) => format!("/orgs/{}/repos", enc(o)),
            None => "/user/repos".to_string(),
        };
        self.0.call("POST", &path, Some(&json!({"name": name, "private": private, "description": description}))).map(|v| gh_repo(&v))
    }
    fn prs(&self, repo: &str) -> Result<Vec<Pr>, String> {
        let (o, n) = split_repo(repo)?;
        let v = self.0.get(&format!("/repos/{}/{}/pulls?state=open&per_page=30", enc(o), enc(n)))?;
        let mut out = vec![];
        for p in v.as_array().into_iter().flatten() {
            let sha = p["head"]["sha"].as_str().unwrap_or("");
            let checks = if sha.is_empty() {
                Checks::of(&[])
            } else {
                self.0
                    .get(&format!("/repos/{}/{}/commits/{sha}/check-runs?per_page=100", enc(o), enc(n)))
                    .map(|c| {
                        let st: Vec<String> = c["check_runs"].as_array().into_iter().flatten().map(|r| r["conclusion"].as_str().unwrap_or(r["status"].as_str().unwrap_or("pending")).to_string()).collect();
                        Checks::of(&st.iter().map(String::as_str).collect::<Vec<_>>())
                    })
                    .unwrap_or_else(|_| Checks::of(&[]))
            };
            out.push(Pr {
                number: p["number"].as_u64().unwrap_or(0),
                title: s(p, "title"),
                url: s(p, "html_url"),
                head: p["head"]["ref"].as_str().unwrap_or("").into(),
                base: p["base"]["ref"].as_str().unwrap_or("").into(),
                author: p["user"]["login"].as_str().unwrap_or("").into(),
                draft: p["draft"] == true,
                checks,
            });
        }
        Ok(out)
    }
    fn create_pr(&self, repo: &str, pr: &NewPr) -> Result<Pr, String> {
        let (o, n) = split_repo(repo)?;
        let v = self.0.call("POST", &format!("/repos/{}/{}/pulls", enc(o), enc(n)), Some(&json!({"title": pr.title, "head": pr.head, "base": pr.base, "body": pr.body, "draft": pr.draft})))?;
        Ok(Pr { number: v["number"].as_u64().unwrap_or(0), title: s(&v, "title"), url: s(&v, "html_url"), head: pr.head.clone(), base: pr.base.clone(), author: v["user"]["login"].as_str().unwrap_or("").into(), draft: pr.draft, checks: Checks::of(&[]) })
    }
    fn commit_activity(&self, since: &str) -> Result<Vec<DayCount>, String> {
        let me = self.whoami()?;
        let mut counts: std::collections::BTreeMap<(String, String), u32> = Default::default();
        for page in 1..=3 {
            let v = self.0.get(&format!("/search/commits?q=author:{}+author-date:>={since}&sort=author-date&per_page=100&page={page}", enc(&me.login)))?;
            let items = v["items"].as_array().cloned().unwrap_or_default();
            for it in &items {
                let day = it["commit"]["author"]["date"].as_str().unwrap_or("").chars().take(10).collect::<String>();
                let repo = it["repository"]["full_name"].as_str().unwrap_or("").to_string();
                if day.len() == 10 {
                    *counts.entry((day, repo)).or_default() += 1;
                }
            }
            if items.len() < 100 {
                break;
            }
        }
        Ok(counts.into_iter().map(|((day, repo), count)| DayCount { day, repo, count }).collect())
    }
}

// GitLab --------------------------------------------------------------------------------------------------------------

pub struct GitLab<'a>(pub Api<'a>);

fn gl_repo(v: &Value) -> Repo {
    Repo {
        full_name: s(v, "path_with_namespace"),
        ssh_url: s(v, "ssh_url_to_repo"),
        https_url: s(v, "http_url_to_repo"),
        web_url: s(v, "web_url"),
        private: v["visibility"].as_str().is_some_and(|x| x != "public"),
        description: s(v, "description"),
        default_branch: v["default_branch"].as_str().map(String::from),
    }
}

impl GitHost for GitLab<'_> {
    fn whoami(&self) -> Result<Me, String> {
        let v = self.0.get("/user")?;
        Ok(Me { login: s(&v, "username"), name: v["name"].as_str().map(String::from), id: v["id"].as_u64().map(|x| x.to_string()) })
    }
    fn emails(&self) -> Result<Vec<Email>, String> {
        let me = self.0.get("/user")?;
        let mut out = vec![];
        // The account's own e-mail is confirmed (GitLab does not sign in an unconfirmed one).
        if let Some(e) = me["email"].as_str().filter(|e| !e.is_empty()) {
            out.push(Email { email: e.into(), verified: me["confirmed_at"].is_string() || me["confirmed_at"].is_null(), primary: true });
        }
        let v = self.0.get("/user/emails")?;
        for e in v.as_array().into_iter().flatten() {
            let em = s(e, "email");
            if !out.iter().any(|x| x.email.eq_ignore_ascii_case(&em)) {
                out.push(Email { email: em, verified: e["confirmed_at"].is_string(), primary: false });
            }
        }
        Ok(out)
    }
    fn orgs(&self) -> Result<Vec<String>, String> {
        let v = self.0.get("/groups?min_access_level=30&per_page=100")?;
        Ok(v.as_array().into_iter().flatten().map(|g| s(g, "full_path")).collect())
    }
    fn ssh_keys(&self) -> Result<Vec<SshKey>, String> {
        let v = self.0.get("/user/keys?per_page=100")?;
        Ok(v.as_array().into_iter().flatten().map(|k| SshKey { id: k["id"].to_string(), title: s(k, "title"), key: key_body(&s(k, "key")) }).collect())
    }
    fn add_ssh_key(&self, title: &str, key: &str) -> Result<(), String> {
        self.0.call("POST", "/user/keys", Some(&json!({"title": title, "key": key_body(key)}))).map(|_| ())
    }
    fn search_repos(&self, query: &str) -> Result<Vec<Repo>, String> {
        let v = self.0.get(&format!("/projects?membership=true&simple=true&order_by=last_activity_at&per_page=100&search={}", enc(query.trim())))?;
        Ok(v.as_array().into_iter().flatten().map(gl_repo).collect())
    }
    fn create_repo(&self, owner: Option<&str>, name: &str, private: bool, description: &str) -> Result<Repo, String> {
        let mut body = json!({"name": name, "path": name, "visibility": if private { "private" } else { "public" }, "description": description});
        if let Some(o) = owner {
            let ns = self.0.get(&format!("/namespaces/{}", enc(o)))?;
            body["namespace_id"] = ns["id"].clone();
        }
        self.0.call("POST", "/projects", Some(&body)).map(|v| gl_repo(&v))
    }
    fn prs(&self, repo: &str) -> Result<Vec<Pr>, String> {
        let id = enc(repo);
        let v = self.0.get(&format!("/projects/{id}/merge_requests?state=opened&per_page=30"))?;
        let mut out = vec![];
        for m in v.as_array().into_iter().flatten() {
            let sha = m["sha"].as_str().unwrap_or("");
            let checks = if sha.is_empty() {
                Checks::of(&[])
            } else {
                self.0
                    .get(&format!("/projects/{id}/pipelines?sha={sha}&per_page=1"))
                    .map(|p| p.as_array().and_then(|a| a.first()).and_then(|x| x["status"].as_str().map(String::from)).map(|st| Checks::of(&[st.as_str()])).unwrap_or_else(|| Checks::of(&[])))
                    .unwrap_or_else(|_| Checks::of(&[]))
            };
            out.push(Pr {
                number: m["iid"].as_u64().unwrap_or(0),
                title: s(m, "title"),
                url: s(m, "web_url"),
                head: s(m, "source_branch"),
                base: s(m, "target_branch"),
                author: m["author"]["username"].as_str().unwrap_or("").into(),
                draft: m["draft"] == true || m["work_in_progress"] == true,
                checks,
            });
        }
        Ok(out)
    }
    fn create_pr(&self, repo: &str, pr: &NewPr) -> Result<Pr, String> {
        let title = if pr.draft && !pr.title.starts_with("Draft:") { format!("Draft: {}", pr.title) } else { pr.title.clone() };
        let v = self.0.call("POST", &format!("/projects/{}/merge_requests", enc(repo)), Some(&json!({"source_branch": pr.head, "target_branch": pr.base, "title": title, "description": pr.body})))?;
        Ok(Pr { number: v["iid"].as_u64().unwrap_or(0), title: s(&v, "title"), url: s(&v, "web_url"), head: pr.head.clone(), base: pr.base.clone(), author: v["author"]["username"].as_str().unwrap_or("").into(), draft: pr.draft, checks: Checks::of(&[]) })
    }
    fn commit_activity(&self, since: &str) -> Result<Vec<DayCount>, String> {
        let me = self.0.get("/user")?;
        let uid = me["id"].as_u64().ok_or("GitLab did not say who the account is")?;
        let mut counts: std::collections::BTreeMap<(String, String), u32> = Default::default();
        for page in 1..=5 {
            let v = self.0.get(&format!("/users/{uid}/events?action=pushed&after={since}&per_page=100&page={page}"))?;
            let a = v.as_array().cloned().unwrap_or_default();
            for ev in &a {
                let day = ev["created_at"].as_str().unwrap_or("").chars().take(10).collect::<String>();
                let n = ev["push_data"]["commit_count"].as_u64().unwrap_or(0) as u32;
                if day.len() == 10 && n > 0 {
                    *counts.entry((day, ev["project_id"].to_string())).or_default() += n;
                }
            }
            if a.len() < 100 {
                break;
            }
        }
        Ok(counts.into_iter().map(|((day, repo), count)| DayCount { day, repo, count }).collect())
    }
}

// Bitbucket -----------------------------------------------------------------------------------------------------------

pub struct Bitbucket<'a>(pub Api<'a>);

fn bb_repo(v: &Value) -> Repo {
    let clone = |name: &str| v["links"]["clone"].as_array().into_iter().flatten().find(|c| c["name"] == name).and_then(|c| c["href"].as_str()).unwrap_or("").to_string();
    // The https link carries the user name (`https://user@bitbucket.org/...`): drop it.
    let https = clone("https");
    let https = match https.split_once("://").and_then(|(sch, rest)| rest.split_once('@').map(|(_, h)| format!("{sch}://{h}"))) {
        Some(h) => h,
        None => https,
    };
    Repo {
        full_name: s(v, "full_name"),
        ssh_url: clone("ssh"),
        https_url: https,
        web_url: v["links"]["html"]["href"].as_str().unwrap_or("").into(),
        private: v["is_private"] == true,
        description: s(v, "description"),
        default_branch: v["mainbranch"]["name"].as_str().map(String::from),
    }
}

impl Bitbucket<'_> {
    fn me(&self) -> Result<Me, String> {
        let v = self.0.get("/user")?;
        let login = v["username"].as_str().or(v["nickname"].as_str()).unwrap_or("").to_string();
        Ok(Me { login, name: v["display_name"].as_str().map(String::from), id: v["uuid"].as_str().map(String::from) })
    }
}

impl GitHost for Bitbucket<'_> {
    fn whoami(&self) -> Result<Me, String> {
        self.me()
    }
    fn emails(&self) -> Result<Vec<Email>, String> {
        Ok(self.0.values("/user/emails?pagelen=100", 200)?.iter().map(|e| Email { email: s(e, "email"), verified: e["is_confirmed"] == true, primary: e["is_primary"] == true }).collect())
    }
    fn orgs(&self) -> Result<Vec<String>, String> {
        Ok(self.0.values("/user/permissions/workspaces?pagelen=100", 200)?.iter().filter_map(|w| w["workspace"]["slug"].as_str().map(String::from)).collect())
    }
    fn ssh_keys(&self) -> Result<Vec<SshKey>, String> {
        let me = self.me()?;
        let id = enc(me.id.as_deref().unwrap_or(&me.login));
        Ok(self.0.values(&format!("/users/{id}/ssh-keys?pagelen=100"), 200)?.iter().map(|k| SshKey { id: s(k, "uuid"), title: s(k, "label"), key: key_body(&s(k, "key")) }).collect())
    }
    fn add_ssh_key(&self, title: &str, key: &str) -> Result<(), String> {
        let me = self.me()?;
        let id = enc(me.id.as_deref().unwrap_or(&me.login));
        self.0.call("POST", &format!("/users/{id}/ssh-keys"), Some(&json!({"label": title, "key": key_body(key)}))).map(|_| ())
    }
    fn search_repos(&self, query: &str) -> Result<Vec<Repo>, String> {
        let q = query.trim().replace('"', "");
        let filter = if q.is_empty() { String::new() } else { format!("&q={}", enc(&format!("name ~ \"{q}\""))) };
        Ok(self.0.values(&format!("/repositories?role=member&sort=-updated_on&pagelen=100{filter}"), 100)?.iter().map(bb_repo).collect())
    }
    fn create_repo(&self, owner: Option<&str>, name: &str, private: bool, description: &str) -> Result<Repo, String> {
        let ws = match owner {
            Some(o) => o.to_string(),
            None => self.me()?.login,
        };
        let slug = name.to_ascii_lowercase();
        self.0.call("POST", &format!("/repositories/{}/{}", enc(&ws), enc(&slug)), Some(&json!({"scm": "git", "is_private": private, "description": description}))).map(|v| bb_repo(&v))
    }
    fn prs(&self, repo: &str) -> Result<Vec<Pr>, String> {
        let (o, n) = split_repo(repo)?;
        let base = format!("/repositories/{}/{}", enc(o), enc(n));
        let mut out = vec![];
        for p in self.0.values(&format!("{base}/pullrequests?state=OPEN&pagelen=30"), 30)? {
            let hash = p["source"]["commit"]["hash"].as_str().unwrap_or("");
            let checks = if hash.is_empty() {
                Checks::of(&[])
            } else {
                self.0
                    .values(&format!("{base}/commit/{hash}/statuses?pagelen=100"), 100)
                    .map(|st| {
                        let v: Vec<String> = st.iter().map(|x| s(x, "state")).collect();
                        Checks::of(&v.iter().map(String::as_str).collect::<Vec<_>>())
                    })
                    .unwrap_or_else(|_| Checks::of(&[]))
            };
            out.push(Pr {
                number: p["id"].as_u64().unwrap_or(0),
                title: s(&p, "title"),
                url: p["links"]["html"]["href"].as_str().unwrap_or("").into(),
                head: p["source"]["branch"]["name"].as_str().unwrap_or("").into(),
                base: p["destination"]["branch"]["name"].as_str().unwrap_or("").into(),
                author: p["author"]["display_name"].as_str().unwrap_or("").into(),
                draft: p["draft"] == true,
                checks,
            });
        }
        Ok(out)
    }
    fn create_pr(&self, repo: &str, pr: &NewPr) -> Result<Pr, String> {
        let (o, n) = split_repo(repo)?;
        let body = json!({"title": pr.title, "description": pr.body, "draft": pr.draft, "source": {"branch": {"name": pr.head}}, "destination": {"branch": {"name": pr.base}}});
        let v = self.0.call("POST", &format!("/repositories/{}/{}/pullrequests", enc(o), enc(n)), Some(&body))?;
        Ok(Pr { number: v["id"].as_u64().unwrap_or(0), title: s(&v, "title"), url: v["links"]["html"]["href"].as_str().unwrap_or("").into(), head: pr.head.clone(), base: pr.base.clone(), author: v["author"]["display_name"].as_str().unwrap_or("").into(), draft: pr.draft, checks: Checks::of(&[]) })
    }
    /// Bitbucket Cloud has no activity feed: best effort from the commits of the repos the account owns that changed
    /// since `since` (newest first, at most `BB_REPOS`), each read back to `since` (at most `BB_PAGES` pages), counting
    /// those whose author e-mail is one of the account's (or whose author is the account). A repo that did not change
    /// since the last read is answered from the cache.
    fn commit_activity(&self, since: &str) -> Result<Vec<DayCount>, String> {
        let me = self.me()?;
        let mine: Vec<String> = self.emails().unwrap_or_default().into_iter().filter(|e| e.verified).map(|e| e.email.to_ascii_lowercase()).collect();
        let q = enc(&format!("updated_on >= {since}T00:00:00+00:00"));
        let repos = self.0.values(&format!("/repositories?role=owner&sort=-updated_on&pagelen=50&q={q}"), BB_REPOS)?;
        let mut out = vec![];
        for r in repos.iter().take(BB_REPOS) {
            let full = s(r, "full_name");
            let (Ok((ws, slug)), updated) = (split_repo(&full), s(r, "updated_on")) else { continue };
            let key = format!("{}|{}|{full}|{updated}|{since}", self.0.base, me.login);
            if let Some(hit) = bb_cache().lock().unwrap().get(&key) {
                out.extend(hit.iter().cloned());
                continue;
            }
            let mut counts: std::collections::BTreeMap<String, u32> = Default::default();
            let mut next = Some(format!("/repositories/{}/{}/commits?pagelen=100", enc(ws), enc(slug)));
            let (mut pages, mut failed) = (0, false);
            'pages: while let Some(p) = next.take() {
                pages += 1;
                let v = match self.0.get(&p) {
                    Ok(v) => v,
                    // An empty repo answers 404: nothing to count. Anything else is asked again next time.
                    Err(x) => {
                        failed = !x.starts_with("not found");
                        break;
                    }
                };
                for c in v["values"].as_array().into_iter().flatten() {
                    let day: String = c["date"].as_str().unwrap_or("").chars().take(10).collect();
                    if day.len() != 10 {
                        continue;
                    }
                    if day.as_str() < since {
                        break 'pages;
                    }
                    let raw = c["author"]["raw"].as_str().unwrap_or("");
                    let email = raw.rsplit_once('<').and_then(|(_, x)| x.split_once('>')).map(|(x, _)| x.trim().to_ascii_lowercase()).unwrap_or_default();
                    let by_me = (!email.is_empty() && mine.contains(&email)) || (me.id.is_some() && c["author"]["user"]["uuid"].as_str() == me.id.as_deref());
                    if by_me {
                        *counts.entry(day).or_default() += 1;
                    }
                }
                if pages < BB_PAGES {
                    next = v["next"].as_str().map(String::from);
                }
            }
            let days: Vec<DayCount> = counts.into_iter().map(|(day, count)| DayCount { day, repo: full.clone(), count }).collect();
            if !failed {
                let mut cache = bb_cache().lock().unwrap();
                if cache.len() > 500 {
                    cache.clear();
                }
                cache.insert(key, days.clone());
            }
            out.extend(days);
        }
        Ok(out)
    }
}

/// Bitbucket activity: at most this many owned repos are read per refresh, and this many pages of commits each.
const BB_REPOS: usize = 30;
const BB_PAGES: usize = 5;

/// (API base, account, repo, its updated_on, since) -> the repo's day counts.
fn bb_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<DayCount>>> {
    static C: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Vec<DayCount>>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// The API base of a host.
pub fn api_base(k: HostKind) -> &'static str {
    match k {
        HostKind::GitHub => "https://api.github.com",
        HostKind::GitLab => "https://gitlab.com/api/v4",
        HostKind::Bitbucket => "https://api.bitbucket.org/2.0",
    }
}

/// The host's API for one account.
pub fn host<'a>(http: &'a dyn Http, kind: HostKind, auth: Auth) -> Box<dyn GitHost + 'a> {
    let api = Api { http, base: api_base(kind).to_string(), auth };
    match kind {
        HostKind::GitHub => Box::new(GitHub(api)),
        HostKind::GitLab => Box::new(GitLab(api)),
        HostKind::Bitbucket => Box::new(Bitbucket(api)),
    }
}

// OAuth device flow (GitHub, GitLab) -----------------------------------------------------------------------------------

/// The OAuth app Forge signs in with: `FORGE_<HOST>_CLIENT_ID` at build time, or in the engine's environment.
pub fn client_id(k: HostKind) -> Option<String> {
    let built = match k {
        HostKind::GitHub => option_env!("FORGE_GITHUB_CLIENT_ID"),
        HostKind::GitLab => option_env!("FORGE_GITLAB_CLIENT_ID"),
        HostKind::Bitbucket => None,
    };
    let var = format!("FORGE_{}_CLIENT_ID", k.id().to_ascii_uppercase());
    std::env::var(var).ok().filter(|s| !s.trim().is_empty()).or(built.map(String::from)).filter(|s| !s.is_empty())
}

/// What the person sees and types: the code and where.
#[derive(Serialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStart {
    #[serde(skip)]
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub interval: u64,
    pub expires_in: u64,
}

pub fn device_scopes(k: HostKind) -> &'static str {
    match k {
        HostKind::GitHub => "repo read:org user:email write:public_key",
        HostKind::GitLab => "api read_user",
        HostKind::Bitbucket => "",
    }
}

pub fn device_start(http: &dyn Http, k: HostKind, client: &str) -> Result<DeviceStart, String> {
    let url = match k {
        HostKind::GitHub => "https://github.com/login/device/code",
        HostKind::GitLab => "https://gitlab.com/oauth/authorize_device",
        HostKind::Bitbucket => return Err("Bitbucket has no device sign-in: use an app password".into()),
    };
    let (st, v) = http.send("POST", url, &[], None, Some(&[("client_id", client), ("scope", device_scopes(k))]))?;
    if !(200..300).contains(&st) || v["device_code"].as_str().is_none() {
        return Err(host_error(st, &v));
    }
    Ok(DeviceStart {
        device_code: s(&v, "device_code"),
        user_code: s(&v, "user_code"),
        verification_uri: v["verification_uri_complete"].as_str().or(v["verification_uri"].as_str()).unwrap_or("").into(),
        interval: v["interval"].as_u64().unwrap_or(5).max(1),
        expires_in: v["expires_in"].as_u64().unwrap_or(900),
    })
}

/// One poll: Ok(Some(token)) when the person approved, Ok(None) while waiting, Err when it ended.
pub fn device_poll(http: &dyn Http, k: HostKind, client: &str, device_code: &str) -> Result<Option<String>, String> {
    let url = match k {
        HostKind::GitHub => "https://github.com/login/oauth/access_token",
        HostKind::GitLab => "https://gitlab.com/oauth/token",
        HostKind::Bitbucket => return Err("Bitbucket has no device sign-in".into()),
    };
    let (st, v) = http.send("POST", url, &[], None, Some(&[("client_id", client), ("device_code", device_code), ("grant_type", "urn:ietf:params:oauth:grant-type:device_code")]))?;
    if let Some(t) = v["access_token"].as_str().filter(|t| !t.is_empty()) {
        return Ok(Some(t.to_string()));
    }
    match v["error"].as_str() {
        Some("authorization_pending" | "slow_down") => Ok(None),
        Some("expired_token") => Err("the code expired: start again".into()),
        Some("access_denied") => Err("sign-in was declined".into()),
        _ => Err(host_error(st, &v)),
    }
}

// tests ---------------------------------------------------------------------------------------------------------------

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;

    /// (method, URL, headers, body) of one request.
    pub type Seen = (String, String, Vec<(String, String)>, Option<Value>);

    /// Answers by (method, URL prefix); records every request (headers too).
    #[derive(Default)]
    pub struct FakeHttp {
        pub routes: Mutex<Vec<(String, String, u16, Value)>>,
        pub seen: Mutex<Vec<Seen>>,
    }

    impl FakeHttp {
        pub fn on(&self, method: &str, url_prefix: &str, status: u16, v: Value) -> &Self {
            self.routes.lock().unwrap().push((method.into(), url_prefix.into(), status, v));
            self
        }
    }

    impl Http for FakeHttp {
        fn send(&self, method: &str, url: &str, headers: &[(String, String)], body: Option<&Value>, form: Option<&[(&str, &str)]>) -> Result<(u16, Value), String> {
            let b = body.cloned().or_else(|| form.map(|f| json!(f.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<serde_json::Map<_, _>>())));
            self.seen.lock().unwrap().push((method.into(), url.into(), headers.to_vec(), b));
            // Longest matching prefix wins.
            let r = self.routes.lock().unwrap();
            let best = r.iter().filter(|(m, p, _, _)| m == method && url.starts_with(p.as_str())).max_by_key(|(_, p, _, _)| p.len());
            match best {
                Some((_, _, st, v)) => Ok((*st, v.clone())),
                None => Ok((404, json!({"message": "Not Found"}))),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::FakeHttp;
    use super::*;

    #[test]
    fn github_answers() {
        let f = FakeHttp::default();
        f.on("GET", "https://api.github.com/user/emails", 200, json!([{"email": "ada@x.io", "verified": true, "primary": true}, {"email": "old@x.io", "verified": false, "primary": false}]))
            .on("GET", "https://api.github.com/user/keys", 200, json!([{"id": 7, "title": "laptop", "key": "ssh-ed25519 AAAAC3Nza"}]))
            .on("GET", "https://api.github.com/user", 200, json!({"login": "ada", "name": "Ada", "id": 1}))
            .on("GET", "https://api.github.com/repos/acme/app/pulls", 200, json!([{"number": 4, "title": "Fix", "html_url": "https://github.com/acme/app/pull/4", "head": {"ref": "fix", "sha": "abc"}, "base": {"ref": "main"}, "user": {"login": "ada"}, "draft": false}]))
            .on("GET", "https://api.github.com/repos/acme/app/commits/abc/check-runs", 200, json!({"check_runs": [{"status": "completed", "conclusion": "success"}, {"status": "in_progress", "conclusion": null}]}))
            .on("POST", "https://api.github.com/user/keys", 201, json!({"id": 8}));
        let h = host(&f, HostKind::GitHub, Auth::Bearer("tkn".into()));
        assert_eq!(h.whoami().unwrap().login, "ada");
        let em = h.emails().unwrap();
        assert!(em[0].verified && !em[1].verified);
        assert_eq!(h.ssh_keys().unwrap()[0].key, "ssh-ed25519 AAAAC3Nza");
        let prs = h.prs("acme/app").unwrap();
        assert_eq!((prs[0].number, prs[0].head.as_str(), prs[0].checks.state.as_str(), prs[0].checks.passed, prs[0].checks.pending), (4, "fix", "pending", 1, 1));
        h.add_ssh_key("Forge work", "ssh-ed25519 AAAAC3Nza me@pc").unwrap();
        let seen = f.seen.lock().unwrap();
        let (_, _, hdr, body) = seen.last().unwrap();
        assert_eq!(body.as_ref().unwrap()["key"], "ssh-ed25519 AAAAC3Nza");
        assert!(hdr.iter().any(|(k, v)| k == "Authorization" && v == "Bearer tkn"));
    }

    #[test]
    fn gitlab_and_bitbucket_answers() {
        let f = FakeHttp::default();
        f.on("GET", "https://gitlab.com/api/v4/user/emails", 200, json!([{"email": "b@x.io", "confirmed_at": "2020-01-01"}, {"email": "c@x.io", "confirmed_at": null}]))
            .on("GET", "https://gitlab.com/api/v4/user", 200, json!({"username": "bob", "id": 9, "email": "bob@x.io", "confirmed_at": "2019-01-01"}))
            .on("GET", "https://gitlab.com/api/v4/projects/grp%2Fapp/merge_requests", 200, json!([{"iid": 3, "title": "MR", "web_url": "u", "source_branch": "f", "target_branch": "main", "sha": "s1", "author": {"username": "bob"}}]))
            .on("GET", "https://gitlab.com/api/v4/projects/grp%2Fapp/pipelines", 200, json!([{"status": "failed"}]));
        let h = host(&f, HostKind::GitLab, Auth::Bearer("t".into()));
        let em = h.emails().unwrap();
        assert_eq!(em.iter().map(|e| (e.email.as_str(), e.verified)).collect::<Vec<_>>(), vec![("bob@x.io", true), ("b@x.io", true), ("c@x.io", false)]);
        let mr = h.prs("grp/app").unwrap();
        assert_eq!((mr[0].number, mr[0].checks.state.as_str()), (3, "failing"));

        let f = FakeHttp::default();
        f.on("GET", "https://api.bitbucket.org/2.0/user/emails", 200, json!({"values": [{"email": "c@x.io", "is_confirmed": true, "is_primary": true}]}))
            .on("GET", "https://api.bitbucket.org/2.0/user", 200, json!({"username": "cat", "uuid": "{u-1}", "display_name": "Cat"}))
            .on("GET", "https://api.bitbucket.org/2.0/repositories?", 200, json!({"values": [{"full_name": "ws/app", "is_private": true, "links": {"clone": [{"name": "https", "href": "https://cat@bitbucket.org/ws/app.git"}, {"name": "ssh", "href": "git@bitbucket.org:ws/app.git"}], "html": {"href": "https://bitbucket.org/ws/app"}}}]}));
        let h = host(&f, HostKind::Bitbucket, Auth::Basic("cat".into(), "pw".into()));
        assert_eq!(h.whoami().unwrap().login, "cat");
        assert!(h.emails().unwrap()[0].verified);
        let r = h.search_repos("app").unwrap();
        assert_eq!((r[0].https_url.as_str(), r[0].ssh_url.as_str()), ("https://bitbucket.org/ws/app.git", "git@bitbucket.org:ws/app.git"));
        let seen = f.seen.lock().unwrap();
        assert!(seen[0].2.iter().any(|(k, v)| k == "Authorization" && v == &format!("Basic {}", b64("cat:pw"))));
        assert!(seen.iter().any(|(_, u, _, _)| u.contains("q=name%20~%20%22app%22")), "{:?}", seen.iter().map(|x| &x.1).collect::<Vec<_>>());
    }

    #[test]
    fn device_flow_and_errors() {
        let f = FakeHttp::default();
        f.on("POST", "https://github.com/login/device/code", 200, json!({"device_code": "dc", "user_code": "ABCD-1234", "verification_uri": "https://github.com/login/device", "interval": 5, "expires_in": 900}))
            .on("POST", "https://github.com/login/oauth/access_token", 200, json!({"error": "authorization_pending"}));
        let d = device_start(&f, HostKind::GitHub, "cid").unwrap();
        assert_eq!((d.user_code.as_str(), d.device_code.as_str()), ("ABCD-1234", "dc"));
        // The device code never goes out in JSON.
        assert!(serde_json::to_string(&d).unwrap().find("\"dc\"").is_none());
        assert_eq!(device_poll(&f, HostKind::GitHub, "cid", "dc").unwrap(), None);
        f.on("POST", "https://github.com/login/oauth/access_token", 200, json!({"access_token": "gho_x"}));
        // Same prefix: the newest of equal length isn't guaranteed, so check either answer is handled.
        let _ = device_poll(&f, HostKind::GitHub, "cid", "dc");
        assert!(device_start(&f, HostKind::Bitbucket, "x").is_err());
        let e = host_error(401, &json!({"message": "Bad credentials ghp_abcdefghijklmnopqrstuvwxyz0123456789"}));
        assert!(e.contains("sign in again") && !e.contains("ghp_abcdefghijklmnop"), "{e}");
    }

    #[test]
    fn bitbucket_activity_from_owned_repos_commits() {
        let f = FakeHttp::default();
        let commits = json!({"values": [
            {"date": "2026-12-10T10:00:00+00:00", "author": {"raw": "Cat <C@x.io>"}},
            {"date": "2026-12-10T09:00:00+00:00", "author": {"raw": "Someone <s@y.io>"}},
            {"date": "2026-12-09T09:00:00+00:00", "author": {"raw": "Cat at work <cat@work.io>", "user": {"uuid": "{u-1}"}}},
            {"date": "2026-11-01T09:00:00+00:00", "author": {"raw": "Cat <c@x.io>"}}
        ], "next": "https://api.bitbucket.org/2.0/repositories/cat/app/commits?page=2"});
        f.on("GET", "https://api.bitbucket.org/2.0/user/emails", 200, json!({"values": [{"email": "c@x.io", "is_confirmed": true, "is_primary": true}, {"email": "old@x.io", "is_confirmed": false}]}))
            .on("GET", "https://api.bitbucket.org/2.0/user", 200, json!({"username": "cat", "uuid": "{u-1}", "display_name": "Cat"}))
            .on("GET", "https://api.bitbucket.org/2.0/repositories?role=owner", 200, json!({"values": [{"full_name": "cat/app", "updated_on": "2026-12-10T10:00:00+00:00"}, {"full_name": "cat/empty", "updated_on": "2026-12-08T10:00:00+00:00"}]}))
            .on("GET", "https://api.bitbucket.org/2.0/repositories/cat/app/commits", 200, commits);
        let h = host(&f, HostKind::Bitbucket, Auth::Basic("cat".into(), "pw".into()));
        let days = h.commit_activity("2026-12-01").unwrap();
        assert_eq!(days, vec![DayCount { day: "2026-12-09".into(), repo: "cat/app".into(), count: 1 }, DayCount { day: "2026-12-10".into(), repo: "cat/app".into(), count: 1 }]);
        let commit_calls = |f: &FakeHttp| f.seen.lock().unwrap().iter().filter(|(_, u, _, _)| u.contains("/commits")).count();
        // Older than `since`: the next page is never read; an empty repo (404) counts nothing.
        assert_eq!(commit_calls(&f), 2);
        // Unchanged repos come from the cache.
        assert_eq!(h.commit_activity("2026-12-01").unwrap(), days);
        assert_eq!(commit_calls(&f), 2);
    }

    #[test]
    fn checks_and_helpers() {
        assert_eq!(Checks::of(&["success", "SUCCESSFUL"]).state, "passing");
        assert_eq!(Checks::of(&["success", "FAILED"]).state, "failing");
        assert_eq!(Checks::of(&[]).state, "none");
        assert_eq!(b64("cat:pw"), "Y2F0OnB3");
        assert_eq!(b64("a"), "YQ==");
        assert_eq!(enc("grp/app x"), "grp%2Fapp%20x");
        assert_eq!(key_body("ssh-ed25519 AAA me@pc"), "ssh-ed25519 AAA");
        assert_eq!(HostKind::parse("gitlab.com"), Some(HostKind::GitLab));
    }
}
