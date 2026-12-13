//! Workspaces: named views of Forge ("work", "personal", "client X"). Each picks the sidebar features it shows, the
//! projects it holds (picked by hand, plus every project inside its own project folders), a fixed git identity
//! (name, email, SSH key) used by its projects, and a default environment. One is active at a time; none active means
//! everything, as before. As many as the user wants.

use crate::engine::{Engine, R};
use crate::store::{self, Project};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

pub const SCHEMA: &str = "
CREATE TABLE workspaces (id TEXT PRIMARY KEY, name TEXT NOT NULL, config TEXT NOT NULL DEFAULT '{}', created_at INTEGER NOT NULL);
";

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct GitIdentity {
    pub name: String,
    pub email: String,
    /// Private key path for git over SSH (optional).
    pub ssh_key: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    /// Sidebar features shown (lower-case page names). None = all of them.
    pub features: Option<Vec<String>>,
    /// Projects picked by hand.
    pub projects: Vec<String>,
    /// This workspace's project folders: projects inside them belong to it, and new folders there are imported.
    pub folders: BTreeMap<String, String>,
    pub git: Option<GitIdentity>,
    /// Environment Start uses for its projects when none is given.
    pub env: Option<String>,
}

impl Workspace {
    pub fn contains(&self, p: &Project) -> bool {
        self.projects.contains(&p.id)
            || self.folders.values().any(|f| {
                let root = crate::platform::native_path(f).to_string_lossy().replace('\\', "/");
                let root = root.trim_end_matches('/');
                !root.is_empty() && (p.path == root || p.path.starts_with(&format!("{root}/")))
            })
    }
}

/// Env a workspace's git identity gives a process: commits and pushes made by dev tools use it.
pub fn git_env(g: &GitIdentity) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    if !g.name.is_empty() {
        m.insert("GIT_AUTHOR_NAME".into(), g.name.clone());
        m.insert("GIT_COMMITTER_NAME".into(), g.name.clone());
    }
    if !g.email.is_empty() {
        m.insert("GIT_AUTHOR_EMAIL".into(), g.email.clone());
        m.insert("GIT_COMMITTER_EMAIL".into(), g.email.clone());
    }
    if let Some(k) = g.ssh_key.as_deref().filter(|k| !k.is_empty()) {
        m.insert("GIT_SSH_COMMAND".into(), ssh_command(k));
    }
    m
}

fn ssh_command(key: &str) -> String {
    let k = crate::platform::native_path(key).to_string_lossy().replace('\\', "/");
    format!("ssh -i \"{k}\" -o IdentitiesOnly=yes")
}

fn row(id: String, name: String, config: String) -> Workspace {
    let mut w: Workspace = serde_json::from_str(&config).unwrap_or_default();
    w.id = id;
    w.name = name;
    w
}

impl Engine {
    pub fn workspaces(&self) -> Vec<Workspace> {
        self.store
            .with(|c| {
                let mut st = c.prepare("SELECT id, name, config FROM workspaces ORDER BY created_at")?;
                st.query_map([], |r| Ok(row(r.get(0)?, r.get(1)?, r.get(2)?)))?.collect()
            })
            .unwrap_or_default()
    }

    pub fn workspace(&self, id: &str) -> Option<Workspace> {
        self.store
            .with(|c| {
                c.query_row("SELECT id, name, config FROM workspaces WHERE id=?", [id], |r| Ok(row(r.get(0)?, r.get(1)?, r.get(2)?)))
                    .optional()
            })
            .ok()
            .flatten()
    }

    /// Create (empty id) or update. Returns the saved workspace.
    pub fn save_workspace(&self, mut w: Workspace) -> R<Workspace> {
        w.name = w.name.trim().to_string();
        if w.name.is_empty() {
            return Err("a workspace needs a name".into());
        }
        if let Some(g) = &w.git
            && !g.email.is_empty()
            && !g.email.contains('@')
        {
            return Err(format!("`{}` is not an email address", g.email));
        }
        if w.id.is_empty() {
            let base = store::slug(&w.name);
            let base = if base.is_empty() { "workspace".to_string() } else { base };
            w.id = base.clone();
            let mut n = 2;
            while self.workspace(&w.id).is_some() {
                w.id = format!("{base}-{n}");
                n += 1;
            }
        }
        let mut cfg = serde_json::to_value(&w).map_err(|e| e.to_string())?;
        if let Some(o) = cfg.as_object_mut() {
            o.remove("id");
            o.remove("name");
        }
        self.store.with(|c| {
            c.execute(
                "INSERT INTO workspaces(id,name,config,created_at) VALUES(?,?,?,?)
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name, config=excluded.config",
                params![w.id, w.name, cfg.to_string(), store::now()],
            )
        })?;
        self.store.add_event("workspace.saved", None, Some(&w.id), &format!("workspace {} saved", w.name));
        self.bump();
        Ok(w)
    }

    pub fn delete_workspace(&self, id: &str) -> R<()> {
        self.store.with(|c| c.execute("DELETE FROM workspaces WHERE id=?", [id]))?;
        if self.active_workspace().is_none_or(|w| w.id == id) {
            self.store.set_setting("activeWorkspace", &Value::Null)?;
        }
        self.bump();
        Ok(())
    }

    pub fn active_workspace(&self) -> Option<Workspace> {
        let id = self.store.setting("activeWorkspace")?.as_str()?.to_string();
        self.workspace(&id)
    }

    pub fn set_active_workspace(&self, id: Option<&str>) -> R<()> {
        if let Some(i) = id
            && self.workspace(i).is_none()
        {
            return Err(format!("no workspace `{i}`"));
        }
        self.store.set_setting("activeWorkspace", &id.map(|x| json!(x)).unwrap_or(Value::Null))?;
        self.store.add_event("workspace.switched", None, id, &format!("workspace: {}", id.unwrap_or("all projects")));
        self.bump();
        Ok(())
    }

    /// The active workspace when it holds the project, else the first workspace that does.
    pub fn workspace_for(&self, p: &Project) -> Option<Workspace> {
        if let Some(a) = self.active_workspace().filter(|w| w.contains(p)) {
            return Some(a);
        }
        self.workspaces().into_iter().find(|w| w.contains(p))
    }

    /// Writes the workspace's git identity into each of its repos' local config (user.name, user.email,
    /// core.sshCommand). Global git config is never touched.
    pub fn apply_workspace_git(&self, id: &str) -> R<Value> {
        let w = self.workspace(id).ok_or_else(|| format!("no workspace `{id}`"))?;
        let g = w.git.clone().ok_or("this workspace has no git identity")?;
        let mut done = vec![];
        let mut skipped = vec![];
        for p in self.store.projects().into_iter().filter(|p| w.contains(p)) {
            let dir = Path::new(&p.path);
            if !dir.join(".git").exists() {
                skipped.push(json!({"project": p.id, "why": "not a git repo"}));
                continue;
            }
            let mut sets: Vec<(&str, String)> = vec![];
            if !g.name.is_empty() {
                sets.push(("user.name", g.name.clone()));
            }
            if !g.email.is_empty() {
                sets.push(("user.email", g.email.clone()));
            }
            if let Some(k) = g.ssh_key.as_deref().filter(|k| !k.is_empty()) {
                sets.push(("core.sshCommand", ssh_command(k)));
            }
            let mut ok = true;
            for (k, v) in sets {
                let mut c = std::process::Command::new("git");
                c.arg("-C").arg(dir).args(crate::ext::git::safe_git_args(dir)).args(["config", "--local", k, &v]);
                if !matches!(crate::supervisor::run_capture(&mut c, std::time::Duration::from_secs(10)), Ok((0, _))) {
                    ok = false;
                }
            }
            if ok { done.push(p.id) } else { skipped.push(json!({"project": p.id, "why": "git config failed"})) }
        }
        self.store.add_event("workspace.git-applied", None, Some(id), &format!("git identity of {} applied to {} repos", w.name, done.len()));
        Ok(json!({"applied": done, "skipped": skipped}))
    }

    /// When a workspace is active, a project imported now joins it (unless its folders already cover it).
    pub fn join_active_workspace(&self, p: &Project) {
        if let Some(mut w) = self.active_workspace()
            && !w.contains(p)
        {
            w.projects.push(p.id.clone());
            let _ = self.save_workspace(w);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_features_git() {
        let tmp = std::env::temp_dir().join(format!("forge-ws-{}", crate::vault::random_hex(4)));
        let work = tmp.join("work");
        let a = work.join("api");
        let b = tmp.join("personal").join("blog");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        let pa = e.add_project(&a.to_string_lossy()).unwrap();
        let pb = e.add_project(&b.to_string_lossy()).unwrap();
        let mut folders = BTreeMap::new();
        folders.insert("work".to_string(), work.to_string_lossy().into_owned());
        let w = e
            .save_workspace(Workspace {
                name: "Work".into(),
                features: Some(vec!["canvas".into(), "logs".into()]),
                folders,
                git: Some(GitIdentity { name: "Ada W".into(), email: "ada@corp.example".into(), ssh_key: Some("~/.ssh/id_work".into()) }),
                env: Some("staging".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(w.id, "work");
        assert!(w.contains(&pa) && !w.contains(&pb));
        assert_eq!(w.features.as_deref(), Some(&["canvas".to_string(), "logs".to_string()][..]));
        e.set_active_workspace(Some("work")).unwrap();
        assert_eq!(e.views().len(), 1);
        // importing while active joins the workspace
        let c = tmp.join("elsewhere").join("tool");
        std::fs::create_dir_all(&c).unwrap();
        let pc = e.add_project(&c.to_string_lossy()).unwrap();
        assert!(e.workspace("work").unwrap().contains(&pc));
        let env = git_env(w.git.as_ref().unwrap());
        assert_eq!(env["GIT_AUTHOR_EMAIL"], "ada@corp.example");
        assert!(env["GIT_SSH_COMMAND"].contains("id_work") && env["GIT_SSH_COMMAND"].contains("IdentitiesOnly"));
        // apply: real local git repo, global config untouched
        let _ = crate::engine::run_once("git init -q", &a, std::time::Duration::from_secs(20));
        let r = e.apply_workspace_git("work").unwrap();
        assert_eq!(r["applied"], json!(["api"]));
        let (_, out) = crate::engine::run_once("git config --local user.email", &a, std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(out.trim(), "ada@corp.example");
        assert!(e.save_workspace(Workspace { name: "x".into(), git: Some(GitIdentity { email: "nope".into(), ..Default::default() }), ..Default::default() }).is_err());
        e.delete_workspace("work").unwrap();
        assert!(e.active_workspace().is_none());
        assert_eq!(e.views().len(), 3);
        let _ = std::fs::remove_dir_all(tmp);
    }
}
