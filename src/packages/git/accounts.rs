//! Signed-in accounts on GitHub, GitLab and Bitbucket. The token lives only in Forge's sealed vault (owner
//! `package:git`, environment `accounts`, one name per account); the `git_accounts` table keeps the account's name,
//! that vault name and what the host last said (verified e-mails, orgs, public keys). Profiles are checked against
//! them: valid / key missing / key not on the account / e-mail not verified; "Fix" adds the key through the API.

use super::hosts::{self, Auth, DeviceStart, Email, GitHost, HostKind, Http, SshKey};
use crate::engine::Engine;
use crate::ext::git::rules::{self, Profile};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;

pub const VAULT_OWNER: &str = "package:git";
pub const VAULT_ENV: &str = "accounts";

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS git_accounts (
  id TEXT PRIMARY KEY,
  host TEXT NOT NULL,
  login TEXT NOT NULL,
  name TEXT,
  kind TEXT NOT NULL DEFAULT 'token',
  secret TEXT NOT NULL,
  host_id TEXT,
  emails TEXT NOT NULL DEFAULT '[]',
  orgs TEXT NOT NULL DEFAULT '[]',
  keys TEXT NOT NULL DEFAULT '[]',
  checked_at INTEGER,
  error TEXT,
  created_at INTEGER NOT NULL
);
";

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    /// `github:ada`
    pub id: String,
    pub host: String,
    pub login: String,
    pub name: Option<String>,
    /// oauth | token | app-password | cli
    pub kind: String,
    /// The vault name holding its token (never the token).
    pub secret: String,
    pub emails: Vec<Email>,
    pub orgs: Vec<String>,
    pub keys: Vec<SshKey>,
    pub checked_at: Option<i64>,
    pub error: Option<String>,
}

impl Account {
    pub fn kind_of_host(&self) -> Option<HostKind> {
        HostKind::parse(&self.host)
    }
    pub fn verified(&self, email: &str) -> bool {
        self.emails.iter().any(|e| e.verified && e.email.eq_ignore_ascii_case(email.trim()))
    }
    pub fn has_key(&self, public_key: &str) -> bool {
        let b = hosts::key_body(public_key);
        self.keys.iter().any(|k| k.key == b)
    }
}

/// `GIT_GITHUB_ADA`: the account's vault name.
pub fn secret_name(host: HostKind, login: &str) -> String {
    let l: String = login.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect();
    format!("GIT_{}_{}", host.id().to_ascii_uppercase(), l)
}

fn row(r: &rusqlite::Row) -> rusqlite::Result<Account> {
    let j = |i: usize| -> rusqlite::Result<String> { r.get(i) };
    Ok(Account {
        id: r.get(0)?,
        host: r.get(1)?,
        login: r.get(2)?,
        name: r.get(3)?,
        kind: r.get(4)?,
        secret: r.get(5)?,
        emails: serde_json::from_str(&j(6)?).unwrap_or_default(),
        orgs: serde_json::from_str(&j(7)?).unwrap_or_default(),
        keys: serde_json::from_str(&j(8)?).unwrap_or_default(),
        checked_at: r.get(9)?,
        error: r.get(10)?,
    })
}

pub fn list(e: &Engine) -> Vec<Account> {
    e.store
        .with(|c| {
            let mut st = c.prepare("SELECT id, host, login, name, kind, secret, emails, orgs, keys, checked_at, error FROM git_accounts ORDER BY host, login")?;
            st.query_map([], row)?.collect()
        })
        .unwrap_or_default()
}

pub fn get(e: &Engine, id: &str) -> Result<Account, String> {
    list(e).into_iter().find(|a| a.id == id || a.login == id).ok_or_else(|| format!("no signed-in account `{id}` (git_accounts lists them)"))
}

/// How requests of this account prove who it is (the token from the vault).
pub fn auth(e: &Engine, a: &Account) -> Result<Auth, String> {
    let token = e.vault.values(VAULT_OWNER, VAULT_ENV)?.remove(&a.secret).ok_or_else(|| format!("the token of {} is not in the vault any more: sign in again", a.id))?;
    Ok(if a.kind == "app-password" { Auth::Basic(a.login.clone(), token) } else { Auth::Bearer(token) })
}

/// Runs `f` with the account's host API.
pub fn with_host<T>(e: &Engine, http: &dyn Http, a: &Account, f: impl FnOnce(&dyn GitHost) -> Result<T, String>) -> Result<T, String> {
    let k = a.kind_of_host().ok_or_else(|| format!("unknown host {}", a.host))?;
    let h = hosts::host(http, k, auth(e, a)?);
    f(h.as_ref())
}

/// Signs in with a token (or, Bitbucket, a user name and app password): checks it with the host, keeps it in the
/// vault, records the account and what the host says about it.
pub fn add(e: &Engine, http: &dyn Http, host: HostKind, token: &str, username: Option<&str>, kind: &str) -> Result<Account, String> {
    let token = token.trim();
    if token.is_empty() || token.contains(char::is_whitespace) {
        return Err("the token is empty or has spaces".into());
    }
    let auth = match (host, username.map(str::trim).filter(|u| !u.is_empty())) {
        (HostKind::Bitbucket, Some(u)) => Auth::Basic(u.to_string(), token.to_string()),
        (HostKind::Bitbucket, None) if kind == "app-password" => return Err("Bitbucket app passwords need your Bitbucket user name too".into()),
        _ => Auth::Bearer(token.to_string()),
    };
    let kind = if matches!(auth, Auth::Basic(..)) { "app-password" } else { kind };
    let me = hosts::host(http, host, auth).whoami()?;
    if me.login.is_empty() {
        return Err(format!("{} did not say which account this is", host.title()));
    }
    let login = if kind == "app-password" { username.unwrap_or(&me.login).trim().to_string() } else { me.login.clone() };
    let secret = secret_name(host, &login);
    e.vault.set(VAULT_OWNER, VAULT_ENV, &secret, token)?;
    let id = format!("{}:{}", host.id(), login);
    e.store.with(|c| {
        c.execute(
            "INSERT INTO git_accounts(id, host, login, name, kind, secret, host_id, created_at) VALUES(?,?,?,?,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET name=excluded.name, kind=excluded.kind, secret=excluded.secret, host_id=excluded.host_id, error=NULL",
            rusqlite::params![id, host.id(), login, me.name, kind, secret, me.id, crate::store::now()],
        )
    })?;
    e.store.add_event("git.account-added", None, Some(&format!("git-account:{id}")), &format!("Signed in to {} as {login}", host.title()));
    e.bump();
    refresh(e, http, &id)
}

/// Asks the host again: e-mails, orgs, keys. A failure is kept on the account (shown) and returned.
pub fn refresh(e: &Engine, http: &dyn Http, id: &str) -> Result<Account, String> {
    let a = get(e, id)?;
    let r = with_host(e, http, &a, |h| Ok((h.emails()?, h.orgs().unwrap_or_default(), h.ssh_keys()?)));
    let now = crate::store::now();
    match r {
        Ok((em, orgs, keys)) => {
            e.store.with(|c| {
                c.execute(
                    "UPDATE git_accounts SET emails=?, orgs=?, keys=?, checked_at=?, error=NULL WHERE id=?",
                    rusqlite::params![serde_json::to_string(&em).unwrap_or_default(), serde_json::to_string(&orgs).unwrap_or_default(), serde_json::to_string(&keys).unwrap_or_default(), now, a.id],
                )
            })?;
            get(e, &a.id)
        }
        Err(x) => {
            let _ = e.store.with(|c| c.execute("UPDATE git_accounts SET checked_at=?, error=? WHERE id=?", rusqlite::params![now, x, a.id]));
            Err(x)
        }
    }
}

pub fn remove(e: &Engine, id: &str) -> Result<Value, String> {
    let a = get(e, id)?;
    e.store.with(|c| c.execute("DELETE FROM git_accounts WHERE id=?", [&a.id]))?;
    let _ = e.vault.remove(VAULT_OWNER, VAULT_ENV, &a.secret);
    e.store.add_event("git.account-removed", None, Some(&format!("git-account:{}", a.id)), &format!("Signed out of {} ({})", a.host, a.login));
    e.bump();
    Ok(json!({"ok": true}))
}

// device sign-in -----------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Pending {
    pub id: String,
    pub host: String,
    #[serde(flatten)]
    pub start: DeviceStart,
    /// waiting | done | failed
    pub state: String,
    pub account: Option<String>,
    pub error: Option<String>,
}

static PENDING: Mutex<Option<HashMap<String, Pending>>> = Mutex::new(None);

fn pending_put(p: Pending) {
    PENDING.lock().unwrap().get_or_insert_with(HashMap::new).insert(p.id.clone(), p);
}

pub fn pending(id: &str) -> Option<Pending> {
    PENDING.lock().unwrap().as_ref().and_then(|m| m.get(id).cloned())
}

/// Starts a device sign-in: the code the person types at the host. A thread polls until it ends (tests poll
/// themselves with `device_step`).
pub fn device_begin(e: &Engine, http: &'static dyn Http, host: HostKind, spawn: bool) -> Result<Pending, String> {
    let client = hosts::client_id(host).ok_or_else(|| {
        format!("Forge has no {} sign-in app configured in this build: sign in with a token instead (Forge > Git > Accounts), or import the account from the {} CLI", host.title(), if host == HostKind::GitHub { "gh" } else { "glab" })
    })?;
    let start = hosts::device_start(http, host, &client)?;
    let id = crate::vault::hex(&crate::vault::random_bytes::<6>());
    let p = Pending { id: id.clone(), host: host.id().into(), start, state: "waiting".into(), account: None, error: None };
    pending_put(p.clone());
    if spawn {
        let e = e.clone();
        std::thread::spawn(move || {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(p.start.expires_in.min(1800));
            let mut wait = p.start.interval;
            while std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_secs(wait));
                match device_step(&e, http, &id, &client) {
                    Ok(true) => return,
                    Ok(false) => {}
                    Err(_) => return,
                }
                wait = wait.max(5);
            }
            if let Some(mut p) = pending(&id).filter(|p| p.state == "waiting") {
                p.state = "failed".into();
                p.error = Some("the code expired: start again".into());
                pending_put(p);
            }
        });
    }
    Ok(p)
}

/// One poll of a pending sign-in. Ok(true) when it ended (signed in).
pub fn device_step(e: &Engine, http: &dyn Http, id: &str, client: &str) -> Result<bool, String> {
    let mut p = pending(id).ok_or("no such sign-in")?;
    if p.state != "waiting" {
        return Ok(p.state == "done");
    }
    let host = HostKind::parse(&p.host).ok_or("bad host")?;
    match hosts::device_poll(http, host, client, &p.start.device_code) {
        Ok(None) => Ok(false),
        Ok(Some(token)) => match add(e, http, host, &token, None, "oauth") {
            Ok(a) => {
                p.state = "done".into();
                p.account = Some(a.id);
                pending_put(p);
                Ok(true)
            }
            Err(x) => {
                p.state = "failed".into();
                p.error = Some(x.clone());
                pending_put(p);
                Err(x)
            }
        },
        Err(x) => {
            p.state = "failed".into();
            p.error = Some(x.clone());
            pending_put(p);
            Err(x)
        }
    }
}

/// The token a host's CLI is signed in with (`gh auth token`, `glab config get token`): imported into the vault so
/// Forge works without the CLI from then on.
pub fn cli_token(host: HostKind, user: Option<&str>) -> Result<String, String> {
    let (bin, args): (&str, Vec<String>) = match host {
        HostKind::GitHub => {
            let mut a = crate::ext::git::sv(&["auth", "token", "--hostname", "github.com"]);
            if let Some(u) = user.filter(|u| rules::valid_owner(u)) {
                a.extend(crate::ext::git::sv(&["--user", u]));
            }
            ("gh", a)
        }
        HostKind::GitLab => ("glab", crate::ext::git::sv(&["config", "get", "token", "--host", "gitlab.com"])),
        HostKind::Bitbucket => return Err("Bitbucket has no CLI sign-in to import: use an app password".into()),
    };
    let r = crate::ext::git::run(bin, &args, None, &[], 20)?;
    let t = r.out.trim().to_string();
    if !r.ok() || t.is_empty() || t.contains(char::is_whitespace) {
        return Err(format!("{bin} is not signed in to {}", host.hostname()));
    }
    Ok(t)
}

// profiles against accounts --------------------------------------------------------------------------------------------

/// One profile's state on one host.
#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Validity {
    pub profile: String,
    pub host: String,
    /// valid | key-missing | no-account | key-not-on-account | email-not-verified | unknown
    pub state: String,
    pub account: Option<String>,
    pub detail: String,
    /// "Fix" can add the SSH key through the API.
    pub fixable: bool,
}

/// The signed-in account a profile uses on a host: its gh account by name, else the one with its e-mail, else the
/// only one on that host.
pub fn account_for<'a>(p: &Profile, host: HostKind, accounts: &'a [Account]) -> Option<&'a Account> {
    let on: Vec<&Account> = accounts.iter().filter(|a| a.host == host.id()).collect();
    on.iter()
        .find(|a| host == HostKind::GitHub && p.gh_account.as_deref().is_some_and(|g| g.eq_ignore_ascii_case(&a.login)))
        .or_else(|| on.iter().find(|a| a.emails.iter().any(|m| m.email.eq_ignore_ascii_case(&p.author_email))))
        .or_else(|| (on.len() == 1).then(|| &on[0]))
        .copied()
}

/// Every profile on every host it names (github.com when none): `public_key` reads a profile's `.pub`.
pub fn validity(profiles: &[Profile], accounts: &[Account], public_key: &dyn Fn(&Profile) -> Option<String>) -> Vec<Validity> {
    let mut out = vec![];
    for p in profiles {
        let hosts: Vec<String> = if p.hosts.is_empty() { vec!["github.com".into()] } else { p.hosts.iter().map(|h| h.hostname.clone()).collect() };
        let pk = public_key(p);
        for hn in hosts {
            let v = |state: &str, account: Option<&Account>, detail: String, fixable: bool| Validity { profile: p.name.clone(), host: hn.clone(), state: state.into(), account: account.map(|a| a.id.clone()), detail, fixable };
            let Some(kind) = HostKind::parse(&hn) else {
                out.push(v("unknown", None, format!("{hn} is not GitHub, GitLab or Bitbucket: Forge can't check it"), false));
                continue;
            };
            let Some(pk) = pk.as_ref() else {
                out.push(v("key-missing", None, format!("no SSH key at {}: make one on the Git page", p.key_path), false));
                continue;
            };
            let Some(a) = account_for(p, kind, accounts) else {
                out.push(v("no-account", None, format!("sign in to {} to check this profile", kind.title()), false));
                continue;
            };
            if a.error.is_some() && a.checked_at.is_some() && a.keys.is_empty() && a.emails.is_empty() {
                out.push(v("unknown", Some(a), a.error.clone().unwrap_or_default(), false));
            } else if !a.has_key(pk) {
                out.push(v("key-not-on-account", Some(a), format!("{} is not on {}'s {} account", p.key_path, a.login, kind.title()), true));
            } else if !p.author_email.is_empty() && !a.verified(&p.author_email) {
                out.push(v("email-not-verified", Some(a), format!("{} is not a verified e-mail of {} on {}: commits won't be linked to the account", p.author_email, a.login, kind.title()), false));
            } else {
                out.push(v("valid", Some(a), format!("signs in and commits as {}", a.login), false));
            }
        }
    }
    out
}

/// "Fix": adds the profile's public key to its account on that host.
pub fn fix_key(e: &Engine, http: &dyn Http, p: &Profile, public_key: &str, host: HostKind) -> Result<Value, String> {
    let accounts = list(e);
    let a = account_for(p, host, &accounts).ok_or_else(|| format!("sign in to {} first", host.title()))?.clone();
    if a.has_key(public_key) {
        return Ok(json!({"ok": true, "already": true}));
    }
    let machine = super::machine_name();
    let title = format!("Forge: {} on {machine}", p.name);
    with_host(e, http, &a, |h| h.add_ssh_key(&title, public_key))?;
    let _ = refresh(e, http, &a.id);
    e.store.add_event("git.key-added", None, Some(&format!("git-profile:{}", p.name)), &format!("SSH key of profile {} added to {} ({})", p.name, a.login, host.title()));
    e.bump();
    Ok(json!({"ok": true, "account": a.id, "title": title}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ext::git::rules::Host;

    fn acct(host: &str, login: &str, emails: &[(&str, bool)], keys: &[&str]) -> Account {
        Account {
            id: format!("{host}:{login}"),
            host: host.into(),
            login: login.into(),
            name: None,
            kind: "token".into(),
            secret: secret_name(HostKind::parse(host).unwrap(), login),
            emails: emails.iter().map(|(e, v)| Email { email: e.to_string(), verified: *v, primary: false }).collect(),
            orgs: vec![],
            keys: keys.iter().map(|k| SshKey { id: "1".into(), title: "t".into(), key: k.to_string() }).collect(),
            checked_at: Some(1),
            error: None,
        }
    }

    #[test]
    fn profile_states() {
        let prof = |name: &str, mail: &str, host: &str| Profile { name: name.into(), author_email: mail.into(), key_path: format!("~/.ssh/id_{name}"), hosts: vec![Host::of(host)], ..Default::default() };
        let profiles = vec![prof("work", "ada@acme.io", "github.com"), prof("home", "ada@home.io", "github.com"), prof("lab", "ada@lab.io", "gitlab.com"), prof("nokey", "x@y.z", "github.com"), prof("bb", "ada@bb.io", "bitbucket.org")];
        let accounts = vec![
            acct("github", "ada-work", &[("ada@acme.io", true)], &["ssh-ed25519 WORK"]),
            acct("github", "ada", &[("ada@home.io", false)], &["ssh-ed25519 HOME"]),
            acct("gitlab", "ada", &[("ada@lab.io", true)], &[]),
        ];
        let pk = |p: &Profile| match p.name.as_str() {
            "work" => Some("ssh-ed25519 WORK ada@pc".to_string()),
            "home" => Some("ssh-ed25519 HOME".to_string()),
            "lab" | "bb" => Some("ssh-ed25519 LAB".to_string()),
            _ => None,
        };
        let v = validity(&profiles, &accounts, &pk);
        let st: Vec<(&str, &str, bool)> = v.iter().map(|x| (x.profile.as_str(), x.state.as_str(), x.fixable)).collect();
        assert_eq!(st, vec![("work", "valid", false), ("home", "email-not-verified", false), ("lab", "key-not-on-account", true), ("nokey", "key-missing", false), ("bb", "no-account", false)]);
        assert_eq!(v[0].account.as_deref(), Some("github:ada-work"));
        assert_eq!(secret_name(HostKind::GitHub, "ada-work"), "GIT_GITHUB_ADA_WORK");
    }

    #[test]
    fn sign_in_keeps_the_token_in_the_vault_only() {
        use super::super::hosts::fake::FakeHttp;
        let tmp = std::env::temp_dir().join(format!("forge-gitacct-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::packages::install(&e, "git", None).unwrap();
        let f = FakeHttp::default();
        f.on("GET", "https://api.github.com/user", 200, json!({"login": "ada", "id": 1}))
            .on("GET", "https://api.github.com/user/emails", 200, json!([{"email": "ada@x.io", "verified": true, "primary": true}]))
            .on("GET", "https://api.github.com/user/orgs", 200, json!([{"login": "acme"}]))
            .on("GET", "https://api.github.com/user/keys", 200, json!([]))
            .on("POST", "https://api.github.com/user/keys", 201, json!({}));
        let a = add(&e, &f, HostKind::GitHub, "gho_TestTokenValue123456789", None, "token").unwrap();
        assert_eq!((a.id.as_str(), a.orgs.clone(), a.verified("ADA@x.io")), ("github:ada", vec!["acme".to_string()], true));
        // The table holds the vault name, never the token.
        let raw: String = e.store.with(|c| c.query_row("SELECT secret || emails || keys FROM git_accounts", [], |r| r.get(0))).unwrap();
        assert!(!raw.contains("gho_TestTokenValue"), "{raw}");
        assert_eq!(e.vault.values(VAULT_OWNER, VAULT_ENV).unwrap().get("GIT_GITHUB_ADA").map(String::as_str), Some("gho_TestTokenValue123456789"));
        // Fix adds the key with the token from the vault.
        let p = Profile { name: "home".into(), author_email: "ada@x.io".into(), hosts: vec![Host::of("github.com")], ..Default::default() };
        fix_key(&e, &f, &p, "ssh-ed25519 AAAAKEY ada@pc", HostKind::GitHub).unwrap();
        let seen = f.seen.lock().unwrap();
        let post = seen.iter().find(|(m, _, _, _)| m == "POST").unwrap();
        assert_eq!(post.3.as_ref().unwrap()["key"], "ssh-ed25519 AAAAKEY");
        assert!(post.2.iter().any(|(k, v)| k == "Authorization" && v == "Bearer gho_TestTokenValue123456789"));
        drop(seen);
        remove(&e, "github:ada").unwrap();
        assert!(e.vault.values(VAULT_OWNER, VAULT_ENV).unwrap().is_empty());
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
