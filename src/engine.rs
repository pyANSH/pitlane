//! The engine: projects, dev mode, env, databases, links, auto-link and the on-demand lifecycle. The HTTP API, MCP
//! and CLI are thin layers over this.

use crate::containers::{self, Containers};
use crate::ext::envplus::profiles;
use crate::logs::{Level, Logs};
use crate::platform;
use crate::scout;
use crate::store::{self, Edge, Link, Project, Resource, Service, Store};
use crate::supervisor::{self, Spec, State, Supervisor};
use crate::vault::{Sealer, Vault};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How old an agent's ask (a value to type, a file to put back) may get before it leaves Needs you on its own: 14 days.
pub const ASK_MAX_AGE_MS: i64 = 14 * 24 * 3600 * 1000;

pub type R<T> = Result<T, String>;

#[derive(Clone)]
pub struct Engine {
    pub store: Store,
    pub logs: Logs,
    pub sup: Supervisor,
    pub vault: Vault,
    pub containers: Containers,
    /// Health checks: each service's and project's level (`health`).
    pub health: Arc<crate::health::Health>,
    /// What `connect`, starts and the self-repair ask of containers: `containers` in real life, a fake in tests.
    pub(crate) tenants: Arc<dyn Tenants>,
    /// What readiness asks of this computer (Docker): the real one, a fake in tests.
    pub(crate) probe: Arc<dyn profiles::Probe>,
    /// Hooks running now (project, hook name): their exit is not a crash.
    hooks: Arc<Mutex<HashSet<(String, String)>>>,
    /// Projects being started, stopped or switched now, and which of those (one at a time per project).
    locks: Arc<Mutex<HashMap<String, String>>>,
    /// The environment each running project was started in (idle containers are judged by it).
    running_env: Arc<Mutex<HashMap<String, String>>>,
    /// The in-flight (or last) start or switch of each project: phase and report.
    progress: Arc<Mutex<HashMap<String, Value>>>,
    pub data: PathBuf,
    /// The local API's port, once it listens.
    pub api_port: Arc<std::sync::atomic::AtomicU16>,
    /// Whether a window is open here (it signed a request lately; see `api::WindowHold`).
    pub(crate) window: Arc<Mutex<crate::api::WindowHold>>,
    /// The self-updater's state (`update`).
    pub(crate) update: Arc<crate::update::State>,
    changes: Arc<(Mutex<u64>, Condvar)>,
    last_client: Arc<AtomicU64>,
    container_used: Arc<Mutex<HashMap<String, Instant>>>,
    started: Instant,
}

#[derive(Serialize)]
pub struct ServiceView {
    #[serde(flatten)]
    pub service: Service,
    pub state: State,
    pub pid: Option<u32>,
    pub restarts: u32,
    pub exit_code: Option<i32>,
    pub url: Option<String>,
    /// healthy | degraded | down | starting | stopped (`health`).
    pub health: &'static str,
}

#[derive(Serialize)]
pub struct ProjectView {
    #[serde(flatten)]
    pub project: Project,
    pub services: Vec<ServiceView>,
    pub running: bool,
    /// The worst health of its services (`health`): healthy | degraded | down | starting | stopped.
    pub health: &'static str,
    /// When its folder was last worked on (git files or file times, ms).
    pub last_touched: Option<i64>,
    /// Its last start in Forge (ms).
    pub last_run: Option<i64>,
    /// What it still needs before it can run, from its last check (requirement ids, never secrets).
    pub needs: Vec<String>,
    /// Its environments and the names they go by.
    pub envs: Vec<EnvChoice>,
    /// How careful Forge is in the environment it runs in (`local` | `shared` | `production`).
    pub safety: profiles::Safety,
    /// Set when it is a worktree instance of another project: `{parent, branch, slot, origin, pinned}`.
    pub instance: Option<crate::instances::Instance>,
}

/// An environment: `slug` is where its values live and never changes, `name` is what the person calls it.
#[derive(Clone, Debug, serde::Serialize)]
pub struct EnvChoice {
    pub slug: String,
    pub name: String,
}

/// What removing a project does with env files that exist only in Forge's vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvFiles {
    Refuse,
    Keep,
    Restore,
}

/// How a project arrives: its group, and whether its code gets indexed (queued on the one index worker).
pub struct AddOpts {
    pub group: Option<String>,
    pub index: bool,
}

impl Default for AddOpts {
    fn default() -> Self {
        AddOpts { group: None, index: true }
    }
}

type TouchedCache = Mutex<HashMap<String, (Instant, Option<i64>)>>;

/// `bring::touched`, kept a minute per folder (the state poll asks often).
fn touched_cached(path: &str) -> Option<i64> {
    static C: std::sync::OnceLock<TouchedCache> = std::sync::OnceLock::new();
    let c = C.get_or_init(Default::default);
    if let Some((at, v)) = c.lock().unwrap().get(path)
        && at.elapsed() < Duration::from_secs(60)
    {
        return *v;
    }
    let v = crate::bring::touched(Path::new(path));
    c.lock().unwrap().insert(path.to_string(), (Instant::now(), v));
    v
}

impl Engine {
    pub fn open(data: PathBuf) -> R<Self> {
        std::fs::create_dir_all(&data).map_err(|e| e.to_string())?;
        store::private_dir(&data);
        // A restore finishes here, before anything has the database open.
        crate::ext::backup::apply_pending(&data)?;
        let store = Store::open(&data.join("forge.db"))?;
        // A missing key is made only for a store with nothing sealed in it (R17).
        let sealer = Sealer::load_with(&data, store.has_sealed_rows())?;
        let logs = Logs::new(data.join("logs"));
        let changes: Arc<(Mutex<u64>, Condvar)> = Arc::new((Mutex::new(1), Condvar::new()));
        let c2 = changes.clone();
        let st2 = store.clone();
        let hooks: Arc<Mutex<HashSet<(String, String)>>> = Default::default();
        let hooks2 = hooks.clone();
        let sup = Supervisor::new(
            logs.clone(),
            Arc::new(move |s| {
                let (m, cv) = &*c2;
                *m.lock().unwrap() += 1;
                cv.notify_all();
                if matches!(s.state, State::Crashed) && !hooks2.lock().unwrap().contains(&(s.project.clone(), s.service.clone())) {
                    st2.add_event("service.crashed", Some(&s.project), Some(&s.service), &match s.exit_code {
                        Some(c) => format!("{} crashed (exit code {c})", s.service),
                        None => format!("{} crashed", s.service),
                    });
                }
            }),
        );
        let vault = Vault::new(store.clone(), sealer.clone());
        let containers = Containers::new(store.clone(), sealer);
        let e = Engine {
            store,
            logs,
            sup,
            vault,
            tenants: Arc::new(containers.clone()),
            probe: Arc::new(profiles::RealProbe),
            hooks,
            locks: Default::default(),
            running_env: Default::default(),
            progress: Default::default(),
            containers,
            health: Default::default(),
            data,
            api_port: Default::default(),
            window: Default::default(),
            update: Default::default(),
            changes,
            last_client: Arc::new(AtomicU64::new(crate::logs::now_ms())),
            container_used: Default::default(),
            started: Instant::now(),
        };
        // Installed packages' own migrations and config files.
        crate::packages::on_open(&e);
        Ok(e)
    }

    // change feed ------------------------------------------------------------------------------------------------

    pub fn bump(&self) {
        let (m, cv) = &*self.changes;
        *m.lock().unwrap() += 1;
        cv.notify_all();
    }

    pub fn version(&self) -> u64 {
        *self.changes.0.lock().unwrap()
    }

    /// Blocks until the state changes past `since` or `timeout` passes. The UI's live updates.
    pub fn wait_change(&self, since: u64, timeout: Duration) -> u64 {
        let (m, cv) = &*self.changes;
        let g = m.lock().unwrap();
        let (g, _) = cv.wait_timeout_while(g, timeout, |v| *v <= since).unwrap();
        *g
    }

    pub fn touch_client(&self) {
        self.last_client.store(crate::logs::now_ms(), Ordering::Relaxed);
    }

    // values the person types (set_env_from_user) ------------------------------------------------------------------

    /// Settings an agent asked the person for, oldest first: `{projectId, name, why, at}`. Names only, never values.
    pub fn pending_secrets(&self) -> Vec<Value> {
        match self.store.setting("pendingSecrets").and_then(|v| v.as_array().cloned()) {
            Some(a) => a,
            // Written by an older Forge: the single entry.
            None => self.store.setting("pendingSecret").filter(|v| v.is_object()).into_iter().collect(),
        }
    }

    fn save_pending_secrets(&self, q: &[Value]) {
        let _ = self.store.set_setting("pendingSecrets", &json!(q));
        // The first entry stays readable under the old key (the Keys tab's box).
        let _ = self.store.set_setting("pendingSecret", q.first().unwrap_or(&Value::Null));
    }

    /// Queues one (a second ask for the same project and name only updates its reason). At most 50.
    pub fn ask_secret(&self, project: &str, name: &str, why: Option<&str>) {
        let mut q = self.pending_secrets();
        let why: Option<String> = why.map(|w| w.chars().filter(|c| !c.is_control()).take(200).collect());
        // Who asked: the window says "Claude asked you" only when an agent did (Phase 4: "Set up Development",
        // pressed by the person, read as Claude asking).
        let by_agent = !crate::authority::is_person();
        match q.iter_mut().find(|x| x["projectId"] == project && x["name"] == name) {
            Some(x) => {
                x["why"] = json!(why);
                x["byAgent"] = json!(by_agent);
            }
            None => q.push(json!({"projectId": project, "name": name, "why": why, "byAgent": by_agent, "at": crate::logs::now_ms()})),
        }
        let over = q.len().saturating_sub(50);
        q.drain(..over);
        self.save_pending_secrets(&q);
    }

    /// The person set a value: that project's ask (and only that project's) leaves the queue.
    pub fn secret_given(&self, project: &str, name: &str) {
        let mut q = self.pending_secrets();
        let n = q.len();
        q.retain(|x| !(x["projectId"] == project && x["name"] == name));
        if q.len() != n || self.store.setting("pendingSecrets").is_none() {
            self.save_pending_secrets(&q);
        }
    }

    /// "Not now": every key a project's agents asked for leaves the list (an agent can ask again). How many left.
    pub fn dismiss_secret_asks(&self, project: &str) -> usize {
        let mut q = self.pending_secrets();
        let n = q.len();
        q.retain(|x| x["projectId"] != project);
        let gone = n - q.len();
        if gone > 0 {
            self.save_pending_secrets(&q);
            self.bump();
        }
        gone
    }

    /// Asks nobody needs to answer any more leave the list: the project is no longer in Forge, the name already has a
    /// value where the project runs now (names only: no value is opened), or the ask is older than `ASK_MAX_AGE_MS`.
    /// How many left.
    pub fn prune_secret_asks(&self, now: i64) -> usize {
        let mut q = self.pending_secrets();
        if q.is_empty() {
            return 0;
        }
        let n = q.len();
        let mut have: HashMap<String, Option<HashSet<String>>> = HashMap::new();
        q.retain(|x| {
            if x["at"].as_i64().is_some_and(|at| now - at > ASK_MAX_AGE_MS) {
                return false;
            }
            let (Some(pid), Some(name)) = (x["projectId"].as_str(), x["name"].as_str()) else { return false };
            match have.entry(pid.to_string()).or_insert_with(|| self.names_with_value(pid)) {
                None => false,
                Some(h) => !h.contains(name),
            }
        });
        let gone = n - q.len();
        if gone > 0 {
            self.save_pending_secrets(&q);
            self.bump();
        }
        gone
    }

    /// The names that have a value where a project runs now (None: Forge has no such project). Never a value: the
    /// names come from the vault's table without opening one.
    fn names_with_value(&self, pid: &str) -> Option<HashSet<String>> {
        let p = self.store.project(pid)?;
        let owner = self.vault_owner(&p.id);
        let env = if p.run_env.is_empty() { "dev" } else { p.run_env.as_str() };
        Some(self.store.vault_names(&owner, env).into_iter().map(|(n, _)| n).collect())
    }

    fn event(&self, kind: &str, project: Option<&str>, subject: Option<&str>, summary: &str) {
        self.store.add_event(kind, project, subject, summary);
        self.bump();
    }

    // settings ---------------------------------------------------------------------------------------------------

    /// Project folders new projects go to: the active workspace's when it has some, else the global ones.
    pub fn roots(&self) -> Vec<(String, PathBuf)> {
        if let Some(w) = self.active_workspace().filter(|w| !w.folders.is_empty()) {
            return w.folders.iter().map(|(k, v)| (k.clone(), platform::native_path(v))).collect();
        }
        self.global_roots()
    }

    /// Global folders plus every workspace's: auto-link watches all of them, whichever workspace is active.
    pub fn all_roots(&self) -> Vec<(String, PathBuf)> {
        let mut v = self.global_roots();
        for w in self.workspaces() {
            for (k, p) in w.folders {
                let p = platform::native_path(&p);
                if !v.iter().any(|(_, x)| *x == p) {
                    v.push((k, p));
                }
            }
        }
        v
    }

    pub fn global_roots(&self) -> Vec<(String, PathBuf)> {
        match self.store.setting("projectFolders").and_then(|v| v.as_object().cloned()) {
            Some(o) if !o.is_empty() => o
                .into_iter()
                .filter_map(|(k, v)| v.as_str().map(|p| (k, platform::native_path(p))))
                .collect(),
            _ => platform::default_roots(),
        }
    }

    pub fn settings(&self) -> Value {
        let roots: serde_json::Map<String, Value> =
            self.global_roots().into_iter().map(|(k, p)| (k, Value::String(p.to_string_lossy().into_owned()))).collect();
        json!({
            "projectFolders": roots,
            "editor": self.store.setting("editor").unwrap_or(json!("zed")),
            "agent": self.store.setting("agent").unwrap_or(Value::Null),
            "autoLink": self.store.setting("autoLink").unwrap_or(json!(true)),
            "idleMinutes": self.store.setting("idleMinutes").unwrap_or(json!(15)),
            "containerPorts": self.store.setting("containerPorts").unwrap_or(json!({})),
            "os": platform::OS,
            "dataDir": self.data.to_string_lossy(),
            "docker": containers::engine(),
            "version": env!("CARGO_PKG_VERSION"),
        })
    }

    pub fn patch_settings(&self, v: &Value) -> R<()> {
        let o = v.as_object().ok_or("expected an object")?;
        // Where Forge reads projects from is the person's to change (R7). Until the lead turns enforcement on, a
        // caller without a credential is not refused, as for the route table.
        if crate::authority::enforcing(self) && o.contains_key("projectFolders") {
            crate::authority::require_person("change where Forge reads projects from")?;
        }
        for (k, val) in o {
            match k.as_str() {
                "projectFolders" | "editor" | "autoLink" | "idleMinutes" | "containerPorts" => self.store.set_setting(k, val)?,
                // The window says whether Orbit is on this desktop (an engine in WSL can't see Windows' apps).
                "orbitInstalled" => self.store.set_setting(k, &Value::Bool(val.as_bool().ok_or("orbitInstalled: true or false")?))?,
                "agent" => {
                    if !(val.is_null() || matches!(val.as_str(), Some("claude" | "copy"))) {
                        return Err("agent: claude, t3, copy or null".into());
                    }
                    self.store.set_setting(k, val)?
                }
                _ => return Err(format!("unknown setting {k}")),
            }
        }
        self.bump();
        Ok(())
    }

    /// Trusted internal write of the project folders, for `bring::watch` only: it has already checked that every
    /// folder it adds for a caller who isn't the person lies under a project folder Forge reads already (so nothing
    /// new comes into reach). Everything else about `projectFolders` goes through `patch_settings` (the person's).
    pub(crate) fn set_project_folders_found(&self, folders: &serde_json::Map<String, Value>) -> R<()> {
        self.store.set_setting("projectFolders", &Value::Object(folders.clone()))?;
        self.bump();
        Ok(())
    }

    // projects ---------------------------------------------------------------------------------------------------

    pub fn project(&self, id: &str) -> R<Project> {
        self.store.project(id).ok_or_else(|| format!("no project `{id}`"))
    }

    fn service_by_name(&self, project: &str, name: &str) -> R<Service> {
        self.store
            .services(Some(project))
            .into_iter()
            .find(|s| s.name == name || s.id == name)
            .ok_or_else(|| format!("project `{project}` has no service `{name}`"))
    }

    pub fn views(&self) -> Vec<ProjectView> {
        let services = self.store.services(None);
        let ws = self.active_workspace();
        let runs = self.last_runs();
        let mut needs = crate::ext::setup::preflight::all_blockers(self);
        let mut instances: HashMap<String, crate::instances::Instance> = crate::instances::all(self).into_iter().map(|i| (i.id.clone(), i)).collect();
        self.store
            .projects()
            .into_iter()
            .filter(|p| ws.as_ref().is_none_or(|w| w.contains(p)))
            .map(|p| {
                let svcs: Vec<ServiceView> = services.iter().filter(|s| s.project_id == p.id).map(|s| self.service_view(s.clone())).collect();
                let running = svcs.iter().any(|s| matches!(s.state, State::Running | State::Starting));
                let last_touched = touched_cached(&p.path);
                let last_run = runs.get(&p.id).copied();
                let needs = needs.remove(&p.id).unwrap_or_default();
                let envs = crate::ext::envplus::env_choices(self, &p);
                let safety = profiles::safety(self, &p.id, &p.run_env);
                let instance = instances.remove(&p.id);
                let health = self.health.project(&p.id).word();
                ProjectView { project: p, services: svcs, running, health, last_touched, last_run, needs, envs, safety, instance }
            })
            .collect()
    }

    /// Each project's last start in Forge (one query over the events).
    pub fn last_runs(&self) -> HashMap<String, i64> {
        self.store
            .with(|c| {
                let mut st = c.prepare("SELECT project_id, MAX(at) FROM events WHERE kind='dev.start' AND project_id IS NOT NULL GROUP BY project_id")?;
                st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?.collect::<Result<HashMap<_, _>, _>>()
            })
            .unwrap_or_default()
    }

    pub fn service_view(&self, s: Service) -> ServiceView {
        let st = self.sup.status(&s.project_id, &s.name);
        let state = st.as_ref().map(|x| x.state).unwrap_or(State::Stopped);
        let mut s = s;
        s.port = self.effective_port(&s);
        ServiceView {
            // Its local name (`web.shop.localhost`) while the local-domains package's proxy serves it.
            url: s.port.filter(|_| state == State::Running).map(|p| crate::packages::local_domains::url_for(self, &s.project_id, &s.name, p)),
            state,
            pid: st.as_ref().and_then(|x| x.pid),
            restarts: st.as_ref().map(|x| x.restarts).unwrap_or(0),
            exit_code: st.as_ref().and_then(|x| x.exit_code),
            health: self.health.service(&s.project_id, &s.name).word(),
            service: s,
        }
    }

    /// The port a service is on: its running process's, else its environment's override (the environment its
    /// project runs in), else its own.
    pub fn effective_port(&self, s: &Service) -> Option<u16> {
        if let Some(st) = self.sup.status(&s.project_id, &s.name)
            && matches!(st.state, State::Running | State::Starting)
            && st.port.is_some()
        {
            return st.port;
        }
        let env = self.store.project(&s.project_id).map(|p| p.run_env).unwrap_or_default();
        profiles::service_env(self, &s.id, &env).port.or(s.port)
    }

    fn folder_of(&self, path: &Path) -> String {
        self.all_roots().into_iter().find(|(_, r)| path.starts_with(r)).map(|(n, _)| n).unwrap_or_else(|| "other".into())
    }

    pub fn add_project(&self, path: &str) -> R<Project> {
        self.add_project_with(path, AddOpts::default())
    }

    /// An agent may import a project folder, but never the home folder, a dot-folder under it (`~/.ssh`, `~/.aws`),
    /// or Forge's own data folder (or a folder that holds it). Outside the project folders it asks the person first
    /// (the tool gate); the person may import anything.
    fn agent_import_ok(&self, p: &Path) -> R<()> {
        if crate::authority::is_person() {
            return Ok(());
        }
        let home = platform::home().canonicalize().unwrap_or_else(|_| platform::home());
        let data = self.data.canonicalize().unwrap_or_else(|_| self.data.clone());
        let dot = p.strip_prefix(&home).is_ok_and(|rel| rel.components().next().is_some_and(|c| c.as_os_str().to_string_lossy().starts_with('.')));
        if p == home || home.starts_with(p) || dot || p.starts_with(&data) || data.starts_with(p) || system_or_whole_home(p) {
            return Err(format!("{} is not a project folder. Only the person can add it, from the Forge window.", p.display()));
        }
        Ok(())
    }

    pub fn add_project_with(&self, path: &str, opts: AddOpts) -> R<Project> {
        let p = platform::native_path(path);
        let p = p.canonicalize().map_err(|e| format!("{}: {e}", p.display()))?;
        let p = PathBuf::from(strip_unc(&p.to_string_lossy()));
        if !p.is_dir() {
            return Err(format!("{} is not a folder", p.display()));
        }
        let path_s = p.to_string_lossy().replace('\\', "/");
        self.agent_import_ok(&p)?;
        // Added on purpose: auto-import may pick it up again later.
        self.set_autolink_ignored(&path_s, false);
        if let Some(existing) = self.store.project(&path_s) {
            return Ok(existing);
        }
        let name = p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or("project".into());
        let mut id = store::slug(&name);
        if id.is_empty() {
            id = "project".into();
        }
        let base = id.clone();
        let mut n = 2;
        // Never an id that env files Forge keeps still carry (a removed project's): they would look like this one's.
        while self.store.project(&id).is_some() || crate::ext::envplus::files::id_in_use(self, &id) {
            id = format!("{base}-{n}");
            n += 1;
        }
        let sc = scout::scout(&p);
        let project = Project {
            id: id.clone(),
            name,
            path: path_s,
            stack: sc.stack.clone(),
            stacks: sc.stacks.clone(),
            kind: "app".into(),
            run_env: "dev".into(),
            folder: self.folder_of(&p),
            created_at: store::now(),
            group_id: opts.group.clone().filter(|g| self.store.groups().iter().any(|x| x.id == *g)),
        };
        self.store.insert_project(&project)?;
        for s in &sc.services {
            self.store.upsert_service(&to_service(&id, s))?;
        }
        self.join_active_workspace(&project);
        self.event("project.added", Some(&id), None, &format!("added {} ({} service{})", project.name, sc.services.len(), if sc.services.len() == 1 { "" } else { "s" }));
        if opts.index {
            crate::codeindex::enqueue(&self.store, &id);
        }
        Ok(project)
    }

    /// Re-reads the folder: new services are added, existing ones keep the user's command/port edits.
    pub fn rescout(&self, id: &str) -> R<Value> {
        let p = self.project(id)?;
        let sc = scout::scout(Path::new(&p.path));
        let existing = self.store.services(Some(id));
        let hooks = profiles::hook_names(self, id);
        let mut added = vec![];
        for s in &sc.services {
            if !existing.iter().any(|e| e.name == s.name) && !hooks.contains(&s.name) {
                self.store.upsert_service(&to_service(id, s))?;
                added.push(s.name.clone());
            }
        }
        self.store.update_project_field(id, "stack", Some(&sc.stack))?;
        self.bump();
        // When an agent last labelled what the code connects to (null: never): the window offers a fresh map.
        let mapped = crate::ext::envplus::connmap::mapped_at(self, id);
        Ok(json!({"added": added, "resourcesSuggested": sc.resources, "envFiles": sc.env_files, "connectionsMapped": mapped}))
    }

    /// Refused while some of its env files exist only in Forge's vault (see `remove_project_with`).
    #[cfg(test)]
    pub fn remove_project(&self, id: &str, drop_databases: bool) -> R<()> {
        self.remove_project_with(id, drop_databases, EnvFiles::Refuse).map_err(|x| x.1)
    }

    /// `EnvFiles::Refuse`: 409 while env files exist only in the vault (the person picks); `Keep`: they stay in the
    /// vault (Settings lists them, re-adding the folder brings them back); `Restore`: put back first.
    pub fn remove_project_with(&self, id: &str, drop_databases: bool, env_files: EnvFiles) -> Result<(), (u16, String)> {
        let p = self.project(id).map_err(|x| (404, x))?;
        // A project with worktree instances stays until they go (they read its values and copy its services).
        let kids: Vec<String> = crate::instances::children(self, &p.id).into_iter().map(|i| self.store.project(&i.id).map(|x| x.name).unwrap_or(i.id)).collect();
        if !kids.is_empty() {
            return Err((409, format!("{} still has worktree instances: {}. Remove them first.", p.name, kids.join(", "))));
        }
        let instance = crate::instances::get(self, &p.id);
        if instance.is_some() && drop_databases {
            return Err((409, format!("{} is a worktree instance: drop its database from its Remove dialog (type its name there).", p.name)));
        }
        let only = crate::ext::envplus::files::only_in_vault(self, &p.id);
        if !only.is_empty() {
            match env_files {
                EnvFiles::Refuse => {
                    return Err((409, format!("{} env file{} of {} {} only in Forge's vault: {}. Put them back first, or remove the project and keep them in the vault.", only.len(), if only.len() == 1 { "" } else { "s" }, p.name, if only.len() == 1 { "is" } else { "are" }, only.join(", "))));
                }
                EnvFiles::Restore => {
                    crate::ext::envplus::files::restore_all(self, &p).map_err(|x| (409, format!("Couldn't put the env files back, so {} stays: {x}", p.name)))?;
                }
                EnvFiles::Keep => {}
            }
        }
        self.sup.stop_project(&p.id);
        if drop_databases {
            for r in self.store.resources(Some(&p.id)).into_iter().filter(|r| r.project_id.as_deref() == Some(&p.id)) {
                let _ = self.tenants.deprovision(&r.kind, &p.id);
            }
        }
        // Its containers (service and dev container) go with it.
        crate::ext::devtools::on_remove(self, &p);
        let removal = instance.map(|i| crate::instances::before_remove(self, &p, i));
        self.store.delete_project(&p.id).map_err(|x| (400, x))?;
        if let Some(r) = removal {
            crate::instances::after_remove(self, r);
        }
        // Its env file copies move aside under an id no project gets again (Settings lists them; adding the
        // folder back adopts them by path).
        crate::ext::envplus::files::set_aside(self, &p);
        crate::bring::session_remove(self, &p.id, None);
        let _ = self.store.delete_setting(&format!("pendingDatabases:{}", p.id));
        // Removed on purpose: auto-import must not bring it straight back (the folder is still there).
        self.set_autolink_ignored(&p.path, true);
        self.event("project.removed", None, Some(&p.id), &format!("removed {}", p.name));
        Ok(())
    }

    pub fn update_service(&self, project: &str, service: &str, patch: &Value) -> R<Service> {
        let mut s = self.service_by_name(project, service)?;
        let before = (s.command.clone(), s.cwd.clone());
        if let Some(c) = patch.get("command").and_then(|v| v.as_str()) {
            s.command = c.into();
        }
        if let Some(c) = patch.get("cwd").and_then(|v| v.as_str()) {
            s.cwd = self.cwd_inside(project, c)?;
        }
        if let Some(p) = patch.get("port") {
            s.port = p.as_u64().and_then(|p| u16::try_from(p).ok());
        }
        if let Some(b) = patch.get("internalOnly").and_then(|v| v.as_bool()) {
            s.internal_only = b;
        }
        self.store.upsert_service(&s)?;
        // The person's change is approved; an agent's waits for the person (the first start that gives it values asks).
        if before != (s.command.clone(), s.cwd.clone()) {
            crate::authority::note_command(self, &s, crate::authority::is_person());
        }
        self.event("service.updated", Some(project), Some(&s.name), &format!("{} updated", s.name));
        Ok(s)
    }

    /// A service's folder, relative to its project's: an absolute path is accepted when it lies inside the project
    /// folder (made relative); `..` never is.
    fn cwd_inside(&self, project: &str, cwd: &str) -> R<String> {
        const OUT: &str = "cwd must stay inside the project folder";
        if cwd.split(['/', '\\']).any(|x| x == "..") {
            return Err(OUT.into());
        }
        if !Path::new(cwd).is_absolute() {
            return Ok(cwd.to_string());
        }
        let root = PathBuf::from(&self.project(project)?.path);
        let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        let rel = canon(Path::new(cwd)).strip_prefix(canon(&root)).map(|r| r.to_path_buf()).map_err(|_| OUT.to_string())?;
        let rel = rel.to_string_lossy().replace('\\', "/");
        Ok(if rel.is_empty() { ".".into() } else { rel })
    }

    pub fn add_service(&self, project: &str, name: &str, command: &str, cwd: &str, port: Option<u16>) -> R<Service> {
        self.project(project)?;
        if profiles::hook_names(self, project).contains(&store::slug(name)) {
            return Err(format!("{} is a hook's name in this project: pick another", store::slug(name)));
        }
        let cwd = self.cwd_inside(project, cwd)?;
        let s = Service {
            id: format!("{project}:{}", store::slug(name)),
            project_id: project.into(),
            name: store::slug(name),
            kind: "app".into(),
            command: command.into(),
            cwd: if cwd.is_empty() { ".".into() } else { cwd },
            port,
            framework: None,
            stack: None,
            internal_only: false,
        };
        let old = self.store.services(Some(project)).into_iter().find(|x| x.id == s.id);
        self.store.upsert_service(&s)?;
        if old.is_none_or(|o| o.command != s.command || o.cwd != s.cwd) {
            crate::authority::note_command(self, &s, crate::authority::is_person());
        }
        self.bump();
        Ok(s)
    }

    // groups -----------------------------------------------------------------------------------------------------

    pub fn create_group(&self, name: &str, projects: &[String]) -> R<store::Group> {
        let g = store::Group { id: store::slug(name), name: name.into(), parent: None };
        self.store.insert_group(&g)?;
        for p in projects {
            self.store.update_project_field(p, "group_id", Some(&g.id))?;
        }
        crate::ext::envplus::family::detect_parents(self);
        self.bump();
        Ok(g)
    }

    pub fn group_projects(&self, gid: &str) -> Vec<Project> {
        self.store.projects().into_iter().filter(|p| p.group_id.as_deref() == Some(gid)).collect()
    }

    // dev mode ---------------------------------------------------------------------------------------------------

    /// Everything a service's process gets: vault values (group layer, then project layer), links to other services,
    /// and the URLs of the databases it is connected to (also in the vault), with the names each connection derives
    /// from its URL in this environment. Values never leave this function except into the child's environment.
    pub(crate) fn env_for(&self, p: &Project, s: &Service, env: &str) -> R<BTreeMap<String, String>> {
        let mut out = BTreeMap::new();
        // The workspace's fixed git identity first: vault values can still override it.
        if let Some(g) = self.workspace_for(p).and_then(|w| w.git) {
            out.extend(crate::workspace::git_env(&g));
        }
        // Group, project and service layers, each with the environment's base chain (envplus).
        out.extend(crate::ext::envplus::layered_values(self, p, &s.id, env)?);
        // Names derived from a connection's URL (computed now, from the URL this environment has): they win over
        // vault values of the same name, and only where the connection applies.
        for x in self.store.edges(Some(&p.id)).into_iter().filter(|x| x.service_id == s.id && !x.derive.is_empty() && crate::deps::applies(&x.envs, env)) {
            if let Some(url) = out.get(&x.env_name).cloned() {
                let (vals, bad) = profiles::derived(&x.derive, &url);
                out.extend(vals);
                if !bad.is_empty() {
                    self.logs.push(&p.id, &s.name, &format!("[forge] couldn't make {} from {}", bad.join(", "), x.env_name), true);
                }
            }
        }
        let all = self.store.services(None);
        for l in self.store.links().into_iter().filter(|l| l.from_service_id == s.id && crate::deps::applies(&l.envs, env)) {
            if let Some(t) = all.iter().find(|x| x.id == l.to_service_id)
                && let Some(port) = self.effective_port(t)
            {
                out.insert(l.env_name.clone(), format!("http://localhost:{port}{}", l.path));
            }
        }
        // A setup file's plain values (under the vault's) and its databases' values (over them).
        crate::setupfile::extend_env(self, p, s, env, &mut out);
        // Which environment this start uses, and how careful to be there, so a project's own scripts can tell
        // (names, not values from the vault; last, so nothing else can change them).
        out.insert("FORGE_ENV".into(), env.to_string());
        out.insert("FORGE_ENV_SAFETY".into(), profiles::safety(self, &p.id, env).as_str().to_string());
        Ok(out)
    }

    /// A port in use by something that isn't this service moves up until free (v2 did the same). `persist`: the
    /// new port is saved on the service (not for an environment's port override).
    fn free_port(&self, s: &mut Service, persist: bool) -> R<()> {
        let Some(mut port) = s.port else { return Ok(()) };
        let others: Vec<u16> = self.store.services(None).iter().filter(|x| x.id != s.id).filter_map(|x| x.port).collect();
        // Ports other services are starting or running on count as taken even before they bind (two projects that
        // both default to 3000, started together).
        let active: Vec<u16> = self
            .sup
            .all()
            .into_iter()
            .filter(|st| matches!(st.state, State::Running | State::Starting) && !(st.project == s.project_id && st.service == s.name))
            .filter_map(|st| st.port)
            .collect();
        let start = port;
        // Held by the project's own instance (or its parent, or a sibling instance): the move is for this start only,
        // or every instance's ports (main's + offset) would move with it.
        let family = crate::instances::family(self, &s.project_id);
        let persist = persist && !self.sup.all().into_iter().any(|st| family.contains(&st.project) && st.port == Some(start) && matches!(st.state, State::Running | State::Starting));
        while !platform::port_free(port) || active.contains(&port) || (others.contains(&port) && port != start) || (18000..18200).contains(&port) {
            port = port.checked_add(1).ok_or("no free port")?;
            if port - start > 200 {
                return Err(format!("no free port near {start}"));
            }
        }
        if port != start {
            s.port = Some(port);
            if persist && let Some(mut saved) = self.store.service(&s.id) {
                saved.port = Some(port);
                self.store.upsert_service(&saved)?;
            }
            self.logs.push(&s.project_id, &s.name, &format!("[forge] port {start} was busy, using {port}"), true);
            self.event("service.port-moved", Some(&s.project_id), Some(&s.name), &format!("{} moved {start} -> {port}", s.name));
        }
        Ok(())
    }

    /// The install a service needs before its first start, when its dependencies were never installed: Node projects
/// without `node_modules` (in the service folder or any folder up to the project root, for workspaces), uv projects
/// without `.venv`. The package manager follows the lockfile.
pub fn install_first_impl(root: &Path, dir: &Path) -> Option<String> {
    let has = |f: &str| dir.join(f).exists();
    if has("package.json") {
        let mut d = Some(dir);
        while let Some(x) = d {
            if x.join("node_modules").is_dir() {
                return None;
            }
            if x == root {
                break;
            }
            d = x.parent();
        }
        let lock_dir = |f: &str| {
            let mut d = Some(dir);
            while let Some(x) = d {
                if x.join(f).exists() {
                    return true;
                }
                if x == root {
                    break;
                }
                d = x.parent();
            }
            false
        };
        let pm = if lock_dir("pnpm-lock.yaml") {
            "pnpm install"
        } else if lock_dir("yarn.lock") {
            "yarn install"
        } else if lock_dir("bun.lockb") || lock_dir("bun.lock") {
            "bun install"
        } else {
            "npm install"
        };
        return Some(pm.into());
    }
    if has("pyproject.toml") && (has("uv.lock") || std::fs::read_to_string(dir.join("pyproject.toml")).is_ok_and(|t| t.contains("[tool.uv"))) && !has(".venv") {
        return Some("uv sync".into());
    }
    None
}

    /// Where Forge writes a project's own values (connection URLs): `project:<id>`, or `instance:<id>` for a worktree
    /// instance (it reads the rest from its parent).
    pub fn vault_owner(&self, project: &str) -> String {
        crate::instances::vault_owner(self, project)
    }

    /// The URL Forge wrote for a connection (in the environments `connect` wrote it to), when it is really this
    /// container's: on this computer and on the container's port. A cloud URL in the same name is never ours.
    fn own_urls(&self, p: &Project, x: &Edge, kind: &str) -> Vec<(String, String)> {
        let port = self.tenants.port(kind);
        let owner = self.vault_owner(&p.id);
        vault_envs(&x.envs)
            .into_iter()
            .filter_map(|v| {
                let url = self.vault.values(&owner, &v).ok()?.get(&x.env_name).cloned()?;
                let u = containers::url_parts(&url)?;
                (matches!(u.host.as_str(), "127.0.0.1" | "localhost" | "::1") && u.port == port).then_some((v, url))
            })
            .collect()
    }

    /// Bring up every container this service's connections use in `env` (the on-demand part). A tenant that is gone
    /// (the container's volume was lost) is made again with the password of the URL Forge wrote for it, so nothing
    /// else changes; without one the start fails (a new password would leave the vault's URL stale). An `s3`
    /// connection's buckets are made.
    fn ensure_deps(&self, p: &Project, s: &Service, env: &str) -> R<()> {
        let res = self.store.resources(None);
        let mut vals: Option<BTreeMap<String, String>> = None;
        for x in self.store.edges(Some(&p.id)).into_iter().filter(|x| x.service_id == s.id && crate::deps::applies(&x.envs, env)) {
            let Some(r) = res.iter().find(|r| r.id == x.resource_id && r.mode == "shared") else { continue };
            self.logs.push(&p.id, &s.name, &format!("[forge] starting {} (on demand)", r.kind), false);
            self.tenants.ensure(&r.kind).map_err(|m| format!("{} ({} for {}): {m}", r.kind, x.env_name, s.name))?;
            self.container_used.lock().unwrap().insert(r.kind.clone(), Instant::now());
            match self.tenants.tenant_ok(&r.kind, &p.id) {
                Ok(true) => {}
                Ok(false) => {
                    let pw = self.own_urls(p, &x, &r.kind).into_iter().find_map(|(_, u)| containers::url_parts(&u).map(|u| u.password).filter(|pw| !pw.is_empty()));
                    let Some(pw) = pw else {
                        return Err(format!(
                            "{}'s {} database is gone and Forge has no URL of its own for {} ({}) to make it again with: connect {} again",
                            p.name, r.kind, x.env_name, s.name, r.kind
                        ));
                    };
                    self.logs.push(&p.id, &s.name, &format!("[forge] {}'s {} database was missing (its container lost its data?): making it again with the same password", p.name, r.kind), true);
                    self.tenants.provision_with(&r.kind, &p.id, Some(&pw))?;
                    self.store.add_event("resource.repaired", Some(&p.id), Some(&s.name), &format!("{} made again in {}", r.kind, containers::name_of(&r.kind)));
                }
                Err(m) => self.logs.push(&p.id, &s.name, &format!("[forge] couldn't check {}'s {} database: {m}", p.name, r.kind), true),
            }
            if !x.buckets.is_empty() {
                if vals.is_none() {
                    vals = Some(self.env_for(p, s, env)?);
                }
                let v = vals.as_ref().unwrap();
                for b in &x.buckets {
                    match profiles::resolve_bucket(b, v) {
                        // Always this container, on this computer: never a host taken from a value.
                        Some(name) => {
                            if let Err(m) = self.tenants.create_bucket(&r.kind, &name) {
                                self.logs.push(&p.id, &s.name, &format!("[forge] bucket {name}: {m}"), true);
                            }
                        }
                        None => self.logs.push(&p.id, &s.name, &format!("[forge] bucket {b}: no usable bucket name in {env}"), true),
                    }
                }
            }
        }
        Ok(())
    }

    // one start / stop / switch at a time per project ---------------------------------------------------------------

    /// Takes the project's lock for `what` (starting, stopping, switching). The thread that holds it may take it again
    /// (a switch stops and starts). Another caller waits a few seconds, then is told. Order: a project before the
    /// projects it depends on (dependencies have no loops, so two starts can't wait on each other for long; the wait
    /// is bounded anyway).
    fn lock_project(&self, p: &Project, what: &str) -> R<ProjectLock> {
        let key = format!("{:p}:{}", Arc::as_ptr(&self.locks), p.id);
        if HELD.with(|h| h.borrow().contains(&key)) {
            return Ok(ProjectLock { locks: self.locks.clone(), key, nested: true });
        }
        let end = Instant::now() + LOCK_WAIT;
        loop {
            let busy = {
                let mut m = self.locks.lock().unwrap();
                match m.get(&p.id) {
                    Some(w) => w.clone(),
                    None => {
                        m.insert(p.id.clone(), what.to_string());
                        HELD.with(|h| h.borrow_mut().push(key.clone()));
                        return Ok(ProjectLock { locks: self.locks.clone(), key, nested: false });
                    }
                }
            };
            if Instant::now() >= end {
                return Err(format!("{} is already {busy}: try again when that is done", p.name));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The in-flight start or switch of a project: `phase` (checking | stopping | hook:<name> | starting |
    /// done | failed) and what it did so far (`result` when done).
    pub fn progress(&self, project: &str) -> Value {
        self.progress.lock().unwrap().get(project).cloned().unwrap_or(json!({"phase": null}))
    }

    fn progress_begin(&self, pid: &str, kind: &str, env: &str) {
        self.progress.lock().unwrap().insert(pid.to_string(), json!({"kind": kind, "environment": env, "phase": "checking", "since": crate::logs::now_ms()}));
        self.bump();
    }

    fn phase(&self, pid: &str, phase: &str) {
        if let Some(v) = self.progress.lock().unwrap().get_mut(pid) {
            v["phase"] = json!(phase);
        }
        self.bump();
    }

    fn progress_end(&self, pid: &str, ok: bool, mut result: Value) {
        // Stored, and read by anyone (environment_profile check, the status route): never the window-only names.
        if let Ok(p) = self.project(pid) {
            let env = result["environment"].as_str().map(String::from).or_else(|| self.progress(pid)["environment"].as_str().map(String::from)).unwrap_or_else(|| p.run_env.clone());
            crate::instances::public_record(self, &p, &self.env_label(&p, &env), &mut result);
        }
        if let Some(v) = self.progress.lock().unwrap().get_mut(pid) {
            v["phase"] = json!(if ok { "done" } else { "failed" });
            v["result"] = result;
            v["ended"] = json!(crate::logs::now_ms());
        }
        self.bump();
    }

    // starting -------------------------------------------------------------------------------------------------------

    /// Starts a project once the projects it depends on are ready.
    /// The environment depends on what it runs in (`local` needs a local database project, `dev` doesn't), so it's
    /// settled before the dependencies start.
    pub fn start(&self, project: &str, service: Option<&str>, env: Option<&str>) -> R<Vec<String>> {
        self.start_with(project, service, env, StartOpts::default())
    }

    pub fn start_with(&self, project: &str, service: Option<&str>, env: Option<&str>, opts: StartOpts) -> R<Vec<String>> {
        self.start_full(project, service, env, opts).map(|r| r.started).map_err(|x| x.message)
    }

    /// `start`, saying what it did (or the blockers). Readiness runs before anything starts, dependencies included.
    pub fn start_full(&self, project: &str, service: Option<&str>, env: Option<&str>, opts: StartOpts) -> Result<StartReport, StartError> {
        let p = self.project(project)?;
        let env = self.start_env(&p, env);
        let lock = self.lock_project(&p, "starting")?;
        if !lock.nested {
            self.progress_begin(&p.id, "start", &env);
        }
        let r = (|| {
            // A project with a forge.toml: the file is read again if it changed; its problems stop the start.
            crate::setupfile::check_start(self, &p, &env, service)?;
            self.production_guard(&p, &env, opts)?;
            self.command_guard(&p, &env, service)?;
            let mut notes = vec![];
            if !opts.force && !opts.checked {
                let (b, n) = self.readiness_for(&p, &env, opts.window || crate::api::is_window_request());
                if !b.is_empty() {
                    return Err(StartError { message: profiles::sentence(&p.name, &self.env_label(&p, &env), &b), blockers: b });
                }
                notes = n;
            }
            // After what would block it anyway (the person isn't asked about a start that can't happen), before
            // anything starts.
            self.shared_guard(&p, &env, service, opts, "start")?;
            // The project's log is read by agents too: never the window-only names.
            for n in crate::instances::public_notes(self, &p, &notes) {
                self.logs.push(&p.id, "forge", &format!("[forge] {n}"), true);
            }
            crate::deps::before_start(self, &p, &env, StartOpts { checked: false, ..opts })?;
            let mut rep = self.start_direct_full(&p.id, service, Some(&env), StartOpts { checked: true, ..opts })?;
            rep.notes.extend(notes);
            Ok(rep)
        })();
        if !lock.nested {
            match &r {
                Ok(rep) => self.progress_end(&p.id, true, json!(rep)),
                Err(x) => self.progress_end(&p.id, false, json!({"error": x.message, "blockers": x.blockers, "environment": env})),
            }
        }
        r
    }

    /// What blocks a start in `env` and what is worth saying (the environment's, and a worktree instance's: ports
    /// main holds, commands with a port in them, values still naming main's ports).
    pub fn readiness(&self, p: &Project, env: &str) -> (Vec<profiles::Blocker>, Vec<String>) {
        self.readiness_for(p, env, crate::api::is_window_request())
    }

    /// `readiness` for a caller that says whether it answers the window live (a background thread can't ask). What
    /// comes back with `window` names things only the live window may read: store or log it only through
    /// `instances::public_notes` / `public_blockers`.
    pub fn readiness_for(&self, p: &Project, env: &str, window: bool) -> (Vec<profiles::Blocker>, Vec<String>) {
        let (mut b, mut n) = profiles::readiness_full(self, p, env);
        let (b2, n2) = crate::instances::readiness(self, p, env, window);
        b.extend(b2);
        n.extend(n2);
        (b, n)
    }

    /// The environment a start runs in: the one asked for (slug or name), else the workspace's, else the last one.
    pub(crate) fn start_env(&self, p: &Project, env: Option<&str>) -> String {
        let ws_env = if env.is_none() { self.workspace_for(p).and_then(|w| w.env).filter(|x| !x.is_empty()) } else { None };
        env.map(|x| crate::ext::envplus::find_env(self, p, x).unwrap_or_else(|| x.to_string())).or(ws_env).unwrap_or(p.run_env.clone())
    }

    /// An environment as a person reads it: its name in this project (slugs stay in machine fields).
    pub(crate) fn env_label(&self, p: &Project, env: &str) -> String {
        crate::ext::envplus::env_name(self, p, env)
    }

    /// A production environment starts only from the window, with `confirm` (an agent is told to ask the person, and
    /// what would run there).
    pub(crate) fn production_guard(&self, p: &Project, env: &str, opts: StartOpts) -> R<()> {
        crate::instances::local_only(self, p, env)?;
        if opts.trusted || profiles::safety(self, &p.id, env) != profiles::Safety::Production {
            return Ok(());
        }
        let window = opts.window || crate::api::is_window_request();
        if window && opts.confirm {
            return Ok(());
        }
        // Nobody has said how Forge should treat this environment yet (R5): it still starts from the window, as it
        // did before; an agent waits until the person picks Local, Shared or Production.
        if profiles::safety_unset(self, &p.id, env) {
            if window {
                return Ok(());
            }
            return Err(format!("{}'s {} hasn't been classified yet. Ask the person to pick how Forge treats it (Local, Shared or Production) in the Forge window, then try again.", p.name, self.env_label(p, env)));
        }
        let runs: Vec<String> = profiles::commands(self, p, env)
            .into_iter()
            .filter(|c| c.3)
            .map(|(n, c, over, _)| format!("{n}: `{c}`{}", if over { format!(" ({env}'s own command)") } else { String::new() }))
            .collect();
        let runs = if runs.is_empty() { String::new() } else { format!(" It would run {}.", runs.join("; ")) };
        let env = self.env_label(p, env);
        Err(if window {
            format!("{env} is a production environment: confirm to start {} there.{runs}", p.name)
        } else {
            format!("{}'s {env} is a production environment: ask the person to start it in the Forge window.{runs}", p.name)
        })
    }

    /// A command an agent set (or changed) doesn't run with an environment's values until the person approves it
    /// (R4). Asks in the window (a card showing the command) and stops with a blocker carrying the approval id; once
    /// the person allowed it, the same start goes through. What runs is what the environment says it runs (its own
    /// override of the command counts).
    fn command_guard(&self, p: &Project, env: &str, service: Option<&str>) -> Result<(), StartError> {
        let mut bad: Vec<(Service, bool)> = vec![];
        for s in self.store.services(Some(&p.id)) {
            if service.is_some_and(|x| s.name != x && s.id != x) || (service.is_none() && crate::setupfile::is_job(&s)) {
                continue;
            }
            let o = profiles::service_env(self, &s.id, env);
            if service.is_none() && !o.enabled {
                continue;
            }
            let over = o.command.is_some();
            let mut eff = s;
            if let Some(c) = o.command {
                eff.command = c;
            }
            if !crate::authority::command_ok_in(self, &eff, env, over) && crate::authority::gets_values(self, p, &eff.id, env) {
                bad.push((eff, over));
            }
        }
        if bad.is_empty() {
            return Ok(());
        }
        // One card for all of them (one click, and one slot of the person's open questions).
        let fix = "Allow it in the Forge window, then start again.".to_string();
        let what: Vec<String> = bad.iter().map(|(s, _)| format!("{}'s {} has a command an agent set (`{}`)", p.name, s.name, s.command)).collect();
        let (message, target) = match crate::approvals::ask(self, crate::authority::command_spec_in(self, &bad, env)) {
            Ok(a) => (format!("{}, and {} has values for it. The person has to allow it first: asked in the Forge window (approval {}).", what.join("; "), self.env_label(p, env), a.id), Some(a.id)),
            Err(m) => (m, None),
        };
        Err(StartError { message: message.clone(), blockers: vec![profiles::Blocker { kind: "approval".into(), message, fix, target }] })
    }

    /// A start in a shared environment asks the person every time (R5, M1), whatever led to it (a tool, a route, a
    /// dependency's start, another computer): its values are real. The card is the tool gate's own (`shared_spec`),
    /// and Allow runs the start as the person. The person, and what they started (`window`, `trusted`), pass.
    fn shared_guard(&self, p: &Project, env: &str, service: Option<&str>, opts: StartOpts, via: &str) -> Result<(), StartError> {
        if opts.trusted || opts.window || crate::authority::is_person() || profiles::safety(self, &p.id, env) != profiles::Safety::Shared {
            return Ok(());
        }
        let mut args = json!({"projectId": p.id});
        if let Some(s) = service {
            args["service"] = json!(s);
        }
        let tool = match via {
            "restart" => "restart",
            "switch" => {
                args["environment"] = json!(env);
                "switch_environment"
            }
            _ => {
                args["environment"] = json!(env);
                "start"
            }
        };
        let mut sp = crate::authority::shared_spec(self, p, env, service.filter(|_| via != "switch"));
        sp.action = crate::approvals::Action::Tool { name: tool.into(), args };
        sp.recheck = Some(crate::authority::recheck_tool);
        let label = self.env_label(p, env);
        let fix = "Allow it in the Forge window: Forge then starts it.".to_string();
        let (message, target) = match crate::approvals::ask(self, sp) {
            Ok(a) => (format!("{}'s {label} is a shared environment: its values are real, so the person has to allow this. Asked in the Forge window (approval {}).", p.name, a.id), Some(a.id)),
            Err(m) => (m, None),
        };
        Err(StartError { message: message.clone(), blockers: vec![profiles::Blocker { kind: "approval".into(), message, fix, target }] })
    }

    /// Setup steps an agent set don't run with an environment's values until the person approves them (H1), as a
    /// command an agent set: one card for all of them, approved by content.
    fn hook_guard(&self, p: &Project, env: &str, hooks: &[profiles::Hook]) -> Result<(), StartError> {
        let sid = |h: &profiles::Hook| self.store.services(Some(&p.id)).into_iter().find(|s| s.name == h.service).map(|s| s.id).unwrap_or_default();
        let bad: Vec<profiles::Hook> = hooks.iter().filter(|h| !crate::authority::hook_ok(self, &p.id, env, h) && crate::authority::gets_values(self, p, &sid(h), env)).cloned().collect();
        if bad.is_empty() {
            return Ok(());
        }
        let names: Vec<&str> = bad.iter().map(|h| h.name.as_str()).collect();
        let label = self.env_label(p, env);
        let fix = "Allow them in the Forge window, then start again.".to_string();
        let (message, target) = match crate::approvals::ask(self, crate::authority::hooks_spec(self, &p.id, env, &bad)) {
            Ok(a) => (format!("{}'s {label} has setup steps an agent set ({}), and {label} has values for them. The person has to allow them first: asked in the Forge window (approval {}).", p.name, names.join(", "), a.id), Some(a.id)),
            Err(m) => (m, None),
        };
        Err(StartError { message: message.clone(), blockers: vec![profiles::Blocker { kind: "approval".into(), message, fix, target }] })
    }

    /// Starts just this project (`deps` calls this for each dependency, in order), saying what it did.
    pub fn start_direct_full(&self, project: &str, service: Option<&str>, env: Option<&str>, opts: StartOpts) -> Result<StartReport, StartError> {
        let p = self.project(project)?;
        let env = self.start_env(&p, env);
        let _lock = self.lock_project(&p, "starting")?;
        crate::setupfile::check_start(self, &p, &env, service)?;
        self.production_guard(&p, &env, opts)?;
        self.command_guard(&p, &env, service)?;
        let window = opts.window || crate::api::is_window_request();
        // A worktree instance: copied from its parent again, its own databases made.
        let is_instance = crate::instances::get(self, &p.id).is_some();
        let made = crate::instances::prepare(self, &p)?;
        if is_instance {
            // Copied from the parent just now: its commands (and their approval records) may have changed (H2).
            self.command_guard(&p, &env, service)?;
            // Whatever the flags (force, checked, trusted): never in a non-local environment, never with a port past
            // 65535 (it would start on its own default, main's), never on main's database without the person's say-so.
            crate::instances::still_local(self, &p, &env)?;
            let b = crate::instances::db_blockers(self, &p, &env, window);
            if !b.is_empty() {
                return Err(StartError { message: profiles::sentence(&p.name, &self.env_label(&p, &env), &b), blockers: b });
            }
        }
        let mut report = StartReport { env: env.clone(), ..Default::default() };
        if !opts.force && !opts.checked {
            let (b, notes) = self.readiness_for(&p, &env, window);
            if !b.is_empty() {
                return Err(StartError { message: profiles::sentence(&p.name, &self.env_label(&p, &env), &b), blockers: b });
            }
            for n in crate::instances::public_notes(self, &p, &notes) {
                self.logs.push(&p.id, "forge", &format!("[forge] {n}"), true);
            }
            report.notes = notes;
        }
        // Whatever led here (a dependency's start, another computer, a tool): a shared environment asks (M1).
        self.shared_guard(&p, &env, service, opts, "start")?;
        report.notes.extend(made);
        let prof = profiles::profile(self, &p.id, &env);
        let safety = profiles::safety(self, &p.id, &env);
        let services: Vec<(Service, profiles::ServiceEnv)> = match service {
            Some(n) => {
                let s = self.service_by_name(&p.id, n)?;
                let o = profiles::service_env(self, &s.id, &env);
                if !o.enabled {
                    self.logs.push(&p.id, &s.name, &format!("[forge] {} is off in {env}, starting it anyway because it was asked for by name", s.name), false);
                }
                vec![(s, o)]
            }
            None => {
                let mut on = vec![];
                let mut off = vec![];
                // A setup file's jobs run only when asked for (Run, or an environment's steps before start).
                for s in self.store.services(Some(&p.id)).into_iter().filter(|s| !crate::setupfile::is_job(s)) {
                    let o = profiles::service_env(self, &s.id, &env);
                    if o.enabled { on.push((s, o)) } else { off.push(s.name) }
                }
                if !off.is_empty() {
                    self.logs.push(&p.id, "forge", &format!("[forge] not starting {} (off in {env})", off.join(", ")), false);
                }
                if on.is_empty() && !off.is_empty() {
                    return Err(format!("every service of {} is off in {}: turn one on in the environment's profile", p.name, self.env_label(&p, &env)).into());
                }
                on
            }
        };
        if services.is_empty() {
            return Err(format!("{} has no services to start: add one or rescout", p.name).into());
        }
        // Databases planned when it was brought in are made now, on its first start (this is when Docker starts).
        self.make_pending_databases(&p);
        // Containers first (hooks such as a migration need the database), then the hooks, then the services.
        let mut dep_errors: HashMap<String, String> = HashMap::new();
        for (s, _) in &services {
            if let Err(x) = self.ensure_deps(&p, s, &env) {
                self.logs.push(&p.id, &s.name, &format!("[forge] {x}"), true);
                dep_errors.insert(s.id.clone(), x);
            }
        }
        let running = |s: &Service| self.sup.status(&p.id, &s.name).is_some_and(|st| matches!(st.state, State::Running | State::Starting));
        if service.is_none() && !prof.hooks.is_empty() && !services.iter().all(|(s, _)| running(s)) {
            if safety != profiles::Safety::Local {
                let names: Vec<&str> = prof.hooks.iter().map(|h| h.name.as_str()).collect();
                self.logs.push(&p.id, "forge", &format!("[forge] hooks skipped ({}): {env} is {}, hooks run only in local environments", names.join(", "), safety.as_str()), false);
            } else {
                let ids: Vec<String> = services.iter().map(|(s, _)| s.id.clone()).collect();
                self.hooks_in_order(&p, &prof.hooks, &env, &dep_errors, &ids, &mut report.ran)?;
            }
        }
        self.phase(&p.id, "starting");
        let mut errors = vec![];
        for (mut s, o) in services {
            if let Some(x) = dep_errors.get(&s.id) {
                errors.push(format!("{}: {x}", s.name));
                continue;
            }
            if let Some(c) = &o.command {
                s.command = c.clone();
            }
            if o.port.is_some() {
                s.port = o.port;
            }
            if s.command.trim().is_empty() {
                errors.push(format!("{}: no command", s.name));
                continue;
            }
            let res = (|| {
                // An instance's ports are main's + its offset on every start: a busy one moves for now, never saved.
                self.free_port(&mut s, o.port.is_none() && !is_instance)?;
                let envs = self.env_for(&p, &s, &env)?;
                // First start after a clone or a new template: install dependencies, then run.
                let cmd = match Self::install_first_impl(Path::new(&p.path), &Path::new(&p.path).join(&s.cwd)) {
                    Some(install) => {
                        self.logs.push(&p.id, &s.name, &format!("[forge] dependencies are not installed yet: running `{install}` first"), false);
                        format!("{install} && {}", s.command)
                    }
                    None => s.command.clone(),
                };
                let spec = Spec {
                    project: p.id.clone(),
                    service: s.name.clone(),
                    cmd,
                    cwd: Path::new(&p.path).join(&s.cwd),
                    env: envs,
                    port: s.port,
                    restart_on_crash: true,
                };
                // Host, its own container, or the dev container (devtools runner).
                let spec = crate::ext::devtools::wrap_spec(self, &p, &s, spec)?;
                self.sup.start(spec)
            })();
            match res {
                Ok(_) => report.started.push(s.name.clone()),
                Err(e) => {
                    self.logs.push(&p.id, &s.name, &format!("[forge] {e}"), true);
                    errors.push(format!("{}: {e}", s.name));
                }
            }
        }
        // The environment it runs in changes only once something runs there.
        if !report.started.is_empty() {
            if env != p.run_env {
                self.store.update_project_field(&p.id, "run_env", Some(&env))?;
            }
            self.running_env.lock().unwrap().insert(p.id.clone(), env.clone());
        }
        crate::bring::session_add(self, &p.id, &report.started, &env);
        self.event("dev.start", Some(&p.id), service, &format!("started {} ({env})", if report.started.is_empty() { "nothing".into() } else { report.started.join(", ") }));
        if report.started.is_empty() && !errors.is_empty() {
            return Err(errors.join("; ").into());
        }
        Ok(report)
    }

    /// An environment's hooks, in their order, as a start runs them: a hook whose service's containers didn't come up
    /// doesn't run (nor any after it); a hook of a service not being started gets its containers first. `ran` gets
    /// each one that finished.
    fn hooks_in_order(&self, p: &Project, hooks: &[profiles::Hook], env: &str, dep_errors: &HashMap<String, String>, ensured: &[String], ran: &mut Vec<String>) -> Result<(), StartError> {
        // Before any of them runs: setup steps an agent set wait for the person (H1).
        self.hook_guard(p, env, hooks)?;
        for h in hooks {
            let s = self.service_by_name(&p.id, &h.service)?;
            // A hook never runs against a database that didn't come up.
            if let Some(x) = dep_errors.get(&s.id) {
                return Err(format!("hook {} didn't run: {x}", h.name).into());
            }
            if !ensured.contains(&s.id) {
                self.ensure_deps(p, &s, env).map_err(|x| format!("hook {} didn't run: {x}", h.name))?;
            }
            self.phase(&p.id, &format!("hook:{}", h.name));
            self.run_hook(p, h, env)?;
            ran.push(h.name.clone());
        }
        Ok(())
    }

    /// Runs a local environment's hooks now (the setup steps: migrations, seeds), exactly as a start runs them
    /// (`hooks_in_order`: same order, runtime, values, time limit, log lines; progress kind `hooks` with phase
    /// `hook:<name>`), without starting any service. Refused, changing nothing: an environment whose safety isn't
    /// local; while any service of the project runs (a start runs hooks only before its services); while a database
    /// copy into its database runs; when a start would be refused (its blockers, as a start's); with no hooks.
    pub fn run_hooks_now(&self, project: &str, env: Option<&str>) -> Result<Value, StartError> {
        let p = self.project(project)?;
        let env = self.start_env(&p, env);
        let label = self.env_label(&p, &env);
        let window = crate::api::is_window_request();
        crate::instances::local_only(self, &p, &env)?;
        let safety = profiles::safety(self, &p.id, &env);
        if safety != profiles::Safety::Local {
            return Err(format!("{label} is a {} environment: setup steps run only in local environments, so Forge ran nothing.", safety.as_str()).into());
        }
        let prof = profiles::profile(self, &p.id, &env);
        if prof.hooks.is_empty() {
            return Err(format!("{label} has no setup steps to run.").into());
        }
        let lock = self.lock_project(&p, "running its setup steps")?;
        let running: Vec<String> = self.store.services(Some(&p.id)).into_iter().filter(|s| self.sup.status(&p.id, &s.name).is_some_and(|st| matches!(st.state, State::Running | State::Starting))).map(|s| s.name).collect();
        if !running.is_empty() {
            return Err(format!("{} runs now ({}): setup steps run before its services start. Stop it first, then run them.", p.name, running.join(", ")).into());
        }
        let (b, _) = self.readiness_for(&p, &env, window);
        if !b.is_empty() {
            return Err(StartError { message: profiles::sentence(&p.name, &label, &b), blockers: b });
        }
        if !lock.nested {
            self.progress_begin(&p.id, "hooks", &env);
        }
        let mut ran = vec![];
        let r = (|| -> Result<(), StartError> {
            // As a start: a branch is copied from its parent again and gets its own databases first, and never runs
            // against main's database.
            crate::instances::prepare(self, &p)?;
            if crate::instances::get(self, &p.id).is_some() {
                crate::instances::still_local(self, &p, &env)?;
                let b = crate::instances::db_blockers(self, &p, &env, window);
                if !b.is_empty() {
                    return Err(StartError { message: profiles::sentence(&p.name, &label, &b), blockers: b });
                }
            }
            self.make_pending_databases(&p);
            let mut dep_errors: HashMap<String, String> = HashMap::new();
            let mut ensured = vec![];
            for s in self.store.services(Some(&p.id)) {
                if !profiles::service_env(self, &s.id, &env).enabled {
                    continue;
                }
                if let Err(x) = self.ensure_deps(&p, &s, &env) {
                    self.logs.push(&p.id, &s.name, &format!("[forge] {x}"), true);
                    dep_errors.insert(s.id.clone(), x);
                }
                ensured.push(s.id);
            }
            self.logs.push(&p.id, "forge", &format!("[forge] running {label}'s setup steps now (asked for, no service started)"), false);
            self.hooks_in_order(&p, &prof.hooks, &env, &dep_errors, &ensured, &mut ran)?;
            Ok(())
        })();
        self.event("dev.hooks", Some(&p.id), None, &format!("ran setup steps {} ({env})", if ran.is_empty() { "none".into() } else { ran.join(", ") }));
        let all: Vec<String> = prof.hooks.iter().map(|h| h.name.clone()).collect();
        let out = match &r {
            Ok(()) => json!({"ran": ran, "hooks": all, "environment": env, "sentence": format!("Ran {} on {label}.", ran.join(", "))}),
            Err(x) => json!({"ran": ran, "hooks": all, "environment": env, "error": x.message, "blockers": x.blockers}),
        };
        if !lock.nested {
            self.progress_end(&p.id, r.is_ok(), out.clone());
        }
        r.map(|_| out)
    }

    /// One hook: run through the supervisor under the hook's name (so it stops with the project and its output is in
    /// the project's logs), in its service's folder with that service's values, until it exits or times out. Its
    /// service's containers count as used while it runs.
    fn run_hook(&self, p: &Project, h: &profiles::Hook, env: &str) -> R<()> {
        let s = self.service_by_name(&p.id, &h.service)?;
        let spec = Spec {
            project: p.id.clone(),
            service: h.name.clone(),
            cmd: h.command.clone(),
            cwd: Path::new(&p.path).join(&s.cwd),
            env: self.env_for(p, &s, env)?,
            port: None,
            restart_on_crash: false,
        };
        // A hook runs with the same runtime its service does.
        let spec = crate::runtimes::apply(self, p, &s, spec)?;
        let res = self.store.resources(None);
        let kinds: Vec<String> = self
            .store
            .edges(Some(&p.id))
            .into_iter()
            .filter(|x| x.service_id == s.id && crate::deps::applies(&x.envs, env))
            .filter_map(|x| res.iter().find(|r| r.id == x.resource_id).map(|r| r.kind.clone()))
            .collect();
        let key = (p.id.clone(), h.name.clone());
        self.hooks.lock().unwrap().insert(key.clone());
        self.logs.push(&p.id, &h.name, &format!("[forge] hook {} ({env}), before the services start", h.name), false);
        let r = (|| {
            self.sup.start(spec)?;
            let end = Instant::now() + Duration::from_secs(h.timeout_seconds);
            let code = loop {
                {
                    let mut used = self.container_used.lock().unwrap();
                    for k in &kinds {
                        used.insert(k.clone(), Instant::now());
                    }
                }
                if let Some(st) = self.sup.status(&p.id, &h.name)
                    && st.pid.is_none()
                    && matches!(st.state, State::Crashed | State::Stopped)
                {
                    break st.exit_code;
                }
                if Instant::now() >= end {
                    self.sup.stop(&p.id, &h.name);
                    return Err(format!("hook {} took longer than {} s and was stopped.{}", h.name, h.timeout_seconds, self.hook_tail(&p.id, &h.name)));
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            // The last lines can arrive just after the exit.
            std::thread::sleep(Duration::from_millis(200));
            self.sup.stop(&p.id, &h.name);
            match code {
                Some(0) => Ok(()),
                Some(c) => Err(format!("hook {} failed (exit code {c}).{}", h.name, self.hook_tail(&p.id, &h.name))),
                None => Err(format!("hook {} was stopped before it finished.{}", h.name, self.hook_tail(&p.id, &h.name))),
            }
        })();
        self.hooks.lock().unwrap().remove(&key);
        r
    }

    /// A setup file's job, run now as a step before start runs (`setupfile::run_job`).
    pub(crate) fn run_job_hook(&self, p: &Project, h: &profiles::Hook, env: &str) -> R<()> {
        self.hook_guard(p, env, std::slice::from_ref(h)).map_err(|x| x.message)?;
        self.run_hook(p, h, env)
    }

    /// The environment a running project was started in.
    pub(crate) fn running_env_of(&self, project: &str) -> Option<String> {
        self.running_env.lock().unwrap().get(project).cloned()
    }

    /// The last lines a hook printed in its latest run, without Forge's own, secrets hidden.
    fn hook_tail(&self, project: &str, hook: &str) -> String {
        let lines = self.logs.tail(project, Some(hook), 400);
        let from = lines.iter().rposition(|l| l.text.starts_with("[forge] $ ")).map(|i| i + 1).unwrap_or(0);
        let own: Vec<&str> = lines[from..].iter().map(|l| l.text.as_str()).filter(|t| !t.starts_with("[forge]") && !t.trim().is_empty()).collect();
        if own.is_empty() {
            return String::new();
        }
        let last = own[own.len().saturating_sub(8)..].join("\n");
        format!(" Its last lines:\n{}", crate::redact::redact(&last, &crate::redact::known_secrets(self)))
    }

    pub fn stop(&self, project: &str, service: Option<&str>) -> R<()> {
        let p = self.project(project)?;
        let _lock = self.lock_project(&p, "stopping")?;
        let stopped: Vec<Service> = match service {
            Some(n) => {
                let s = self.service_by_name(&p.id, n)?;
                self.sup.stop(&p.id, &s.name);
                vec![s]
            }
            None => {
                self.sup.stop_project(&p.id);
                self.running_env.lock().unwrap().remove(&p.id);
                self.store.services(Some(&p.id))
            }
        };
        // A container runner's container (or what it left in the dev container) stops too.
        for s in &stopped {
            crate::ext::devtools::on_stop(self, &p, s);
        }
        // Stopped on purpose: "Start them again" leaves it out.
        crate::bring::session_remove(self, &p.id, service.map(|_| stopped[0].name.as_str()));
        self.event("dev.stop", Some(&p.id), service, "stopped");
        Ok(())
    }

    /// Stops every project (instances included) with a service running or starting, one by one through `stop`.
    /// Shared databases are not projects and keep running.
    /// `{"stopped": [ids], "failed": {id: error}}`.
    pub fn stop_all(&self) -> Value {
        let (mut stopped, mut failed) = (vec![], serde_json::Map::new());
        for p in self.store.projects() {
            if !self.any_running(&p.id) {
                continue;
            }
            match self.stop(&p.id, None) {
                Ok(()) => stopped.push(p.id),
                Err(x) => {
                    failed.insert(p.id, json!(x));
                }
            }
        }
        json!({"stopped": stopped, "failed": failed})
    }

    /// `pendingDatabases:<id>` (Bring's plan): connect each now, then forget the ones made.
    fn make_pending_databases(&self, p: &Project) {
        let key = format!("pendingDatabases:{}", p.id);
        let Some(plan) = self.store.setting(&key).and_then(|v| v.as_array().cloned()) else { return };
        let mut left = vec![];
        for d in plan {
            let (kind, env_name, svc) = (d["kind"].as_str().unwrap_or(""), d["envName"].as_str(), d["service"].as_str().unwrap_or(""));
            self.logs.push(&p.id, svc, &format!("[forge] making {kind} for {} (first start)", env_name.unwrap_or("it")), false);
            if let Err(x) = self.connect(&p.id, svc, &format!("shared:{kind}"), env_name) {
                self.logs.push(&p.id, svc, &format!("[forge] couldn't make {kind}: {x}"), true);
                left.push(d);
            }
        }
        let _ = if left.is_empty() { self.store.delete_setting(&key) } else { self.store.set_setting(&key, &json!(left)) };
    }

    /// Stops and starts again in the environment it ran in (not the workspace's default). Checked first, so a
    /// refused or blocked start leaves it running.
    #[cfg(test)]
    pub fn restart(&self, project: &str, service: Option<&str>) -> R<Vec<String>> {
        self.restart_with(project, service, StartOpts::default())
    }

    #[cfg(test)]
    pub fn restart_with(&self, project: &str, service: Option<&str>, opts: StartOpts) -> R<Vec<String>> {
        let v = self.restart_full(project, service, opts)?;
        match v["error"].as_str() {
            Some(m) => Err(m.to_string()),
            None => Ok(serde_json::from_value(v["restarted"].clone()).unwrap_or_default()),
        }
    }

    /// `restart` through the same door as a start or a switch: the readiness check first (blocked: nothing is
    /// stopped), the progress record (GET .../environment/status: kind `restart`, its phases, the result), and the
    /// report. `restarted` (what started) stays for older callers; blocked or failed: `restarted: []`, `blockers`
    /// (the switch's shape) and `error`, the sentence older callers got.
    pub fn restart_full(&self, project: &str, service: Option<&str>, opts: StartOpts) -> R<Value> {
        let p = self.project(project)?;
        let lock = self.lock_project(&p, "restarting")?;
        let env = p.run_env.clone();
        if !lock.nested {
            self.progress_begin(&p.id, "restart", &env);
        }
        let safety = profiles::safety(self, &p.id, &env);
        // Refused (production from an agent, or not confirmed): an error, as for a start or a switch.
        if let Err(m) = self.production_guard(&p, &env, opts) {
            if !lock.nested {
                self.progress_end(&p.id, false, json!({"error": m, "blockers": []}));
            }
            return Err(m);
        }
        let mut stopped: Vec<String> = vec![];
        let r = (|| -> Result<StartReport, StartError> {
            let (b, notes) = if opts.force { (vec![], vec![]) } else { self.readiness_for(&p, &env, opts.window || crate::api::is_window_request()) };
            if !b.is_empty() {
                return Err(StartError { message: profiles::sentence(&p.name, &self.env_label(&p, &env), &b), blockers: b });
            }
            // Before anything stops: a command an agent set, or a shared environment, waits for the person while the
            // service keeps running.
            self.command_guard(&p, &env, service)?;
            self.shared_guard(&p, &env, service, opts, "restart")?;
            self.phase(&p.id, "stopping");
            stopped = self
                .store
                .services(Some(&p.id))
                .into_iter()
                .filter(|s| service.is_none_or(|n| n == s.name) && self.sup.status(&p.id, &s.name).is_some_and(|st| matches!(st.state, State::Running | State::Starting)))
                .map(|s| s.name)
                .collect();
            self.stop(&p.id, service)?;
            let mut rep = self.start_full(&p.id, service, Some(&env), StartOpts { checked: true, ..opts })?;
            rep.notes.splice(0..0, notes);
            Ok(rep)
        })();
        let v = match &r {
            Ok(rep) => json!({
                "restarted": rep.started, "environment": env, "safety": safety, "stopped": stopped, "ran": rep.ran,
                "started": rep.started, "notes": rep.notes, "blockers": [],
            }),
            Err(x) => {
                let note = if stopped.is_empty() {
                    format!("Nothing was stopped: {} keeps running in {}.", p.name, self.env_label(&p, &env))
                } else {
                    format!("{} was stopped and didn't start again in {}.", p.name, self.env_label(&p, &env))
                };
                json!({
                    "restarted": [], "environment": env, "safety": safety, "stopped": stopped, "started": [], "blockers": x.blockers,
                    "error": x.message, "note": note,
                })
            }
        };
        if !lock.nested {
            self.progress_end(&p.id, r.is_ok(), v.clone());
        }
        Ok(v)
    }

    /// True while any service of the project runs or is starting.
    pub(crate) fn any_running(&self, pid: &str) -> bool {
        self.store.services(Some(pid)).iter().any(|s| self.sup.status(pid, &s.name).is_some_and(|st| matches!(st.state, State::Running | State::Starting)))
    }

    /// Picks the environment the next start uses, without starting: when nothing of the project runs, only its
    /// `run_env` changes (the production guard still applies, as for a start there). `None` when something runs:
    /// the caller switches for real (`switch_env`), with all its checks.
    pub fn select_env(&self, project: &str, said: &str, opts: StartOpts) -> R<Option<Value>> {
        let p = self.project(project)?;
        let env = crate::ext::envplus::find_env(self, &p, said).ok_or_else(|| format!("{} has no environment called {said}", p.name))?;
        if self.any_running(&p.id) {
            return Ok(None);
        }
        let _lock = self.lock_project(&p, "switching")?;
        if self.any_running(&p.id) {
            return Ok(None);
        }
        self.production_guard(&p, &env, opts)?;
        let from = p.run_env.clone();
        if env != from {
            self.store.update_project_field(&p.id, "run_env", Some(&env))?;
            self.event("env.select", Some(&p.id), None, &format!("{}: {from} -> {env} (not started)", p.name));
        }
        let mut v = json!({
            "switched": false, "selected": true, "from": from, "environment": env, "safety": profiles::safety(self, &p.id, &env),
            "stopped": [], "started": [], "blockers": [],
            "note": format!("{} will start in {} next time; nothing was started.", p.name, self.env_label(&p, &env)),
        });
        Self::with_unmapped(&mut v, crate::ext::envplus::resmap::unmapped(self, &p, &env));
        Ok(Some(v))
    }

    /// A switch's answer with what the new environment needs and has nothing for, in words (names only), and where
    /// a plan for them is.
    fn with_unmapped(v: &mut Value, words: Vec<String>) {
        if !words.is_empty() {
            v["unmapped"] = json!(words);
            v["unmappedNote"] = json!("environment_map shows where each one can come from and sets it up (the window: Keys and settings, Set up this environment).");
        }
    }

    /// `switch_env` in the background: returns at once; `progress` (GET .../environment/status) has the phase and,
    /// at the end, the report.
    pub fn switch_env_async(&self, project: &str, said: &str, opts: StartOpts) -> R<Value> {
        let p = self.project(project)?;
        let opts = StartOpts { window: opts.window || crate::api::is_window_request(), ..opts };
        self.progress_begin(&p.id, "switch", said);
        let (me, pid, said) = (self.clone(), p.id.clone(), said.to_string());
        std::thread::spawn(move || {
            if let Err(m) = me.switch_env(&pid, &said, opts) {
                me.progress_end(&pid, false, json!({"error": m}));
            }
        });
        Ok(json!({"started": true, "projectId": p.id, "status": format!("/api/projects/{}/environment/status", p.id), "note": "Read the status (or environment_profile with check: true) for the phase and, when done, what it did."}))
    }

    /// Moves a project to another environment: checks the new one first (blocked: nothing that runs is touched),
    /// stops the project's services, then starts it there (containers, hooks, services). If that start fails, the
    /// previous environment is started again. Says what it stopped, ran and started.
    pub fn switch_env(&self, project: &str, said: &str, opts: StartOpts) -> R<Value> {
        let p = self.project(project)?;
        let env = crate::ext::envplus::find_env(self, &p, said).ok_or_else(|| format!("{} has no environment called {said}", p.name))?;
        let lock = self.lock_project(&p, "switching")?;
        if !lock.nested && self.progress(&p.id)["phase"] != "checking" {
            self.progress_begin(&p.id, "switch", &env);
        }
        let mut r = self.switch_locked(&p, &env, opts);
        if let Ok(v) = &mut r {
            Self::with_unmapped(v, crate::ext::envplus::resmap::unmapped(self, &p, &env));
        }
        match &r {
            Ok(v) => self.progress_end(&p.id, v["switched"] == true, v.clone()),
            Err(m) => self.progress_end(&p.id, false, json!({"error": m})),
        }
        r
    }

    fn switch_locked(&self, p: &Project, env: &str, opts: StartOpts) -> R<Value> {
        let safety = profiles::safety(self, &p.id, env);
        self.production_guard(p, env, opts)?;
        let from = p.run_env.clone();
        // `opts.window` was decided before a background switch left the request's thread.
        let (blockers, notes) = if opts.force { (vec![], vec![]) } else { self.readiness_for(p, env, opts.window || crate::api::is_window_request()) };
        let blocked = |b: Vec<profiles::Blocker>| -> R<Value> {
            Ok(json!({
                "switched": false, "from": from, "environment": env, "safety": safety, "blockers": b,
                "note": format!("Nothing was stopped: {} keeps running in {}.", p.name, self.env_label(p, &from)),
            }))
        };
        if !blockers.is_empty() {
            return blocked(blockers);
        }
        if let Err(x) = self.command_guard(p, env, None) {
            return blocked(x.blockers);
        }
        if let Err(x) = self.shared_guard(p, env, None, opts, "switch") {
            return blocked(x.blockers);
        }
        self.phase(&p.id, "stopping");
        let stopped: Vec<String> = self
            .store
            .services(Some(&p.id))
            .into_iter()
            .filter(|s| self.sup.status(&p.id, &s.name).is_some_and(|st| matches!(st.state, State::Running | State::Starting)))
            .map(|s| s.name)
            .collect();
        if !stopped.is_empty() {
            self.stop(&p.id, None)?;
        }
        self.event("env.switch", Some(&p.id), None, &format!("{}: {from} -> {env}", p.name));
        let r = self.start_full(&p.id, None, Some(env), StartOpts { checked: true, ..opts });
        Ok(match r {
            Ok(rep) => json!({
                "switched": true, "from": from, "environment": env, "safety": safety, "stopped": stopped, 
                "ran": rep.ran, "started": rep.started, "notes": notes.iter().chain(&rep.notes).collect::<Vec<_>>(), "blockers": [],
            }),
            Err(x) => {
                // Don't leave it stranded: what ran before runs again (it was running, so no guard or checks).
                let (restored, restore_error) = if stopped.is_empty() {
                    (false, Some("nothing was running before".to_string()))
                } else {
                    match self.start_full(&p.id, None, Some(&from), StartOpts { checked: true, force: true, trusted: true, ..opts }) {
                        Ok(_) => (true, None),
                        Err(e) => (false, Some(e.message)),
                    }
                };
                json!({
                    "switched": false, "from": from, "environment": env, "safety": safety, "stopped": stopped,
                    "started": [], "blockers": x.blockers, "error": x.message, "restored": restored, "restoreError": restore_error,
                })
            }
        })
    }

    // databases and links ----------------------------------------------------------------------------------------

    /// Drag service onto database: provision (on demand), save the URL in the vault under `env_name`, draw the edge.
    pub fn connect(&self, project: &str, service: &str, target: &str, env_name: Option<&str>) -> R<Edge> {
        self.connect_with(project, service, target, env_name, &ConnectOpts::default())
    }

    /// `connect` limited to some environments (the URL goes to each one's vault; none named: `dev`, and the
    /// connection applies everywhere), with names derived from the URL and an S3 connection's buckets. A project's
    /// connections to one container share one password, so every URL Forge wrote stays valid. From an agent (not
    /// the window) only local environments are written; a value Forge didn't set is never overwritten unless the
    /// window says `replace`.
    pub fn connect_with(&self, project: &str, service: &str, target: &str, env_name: Option<&str>, o: &ConnectOpts) -> R<Edge> {
        let p = self.project(project)?;
        // An instance copies its parent's connections at every start (and gets its own database for each).
        if let Some(i) = crate::instances::get(self, &p.id) {
            let parent = self.store.project(&i.parent).map(|x| x.name).unwrap_or(i.parent);
            return Err(format!("{} is a worktree instance: connect it on {parent}; the instance copies the connection, with a database of its own, at its next start.", p.name));
        }
        let s = self.service_by_name(&p.id, service)?;
        let window = o.window || crate::api::is_window_request();
        let asked = target.strip_prefix("shared:").unwrap_or(target);
        let spec = containers::kind(asked).ok_or_else(|| format!("unknown target `{target}` (try shared:postgres, shared:valkey, shared:mongo, shared:mysql, shared:opensearch, shared:s3...)"))?;
        let kind = match containers::split_kind(asked).1 {
            Some(tag) if (1..=24).contains(&tag.len()) && tag.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-') => format!("{}@{tag}", spec.kind),
            Some(tag) => return Err(format!("`{tag}` isn't a version Forge can pin (letters, digits, . and -, up to 24)")),
            None => spec.kind.to_string(),
        };
        let env_name = env_name.map(String::from).unwrap_or_else(|| default_env_name(spec.kind).into());
        if !profiles::settable_name(&env_name) {
            return Err(format!("`{env_name}` isn't a name Forge can set"));
        }
        let edges = self.store.edges(Some(&p.id));
        let old = edges.iter().find(|x| x.service_id == s.id && x.env_name == env_name).cloned();
        let envs = match &o.envs {
            Some(said) => crate::deps::env_slugs_for(self, &p, said)?,
            None => old.as_ref().map(|x| x.envs.clone()).unwrap_or_default(),
        };
        let derive = o.derive.clone().or_else(|| old.as_ref().map(|x| x.derive.clone())).unwrap_or_default();
        let buckets = o.buckets.clone().or_else(|| old.as_ref().map(|x| x.buckets.clone())).unwrap_or_default();
        if !buckets.is_empty() && spec.kind != "s3" {
            return Err("buckets are for s3 connections".into());
        }
        let owner = self.vault_owner(&p.id);
        let to = vault_envs(&envs);
        let dropped: Vec<String> = old.as_ref().map(|x| vault_envs(&x.envs).into_iter().filter(|v| !to.contains(v)).collect()).unwrap_or_default();
        if !window {
            for v in to.iter().chain(&dropped) {
                let sf = profiles::safety(self, &p.id, v);
                if sf != profiles::Safety::Local {
                    return Err(format!("{v} is {}: connecting there is the person's, in the Forge window (agents connect local environments only)", sf.as_str()));
                }
            }
        }
        for v in &to {
            let held = self.vault.values(&owner, v).map(|m| m.contains_key(&env_name)).unwrap_or(false);
            let ours = edges.iter().any(|x| x.env_name == env_name && vault_envs(&x.envs).contains(v));
            if held && !ours && !(window && o.replace) {
                return Err(format!("{} already has a value for {env_name} in {v} that Forge didn't set: pick another name, or replace it from the Forge window", p.name));
            }
        }
        let (password, rewrite) = self.password_for(&p, &kind);
        let url = self.tenants.provision_with(&kind, &p.id, password.as_deref())?;
        let (_, bad) = profiles::derived(&derive, &url);
        if !bad.is_empty() {
            return Err(format!("couldn't make {} from this connection's URL", bad.join(", ")));
        }
        let rid = format!("{}:{kind}", p.id);
        self.store.insert_resource(&Resource {
            id: rid.clone(),
            project_id: Some(p.id.clone()),
            kind: kind.clone(),
            name: format!("{} {kind}", p.name),
            mode: "shared".into(),
            info: self.tenants.info(&kind),
        })?;
        // A new password: every URL Forge wrote for this container gets it, so they all keep working.
        for (name, v) in &rewrite {
            self.vault.set(&owner, v, name, &url)?;
        }
        for v in &dropped {
            if !edges.iter().any(|x| Some(&x.id) != old.as_ref().map(|o| &o.id) && x.env_name == env_name && vault_envs(&x.envs).contains(v)) {
                let _ = self.vault.remove(&owner, v, &env_name);
            }
        }
        for v in &to {
            self.vault.set(&owner, v, &env_name, &url)?;
        }
        let edge = Edge {
            id: format!("{}>{}", s.id, env_name),
            service_id: s.id.clone(),
            resource_id: rid,
            env_name: env_name.clone(),
            secret_path: format!("{}:/{env_name}", to.join(",")),
            envs: envs.clone(),
            derive,
            buckets,
        };
        self.store.insert_edge(&edge)?;
        self.container_used.lock().unwrap().insert(kind.clone(), Instant::now());
        let where_ = if envs.is_empty() { String::new() } else { format!(" in {}", envs.join(", ")) };
        self.event("resource.connected", Some(&p.id), Some(&s.name), &format!("{} -> {kind} as {env_name}{where_}", s.name));
        Ok(edge)
    }

    /// The password a new connection to `kind` gets: the one every URL Forge wrote for that container (for this
    /// project) shares, so they all stay valid. When they disagree, or the one they share can't be reused, a new one,
    /// and the places to rewrite: (name, environment) of each of those URLs.
    fn password_for(&self, p: &Project, kind: &str) -> (Option<String>, Vec<(String, String)>) {
        let res = self.store.resources(Some(&p.id));
        let mut found: Vec<(String, String, String)> = vec![];
        for x in self.store.edges(Some(&p.id)) {
            if !res.iter().any(|r| r.id == x.resource_id && r.kind == kind) {
                continue;
            }
            for (v, url) in self.own_urls(p, &x, kind) {
                if let Some(u) = containers::url_parts(&url) {
                    found.push((x.env_name.clone(), v, u.password));
                }
            }
        }
        let first = found.first().map(|f| f.2.clone());
        match first {
            None => (None, vec![]),
            Some(pw) if found.iter().all(|f| f.2 == pw) && safe_password(&pw) => (Some(pw), vec![]),
            Some(_) => (None, found.into_iter().map(|(n, v, _)| (n, v)).collect()),
        }
    }

    /// Takes the connection's URL out of the same environments `connect` put it in (unless another connection of
    /// the project holds that name there), then the connection. `drop`: the tenant too, when nothing else uses it.
    /// From an agent, only when every one of those environments is local.
    pub fn disconnect(&self, edge_id: &str, drop: bool) -> R<()> {
        let e = self.store.edges(None).into_iter().find(|e| e.id == edge_id).ok_or("no such connection")?;
        let s = self.store.service(&e.service_id).ok_or("service gone")?;
        if !crate::api::is_window_request() {
            for v in vault_envs(&e.envs) {
                let sf = profiles::safety(self, &s.project_id, &v);
                if sf != profiles::Safety::Local {
                    return Err(format!("{v} is {}: removing a connection there is the person's, in the Forge window", sf.as_str()));
                }
            }
        }
        let others: Vec<Edge> = self.store.edges(Some(&s.project_id)).into_iter().filter(|x| x.id != e.id).collect();
        let owner = self.vault_owner(&s.project_id);
        for v in vault_envs(&e.envs) {
            if !others.iter().any(|x| x.env_name == e.env_name && vault_envs(&x.envs).contains(&v)) {
                let _ = self.vault.remove(&owner, &v, &e.env_name);
            }
        }
        self.store.delete_edge(edge_id)?;
        if drop
            && !others.iter().any(|x| x.resource_id == e.resource_id)
            && let Some(r) = self.store.resources(None).into_iter().find(|r| r.id == e.resource_id)
        {
            self.tenants.deprovision(&r.kind, &s.project_id)?;
            self.store.delete_resource(&r.id)?;
        }
        self.event("resource.disconnected", Some(&s.project_id), Some(&s.name), &format!("{} no longer uses {}", s.name, e.env_name));
        Ok(())
    }

    pub fn link(&self, from_p: &str, from_s: &str, to_p: &str, to_s: &str, env_name: Option<&str>, path: &str) -> R<Link> {
        self.link_in(from_p, from_s, to_p, to_s, env_name, path, vec![])
    }

    /// `link` limited to `envs` (empty: every environment).
    #[allow(clippy::too_many_arguments)]
    pub fn link_in(&self, from_p: &str, from_s: &str, to_p: &str, to_s: &str, env_name: Option<&str>, path: &str, envs: Vec<String>) -> R<Link> {
        let a = self.service_by_name(&self.project(from_p)?.id, from_s)?;
        let b = self.service_by_name(&self.project(to_p)?.id, to_s)?;
        let env_name = env_name.map(String::from).unwrap_or_else(|| format!("{}_URL", b.name.to_uppercase().replace('-', "_")));
        if !profiles::settable_name(&env_name) {
            return Err(format!("`{env_name}` isn't a name Forge can set"));
        }
        let l = Link { id: format!("{}>{}", a.id, env_name), from_service_id: a.id.clone(), to_service_id: b.id.clone(), env_name: env_name.clone(), path: path.into(), envs };
        self.store.insert_link(&l)?;
        let wh = if l.envs.is_empty() { String::new() } else { format!(" in {}", l.envs.join(", ")) };
        self.event("link.created", Some(&a.project_id), Some(&a.name), &format!("{} -> {} as {env_name}{wh}", a.name, b.name));
        Ok(l)
    }

    // diagnose ---------------------------------------------------------------------------------------------------

    pub fn diagnose(&self, project: &str, service: &str) -> R<Value> {
        let p = self.project(project)?;
        let s = self.service_by_name(&p.id, service)?;
        let v = self.service_view(s.clone());
        let tail = self.logs.tail(&p.id, Some(&s.name), 400);
        let errors = Self::recent_distinct_errors(tail.iter().filter(|l| l.level == Level::Error).map(|l| l.text.as_str()), 8);
        let mut hints = vec![];
        let text = errors.join("\n").to_lowercase();
        // Some causes print lines without "error" in them (shell "command not found", pydantic's field lines), so
        // those checks read the whole tail.
        let all: Vec<&str> = tail.iter().map(|l| l.text.as_str()).collect();
        let all_lower = all.join("\n").to_lowercase();
        // The command it runs in its environment, and the program in it (after `NAME=value` pairs and `env`).
        let command = profiles::service_env(self, &s.id, &p.run_env).command.unwrap_or_else(|| s.command.clone());
        let program = crate::command::program(&command).unwrap_or_default();
        let first = program.as_str();
        if let Some(h) = crate::supervisor::shell_hint(&command, &Path::new(&p.path).join(&s.cwd)) {
            hints.push(h);
        }
        let mut path_hint = false;
        if !first.is_empty() && !first.contains('/') && platform::which(first).is_none() {
            hints.push(format!("`{first}` is not on PATH: install it (Setup) or fix the command"));
            path_hint = true;
        }
        if !path_hint && let Some(cmd) = Self::command_not_found(&all) {
            hints.push(format!("`{cmd}` isn't installed or isn't on PATH: install it (Setup) or fix the command"));
        }
        // Names only: values stay inside env_for and are dropped here.
        let set: Vec<String> = self.env_for(&p, &s, &p.run_env).map(|m| m.into_keys().collect()).unwrap_or_default();
        let missing: Vec<String> = Self::missing_env_names(&all.join("\n")).into_iter().filter(|n| !set.contains(n)).collect();
        for n in &missing {
            hints.push(format!("{n} isn't set: add it on the Keys and settings tab"));
        }
        if text.contains("eaddrinuse") || text.contains("address already in use") {
            hints.push("the port is taken by another process: see Ports, or change the service's port".into());
        }
        if let Some(port) = s.port
            && port < 1024
            && (all_lower.contains("eacces") || all_lower.contains("permission denied"))
        {
            hints.push(format!("port {port} needs admin rights: use a port of 1024 or above (for example 3000 or 8080)"));
        }
        if text.contains("cannot find module") || text.contains("modulenotfounderror") || text.contains("no module named") {
            hints.push("dependencies are missing: run the install (npm install / uv sync / pip install -r requirements.txt)".into());
        }
        if all_lower.contains("requires a different python") || (all_lower.contains("requires-python") && all_lower.contains("not in")) {
            hints.push("this project needs a different Python version than the one installed: install the version it asks for".into());
        }
        if text.contains("econnrefused") || text.contains("connection refused") {
            hints.push("a dependency isn't reachable: check its database connection (connect it on the canvas)".into());
        }
        if !Path::new(&p.path).join(&s.cwd).is_dir() {
            hints.push(format!("working folder `{}` does not exist", s.cwd));
        }
        if let Some(port) = s.port
            && v.state == State::Starting
            && !platform::port_open(port)
        {
            hints.push(format!("still waiting for port {port}: the app may listen on another port (set it in the service)"));
        }
        Ok(json!({"service": s.name, "state": v.state, "exitCode": v.exit_code, "restarts": v.restarts, "recentErrors": errors, "missingEnv": missing, "hints": hints}))
    }

    /// The last `max` distinct error lines, oldest first: a crash loop prints the same stack trace on every restart,
    /// so repeats collapse to their newest occurrence.
    fn recent_distinct_errors<'a>(lines: impl DoubleEndedIterator<Item = &'a str>, max: usize) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        for l in lines.rev() {
            let t = l.trim();
            if t.is_empty() || out.iter().any(|x| x == t) {
                continue;
            }
            out.push(t.to_string());
            if out.len() >= max {
                break;
            }
        }
        out.reverse();
        out
    }

    /// The command a shell or Windows said it couldn't find ("sh: 1: foo: not found", "bash: foo: command not found",
    /// "'foo' is not recognized as an internal or external command").
    fn command_not_found(lines: &[&str]) -> Option<String> {
        for l in lines.iter().rev() {
            let t = l.trim();
            if let Some(i) = t.find(" is not recognized as an internal or external command") {
                let name = t[..i].trim().trim_matches(|c| c == '\'' || c == '"');
                if !name.is_empty() {
                    return Some(name.to_string());
                }
            }
            let rest = t.strip_suffix(": command not found").or_else(|| t.strip_suffix(": not found"));
            if let Some(rest) = rest
                && (t.starts_with("sh:") || t.starts_with("bash:") || t.starts_with("zsh:") || t.starts_with("/bin/sh:"))
            {
                let name = rest.rsplit(": ").next().unwrap_or("").trim();
                if !name.is_empty() && !name.contains(' ') && name.parse::<u32>().is_err() {
                    return Some(name.to_string());
                }
            }
        }
        None
    }

    /// Environment variable names the app's output says are missing, in first-seen order. Pure text matching over
    /// shapes like "X is not set", "Missing X", "missing environment variable X", "X must be set", Python
    /// `KeyError: 'X'`, pydantic's "x\n  Field required", "environment variable X not found". A name is an
    /// UPPER_SNAKE token of 3+ chars; common all-caps words (ERROR, HTTP, JSON...) never count.
    fn missing_env_names(text: &str) -> Vec<String> {
        const STOP: &[&str] = &[
            "ERROR", "ERR", "WARN", "WARNING", "INFO", "DEBUG", "TRACE", "FATAL", "PANIC", "HTTP", "HTTPS", "JSON", "XML", "HTML", "GET", "POST", "PUT", "DELETE", "PATCH", "HEAD", "OPTIONS", "API", "URL", "URI", "SQL", "NULL", "NIL", "NONE", "TRUE", "FALSE", "UTF", "EOF", "TLS", "SSL", "CORS", "CSRF", "JWT", "TCP", "UDP", "DNS", "CPU", "RAM", "THE", "AND", "NOT", "FOR", "ENV", "VAR", "KEY", "TODO", "NOTE", "UUID", "ID", "OK", "KEYERROR",
        ];
        // Strong shapes name an env var outright; weak ones ("Missing X", "X is required") need an env-looking name
        // (has an underscore) or the line has to talk about the environment.
        const AFTER_STRONG: &[&str] = &["is not set", "isn't set", "not set", "must be set", "must be defined", "is not defined in the environment", "environment variable", "env var", "not found in environment", "not found in env", "is missing from the environment", "is unset", "is empty or not set"];
        const AFTER_WEAK: &[&str] = &["is required", "is undefined", "is not defined", "is missing", "missing", "required", "not provided", "was not provided", "is empty"];
        // "environment variable X" alone only counts when the line also says it is missing ("... X not found").
        const BEFORE_ENV: &[&str] = &["environment variable", "environment var", "env variable", "env var", "envvar"];
        const MISSINGISH: &[&str] = &["missing", "not found", "not set", "required", "undefined", "not defined", "must be set", "not present", "unset", "not provided"];
        const BEFORE_STRONG: &[&str] = &["missing environment variable", "missing env var", "missing required environment variable", "missing required env var", "required environment variable", "please set", "you must set"];
        const BEFORE_WEAK: &[&str] = &["missing", "missing required", "keyerror", "os.environ"];
        fn is_name_char(c: u8) -> bool {
            c.is_ascii_alphanumeric() || c == b'_'
        }
        fn trim_end_noise(s: &str) -> &str {
            s.trim_end_matches(|c: char| c.is_whitespace() || "'\"`:=([{".contains(c))
        }
        fn trim_start_noise(s: &str) -> &str {
            s.trim_start_matches(|c: char| c.is_whitespace() || "'\"`)]}".contains(c))
        }
        let mut out: Vec<String> = vec![];
        fn add(n: &str, out: &mut Vec<String>) {
            if !STOP.contains(&n) && !out.iter().any(|x| x == n) {
                out.push(n.to_string());
            }
        }
        let lines: Vec<&str> = text.lines().collect();
        for (li, line) in lines.iter().enumerate() {
            if line.trim_start().starts_with("[forge]") {
                continue;
            }
            let lower = line.to_ascii_lowercase();
            let b = line.as_bytes();
            let envish = lower.contains("env") || lower.contains("variable");
            let missingish = MISSINGISH.iter().any(|m| lower.contains(m));
            // "Missing required environment variables: A, B, C": every name after the colon.
            let list_from = ["environment variables", "env vars", "env variables"]
                .iter()
                .filter_map(|k| lower.find(k).map(|i| i + k.len()))
                .find(|&i| (lower.contains("missing") || lower.contains("not set") || lower.contains("required")) && lower[i..].trim_start().starts_with(':'));
            let mut i = 0;
            while i < b.len() {
                if !b[i].is_ascii_uppercase() || (i > 0 && is_name_char(b[i - 1])) {
                    i += 1;
                    continue;
                }
                let mut j = i;
                while j < b.len() && (b[j].is_ascii_uppercase() || b[j].is_ascii_digit() || b[j] == b'_') {
                    j += 1;
                }
                // Must end at a word boundary (not "STRIPEkey") and be 3+ chars.
                let bounded = j >= b.len() || !is_name_char(b[j]);
                let name = &line[i..j];
                if bounded && name.len() >= 3 && !name.ends_with('_') {
                    let before = trim_end_noise(&lower[..i]);
                    let after = trim_start_noise(&lower[j..]);
                    let snake = name.contains('_');
                    let strong = AFTER_STRONG.iter().any(|p| after.starts_with(p)) || BEFORE_STRONG.iter().any(|p| before.ends_with(p)) || (missingish && BEFORE_ENV.iter().any(|p| before.ends_with(p)));
                    let weak = AFTER_WEAK.iter().any(|p| after.starts_with(p)) || BEFORE_WEAK.iter().any(|p| before.ends_with(p));
                    let listed = list_from.is_some_and(|k| i >= k);
                    if strong || listed || (weak && (snake || envish)) {
                        add(name, &mut out);
                    }
                }
                i = j.max(i + 1);
            }
            // pydantic: the field name sits alone on the line before "Field required" (v1 and v2).
            let next = lines.get(li + 1).map(|l| l.trim().to_ascii_lowercase()).unwrap_or_default();
            let t = line.trim();
            if next.starts_with("field required") && t.len() >= 3 && t.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') && t.as_bytes()[0].is_ascii_alphabetic() {
                add(&t.to_ascii_uppercase(), &mut out);
            }
        }
        out
    }

    /// What the project needs from this computer: the tools its commands use, Docker for its databases.
    pub fn requirements(&self, project: &str) -> R<Value> {
        let p = self.project(project)?;
        let mut tools: BTreeMap<String, bool> = BTreeMap::new();
        for s in self.store.services(Some(&p.id)) {
            let mut words = s.command.split_whitespace();
            let mut w = words.next().unwrap_or("");
            if w == "env" || w.contains('=') {
                w = words.find(|x| !x.contains('=')).unwrap_or("");
            }
            let w = w.trim_start_matches("./");
            if !w.is_empty() && !w.contains('/') {
                tools.insert(w.to_string(), platform::which(w).is_some() || Path::new(&p.path).join(&s.cwd).join(w).is_file());
            }
        }
        let needs_docker = !self.store.edges(Some(&p.id)).is_empty();
        if needs_docker {
            tools.insert("docker".into(), containers::engine().is_some());
        }
        let missing: Vec<&String> = tools.iter().filter(|(_, ok)| !**ok).map(|(k, _)| k).collect();
        Ok(json!({"project": p.id, "tools": tools, "missing": missing, "ready": missing.is_empty()}))
    }

    // background loops: auto-link, idle containers, idle exit ----------------------------------------------------

    pub fn spawn_background(&self, idle_exit: bool) {
        crate::ext::background(self);
        // Projects with a forge.toml: read when the engine starts and again whenever the file changes on disk.
        let me = self.clone();
        std::thread::spawn(move || {
            loop {
                crate::setupfile::tick(&me);
                std::thread::sleep(Duration::from_secs(5));
            }
        });
        crate::update::background(self);
        crate::health::background(self);
        let me = self.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(20));
            let mut n: u64 = 0;
            loop {
                // Every 10th sweep (about 10 minutes) also reads Claude Code's and the editors' recents.
                let rec = if n.is_multiple_of(10) { crate::recents::all(&platform::home()) } else { vec![] };
                me.autolink_sweep_with(&rec);
                n += 1;
                std::thread::sleep(Duration::from_secs(60));
            }
        });
        let me = self.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(60));
                me.idle_tick(idle_exit);
            }
        });
    }

    /// Folders under the project roots that look like projects, settled for 2 minutes, get imported.
    /// Folders the user removed from Forge: auto-import leaves them alone until they are added again by hand.
    fn autolink_ignored(&self) -> Vec<String> {
        self.store.setting("autolinkIgnore").and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default()
    }

    fn set_autolink_ignored(&self, path: &str, ignored: bool) {
        let mut list = self.autolink_ignored();
        let had = list.iter().any(|x| x == path);
        if ignored == had {
            return;
        }
        list.retain(|x| x != path);
        if ignored {
            list.push(path.to_string());
        }
        let _ = self.store.set_setting("autolinkIgnore", &json!(list));
    }

    /// The sweep with no recents: ids of the projects it added.
    #[cfg(test)]
    #[cfg_attr(not(unix), allow(dead_code))] // only the Unix tests use it
    pub fn autolink_sweep(&self) -> Vec<String> {
        self.autolink_sweep_with(&[]).0
    }

    /// Projects in the project folders (3 levels deep) that settled for 2 minutes are imported when auto-link is on;
    /// folders the person already saw in the Bring list (and left there) or removed are not. Recents outside the
    /// folders are only recorded as found, never imported. Returns (added ids, new found count).
    pub fn autolink_sweep_with(&self, recents: &[crate::recents::Recent]) -> (Vec<String>, usize) {
        use crate::bring;
        let auto = self.store.setting("autoLink").and_then(|v| v.as_bool()).unwrap_or(true);
        let mut known: Vec<String> = self.store.projects().into_iter().map(|p| p.path).collect();
        known.extend(self.autolink_ignored());
        let all_rows = bring::rows(self);
        let offered: std::collections::BTreeSet<String> = all_rows.iter().filter(|(_, s, _)| s != "imported").map(|(c, _, _)| c.path.clone()).collect();
        let mut recorded: std::collections::BTreeSet<String> = all_rows.into_iter().map(|(c, _, _)| c.path).collect();
        let roots: Vec<PathBuf> = self.all_roots().into_iter().map(|(_, r)| r).filter(|r| r.is_dir()).collect();
        let w = bring::walk(&roots, bring::Budget::normal());
        let cache = crate::ext::setup::preflight::ProbeCache::default();
        let mut added = vec![];
        let mut names = vec![];
        let mut found_names = vec![];
        for f in w.found {
            if known.contains(&f.path) || offered.contains(&f.path) {
                continue;
            }
            let settled = std::fs::metadata(&f.path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d > Duration::from_secs(120));
            if !settled {
                continue;
            }
            if auto && f.worktree_of.is_none() {
                if let Ok(p) = self.add_project(&f.path) {
                    bring::record(self, &bring::Candidate { path: f.path.clone(), name: p.name.clone(), place: f.place.clone(), sources: vec!["folder".into()], ..Default::default() }, Some("imported"));
                    names.push(p.name.clone());
                    added.push(p.id);
                }
            } else {
                let c = bring::candidate(&f, &["folder".into()], None, &cache);
                found_names.push(c.name.clone());
                bring::record(self, &c, None);
            }
        }
        // Recents outside the folders: offered, never imported.
        for r in recents {
            let p = Path::new(&r.path);
            if !p.is_dir() || platform::is_cloud_synced(p) || !scout::looks_like_project(p) {
                continue;
            }
            let path = bring::norm(p);
            if known.contains(&path) || recorded.contains(&path) || roots.iter().any(|x| p.starts_with(x)) {
                continue;
            }
            recorded.insert(path.clone());
            let parent = p.parent().map(bring::norm).unwrap_or_default();
            let src = if r.source == "claude" { "claude" } else { "editor" };
            let c = bring::candidate(&bring::Found { path, place: parent, worktree_of: None }, &[src.to_string()], Some((r.at, r.rank, r.source)), &cache);
            found_names.push(c.name.clone());
            bring::record(self, &c, None);
        }
        if !added.is_empty() {
            self.store.add_event("projects.added", None, None, &format!("{} new project{} added from your project folders: {}", added.len(), if added.len() == 1 { "" } else { "s" }, names.join(", ")));
            bring::notice(self, "added", &names, None);
        }
        if !found_names.is_empty() {
            self.store.add_event("projects.found", None, None, &format!("{} new project{} found: {}", found_names.len(), if found_names.len() == 1 { "" } else { "s" }, found_names.join(", ")));
            bring::notice(self, "found", &found_names, None);
        }
        if !added.is_empty() || !found_names.is_empty() {
            self.bump();
        }
        (added, found_names.len())
    }

    fn idle_tick(&self, idle_exit: bool) {
        let idle_min = self.store.setting("idleMinutes").and_then(|v| v.as_u64()).unwrap_or(15);
        // Containers still needed: any running service with an edge to that kind.
        let running: Vec<(String, String)> = self.sup.all().into_iter().filter(|s| matches!(s.state, State::Running | State::Starting)).map(|s| (s.project, s.service)).collect();
        let res = self.store.resources(None);
        let svcs = self.store.services(None);
        let envs: HashMap<String, String> = self.running_env.lock().unwrap().clone();
        let mut needed: Vec<String> = vec![];
        for e in self.store.edges(None) {
            let Some(s) = svcs.iter().find(|s| s.id == e.service_id) else { continue };
            // Only connections of the environment it was started in keep a container up.
            if running.iter().any(|(p, n)| *p == s.project_id && *n == s.name)
                && envs.get(&s.project_id).is_some_and(|env| crate::deps::applies(&e.envs, env))
                && let Some(r) = res.iter().find(|r| r.id == e.resource_id)
            {
                needed.push(r.kind.clone());
            }
        }
        let mut used = self.container_used.lock().unwrap();
        for k in &needed {
            used.insert(k.clone(), Instant::now());
        }
        let stale: Vec<String> = used.iter().filter(|(k, t)| !needed.contains(k) && t.elapsed() > Duration::from_secs(idle_min * 60)).map(|(k, _)| k.clone()).collect();
        for k in stale {
            used.remove(&k);
            if self.containers.stop(&k).is_ok() {
                self.store.add_event("container.idle-stop", None, Some(&k), &format!("stopped {k}: unused for {idle_min} min"));
            }
        }
        let any_container = !used.is_empty();
        drop(used);
        // The daemon itself is on demand too: nothing running, no client for idle_min, nothing to keep alive.
        let quiet = crate::logs::now_ms().saturating_sub(self.last_client.load(Ordering::Relaxed)) > idle_min * 60_000;
        // A setup run counts as someone watching: the agent talks to Forge, and the person may only be in its terminal.
        let setup_run = crate::ext::setup::agentsetup::is_active(self);
        if idle_exit && self.sup.running_count() == 0 && !any_container && quiet && !setup_run && self.started.elapsed() > Duration::from_secs(300) {
            self.store.add_event("forge.idle-exit", None, None, "Forge stopped: nothing running and nobody watching");
            std::process::exit(0);
        }
        // Memory: log rings of services stopped half an hour ago go, and freed heap goes back to the system.
        self.logs.sweep();
        crate::trim_memory();
    }

    pub fn shutdown(&self) {
        self.sup.stop_all();
    }
}

/// This computer's id: 16 random bytes, made on first use (backups tell computers apart by it).
pub fn my_id(e: &Engine) -> String {
    if let Some(id) = e.store.setting("remote.deviceId").and_then(|v| v.as_str().map(String::from)).filter(|s| s.len() == 32) {
        return id;
    }
    let id = crate::vault::hex(&crate::vault::random_bytes::<16>());
    let _ = e.store.set_setting("remote.deviceId", &serde_json::json!(id));
    id
}

/// This computer's name: the one the person gave it, else the host name.
pub fn my_name(e: &Engine) -> String {
    if let Some(n) = e.store.setting("remote.name").and_then(|v| v.as_str().map(String::from)).filter(|s| !s.is_empty()) {
        return n;
    }
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|s| s.trim().to_string()))
        .or_else(|| std::env::var("HOSTNAME").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "this computer".into())
}

/// How a start goes: `force` starts through blockers; `confirm` is the person's yes for a production environment
/// (taken only from the window). `checked`: readiness already ran for this start.
#[derive(Clone, Copy, Debug, Default)]
pub struct StartOpts {
    pub force: bool,
    pub confirm: bool,
    pub(crate) checked: bool,
    /// The request came from the window (kept for a switch that runs on in the background).
    pub(crate) window: bool,
    /// Starting again what ran before a failed switch: no guard.
    pub(crate) trusted: bool,
}

/// How long a second start / stop / switch of the same project waits for the first.
const LOCK_WAIT: Duration = Duration::from_secs(3);

thread_local! {
    /// Project locks this thread holds (engine + project), so a switch can stop and start under its own lock.
    static HELD: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// A project's lock, released when dropped (a nested one releases nothing).
struct ProjectLock {
    locks: Arc<Mutex<HashMap<String, String>>>,
    key: String,
    nested: bool,
}

impl Drop for ProjectLock {
    fn drop(&mut self) {
        if self.nested {
            return;
        }
        if let Some((_, pid)) = self.key.split_once(':') {
            self.locks.lock().unwrap().remove(pid);
        }
        let k = self.key.clone();
        HELD.with(|h| h.borrow_mut().retain(|x| *x != k));
    }
}

/// A password Forge can hand back to a container (what `vault::password` makes: letters and digits).
fn safe_password(p: &str) -> bool {
    !p.is_empty() && p.len() <= 128 && p.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// What a start did.
#[derive(Clone, Debug, Default, Serialize)]
pub struct StartReport {
    pub env: String,
    pub started: Vec<String>,
    /// Hooks run, in order.
    pub ran: Vec<String>,
    /// What is worth knowing but didn't stop it.
    pub notes: Vec<String>,
}

/// Why a start didn't happen: one line, and the blockers when that is what stopped it.
#[derive(Clone, Debug)]
pub struct StartError {
    pub message: String,
    pub blockers: Vec<profiles::Blocker>,
}

impl From<String> for StartError {
    fn from(message: String) -> Self {
        StartError { message, blockers: vec![] }
    }
}

/// `connect`'s extras: `envs` (names or slugs; None keeps what the connection had), `derive` (name -> template),
/// `buckets` (s3 only). None keeps what an existing connection had.
#[derive(Clone, Debug, Default)]
pub struct ConnectOpts {
    pub envs: Option<Vec<String>>,
    pub derive: Option<BTreeMap<String, String>>,
    pub buckets: Option<Vec<String>>,
    /// Overwrite a value Forge didn't set (the window only).
    pub replace: bool,
    pub(crate) window: bool,
}

impl ConnectOpts {
    /// From a request: `envs` (list or "a, b"), `derive` ({NAME: template}), `buckets` (list). Absent keys: None.
    pub fn from_json(b: &Value) -> R<ConnectOpts> {
        Ok(ConnectOpts {
            envs: b.get("envs").filter(|v| !v.is_null()).map(crate::deps::envs_from_json),
            derive: b.get("derive").filter(|v| !v.is_null()).map(profiles::parse_derive).transpose()?,
            buckets: b.get("buckets").filter(|v| !v.is_null()).map(profiles::parse_buckets).transpose()?,
            replace: b.get("replace").and_then(|v| v.as_bool()).unwrap_or(false),
            window: false,
        })
    }
}

impl StartOpts {
    /// `force` and `confirm` from a request (`confirm` counts only from the window: see `production_guard`).
    pub fn from_json(b: &Value) -> StartOpts {
        let flag = |k: &str| b.get(k).and_then(|v| v.as_bool()).unwrap_or(false);
        StartOpts { force: flag("force"), confirm: flag("confirm"), ..Default::default() }
    }
}

/// The vault environments a connection's URL lives in: its environments, or `dev` (as before) when it has none.
pub fn vault_envs(envs: &[String]) -> Vec<String> {
    if envs.is_empty() { vec!["dev".to_string()] } else { envs.to_vec() }
}

/// What the engine asks of the containers (tenants, buckets). `Containers` is the real one.
pub trait Tenants: Send + Sync {
    fn ensure(&self, kind: &str) -> R<()>;
    fn provision_with(&self, kind: &str, project: &str, password: Option<&str>) -> R<String>;
    fn tenant_ok(&self, kind: &str, project: &str) -> R<bool>;
    fn deprovision(&self, kind: &str, project: &str) -> R<()>;
    /// The resource's info (its port and container name).
    fn info(&self, kind: &str) -> Value;
    /// The container's port on this computer.
    fn port(&self, kind: &str) -> u16;
    /// Makes an S3 bucket in this kind's container (one that is there already is fine).
    fn create_bucket(&self, kind: &str, bucket: &str) -> R<()>;
}

impl Tenants for Containers {
    fn ensure(&self, kind: &str) -> R<()> {
        Containers::ensure(self, kind)
    }
    fn provision_with(&self, kind: &str, project: &str, password: Option<&str>) -> R<String> {
        match password {
            Some(_) => Containers::provision_with(self, kind, project, password),
            None => Containers::provision(self, kind, project),
        }
    }
    fn tenant_ok(&self, kind: &str, project: &str) -> R<bool> {
        Containers::tenant_ok(self, kind, project)
    }
    fn deprovision(&self, kind: &str, project: &str) -> R<()> {
        Containers::deprovision(self, kind, project)
    }
    fn info(&self, kind: &str) -> Value {
        json!({"port": self.port_of(kind), "container": containers::name_of(kind)})
    }
    fn port(&self, kind: &str) -> u16 {
        self.port_of(kind)
    }
    fn create_bucket(&self, kind: &str, bucket: &str) -> R<()> {
        let at = format!("http://127.0.0.1:{}/{bucket}", self.port_of(kind));
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(15))).http_status_as_error(false).build().into();
        let r = agent.put(&at).send_empty().map_err(|x| x.to_string())?;
        match r.status().as_u16() {
            200..=299 | 409 => Ok(()),
            c => Err(format!("S3 answered {c}")),
        }
    }
}

fn to_service(project: &str, s: &scout::ScoutService) -> Service {
    Service {
        id: format!("{project}:{}", s.name),
        project_id: project.into(),
        name: s.name.clone(),
        kind: s.kind.clone(),
        command: s.command.clone(),
        cwd: s.cwd.clone(),
        port: s.port,
        framework: s.framework.clone(),
        stack: Some(s.stack.clone()),
        internal_only: false,
    }
}

pub fn default_env_name(kind: &str) -> &'static str {
    match kind {
        "postgres" | "mysql" => "DATABASE_URL",
        "valkey" => "REDIS_URL",
        "mongo" => "MONGODB_URI",
        "mailpit" => "SMTP_URL",
        "kafka" => "KAFKA_BROKERS",
        "rabbitmq" => "AMQP_URL",
        "nats" => "NATS_URL",
        "meilisearch" => "MEILI_URL",
        "clickhouse" => "CLICKHOUSE_URL",
        _ => "SERVICE_URL",
    }
}

/// `\\?\C:\x` (what canonicalize gives on Windows) -> `C:\x`.
/// The vault server's address as it is stored: `https://`, or `http://` only to this computer. Empty clears it.
fn strip_unc(p: &str) -> String {
    p.strip_prefix(r"\\?\").unwrap_or(p).to_string()
}

pub fn run_once(cmd: &str, cwd: &Path, timeout: Duration) -> R<(i32, String)> {
    let mut c = platform::shell_for(cmd, cwd)?;
    c.current_dir(cwd);
    supervisor::run_capture(&mut c, timeout)
}

/// A system folder (`/etc`, `/usr`, ...), a drive's root, a Windows system or whole-user folder (`/mnt/c`,
/// `/mnt/c/Users`, `/mnt/c/Users/<name>`, `/mnt/c/Windows`), or the root itself: never a project (L12).
fn system_or_whole_home(p: &Path) -> bool {
    use std::path::Component;
    let parts: Vec<String> = p.components().filter_map(|c| if let Component::Normal(x) = c { Some(x.to_string_lossy().to_lowercase()) } else { None }).collect();
    const SYSTEM: [&str; 13] = ["etc", "usr", "bin", "sbin", "lib", "lib32", "lib64", "boot", "dev", "proc", "sys", "root", "run"];
    const WIN: [&str; 6] = ["windows", "program files", "program files (x86)", "programdata", "$recycle.bin", "system volume information"];
    match parts.as_slice() {
        [] => true,
        [first, ..] if SYSTEM.contains(&first.as_str()) => true,
        [mnt, rest @ ..] if mnt == "mnt" => match rest {
            [] | [_] => true,
            [_, second, tail @ ..] if WIN.contains(&second.as_str()) => { let _ = tail; true }
            [_, users] | [_, users, _] if users == "users" => true,
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn removed_projects_stay_removed() {
        let tmp = std::env::temp_dir().join(format!("forge-ign-{}", crate::vault::random_hex(4)));
        let root = tmp.join("projects");
        let app = root.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("package.json"), r#"{"scripts":{"dev":"node x.js"}}"#).unwrap();
        // Settled for auto-import: last changed long ago.
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::open(&app).unwrap().set_modified(old).unwrap();
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::api::as_window(|| e.patch_settings(&json!({"projectFolders": {"personal": root.to_string_lossy()}}))).unwrap();
        assert_eq!(e.autolink_sweep().len(), 1, "picked up");
        let id = e.store.projects()[0].id.clone();
        e.remove_project(&id, false).unwrap();
        assert!(e.autolink_sweep().is_empty(), "not brought back after a remove");
        e.add_project(&app.to_string_lossy()).unwrap();
        e.remove_project(&id, false).unwrap();
        e.add_project(&app.to_string_lossy()).unwrap();
        assert_eq!(e.store.projects().len(), 1, "adding by hand works again");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[test]
    fn autolink_walks_deeper_and_counts_found() {
        let tmp = std::env::temp_dir().join(format!("forge-deep-{}", crate::vault::random_hex(4)));
        let root = tmp.join("projects");
        let deep = root.join("client-a").join("api");
        let outside = tmp.join("elsewhere").join("tool");
        for d in [&deep, &outside] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("package.json"), r#"{"scripts":{"dev":"node x.js"}}"#).unwrap();
            let old = std::time::SystemTime::now() - Duration::from_secs(3600);
            std::fs::File::open(d).unwrap().set_modified(old).unwrap();
        }
        let e = Engine::open(tmp.join("d")).unwrap();
        crate::api::as_window(|| e.patch_settings(&json!({"projectFolders": {"personal": root.to_string_lossy()}}))).unwrap();
        let rec = vec![crate::recents::Recent { path: outside.to_string_lossy().into_owned(), source: "claude", at: Some(store::now()), rank: 0 }];
        let (added, found) = e.autolink_sweep_with(&rec);
        assert_eq!(added.len(), 1, "depth 2 under a root is imported");
        assert_eq!(e.store.projects()[0].name, "api");
        assert_eq!(found, 1, "the recent outside is only found");
        assert_eq!(crate::bring::found_count(&e), 1);
        assert_eq!(e.store.projects().len(), 1, "not imported");
        assert_eq!(e.autolink_sweep_with(&rec), (vec![], 0), "nothing new the second time");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn add_project_with_group_and_queue() {
        let tmp = std::env::temp_dir().join(format!("forge-addq-{}", crate::vault::random_hex(4)));
        let a = tmp.join("a");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join("package.json"), r#"{"scripts":{"dev":"node x.js"}}"#).unwrap();
        let e = Engine::open(tmp.join("d")).unwrap();
        let g = e.create_group("Shop", &[]).unwrap();
        let p = e.add_project_with(&a.to_string_lossy(), AddOpts { group: Some(g.id.clone()), index: false }).unwrap();
        assert_eq!(p.group_id.as_deref(), Some("shop"));
        assert!(crate::codeindex::queued(&e.store).is_empty(), "index: false queues nothing");
        let b = tmp.join("b");
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("main.go"), "package main").unwrap();
        std::fs::write(b.join("go.mod"), "module b").unwrap();
        let p2 = e.add_project_with(&b.to_string_lossy(), AddOpts { group: Some("no-such-group".into()), index: true }).unwrap();
        assert_eq!(p2.group_id, None, "an unknown group is ignored");
        // Indexed by the one worker (queued, then done).
        let end = Instant::now() + Duration::from_secs(20);
        while !crate::codeindex::queued(&e.store).is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn pending_databases_wait_for_start() {
        let tmp = std::env::temp_dir().join(format!("forge-pend-{}", crate::vault::random_hex(4)));
        let a = tmp.join("a");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::write(a.join("package.json"), r#"{"scripts":{"dev":"node x.js"}}"#).unwrap();
        let e = Engine::open(tmp.join("d")).unwrap();
        let p = e.add_project(&a.to_string_lossy()).unwrap();
        e.store.set_setting(&format!("pendingDatabases:{}", p.id), &json!([{"kind": "no-such-db", "envName": "X_URL", "service": "app"}])).unwrap();
        e.make_pending_databases(&p);
        assert!(e.store.setting(&format!("pendingDatabases:{}", p.id)).is_some(), "a failed one stays for the next start");
        e.remove_project(&p.id, false).unwrap();
        assert!(e.store.setting(&format!("pendingDatabases:{}", p.id)).is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn finds_missing_env_names() {
        let names = |t: &str| Engine::missing_env_names(t);
        assert_eq!(names("Error: STRIPE_SECRET_KEY is not set\nif (!key) { throw new Error('STRIPE_SECRET_KEY is not set'); }"), vec!["STRIPE_SECRET_KEY"]);
        assert_eq!(names("Error: DATABASE_URL is required"), vec!["DATABASE_URL"]);
        assert_eq!(names("Missing OPENAI_API_KEY"), vec!["OPENAI_API_KEY"]);
        assert_eq!(names("Error: missing environment variable JWT_SECRET"), vec!["JWT_SECRET"]);
        assert_eq!(names("panicked at 'REDIS_URL must be set'"), vec!["REDIS_URL"]);
        assert_eq!(names("TypeError: process.env.API_TOKEN is undefined"), vec!["API_TOKEN"]);
        assert_eq!(names("    raise KeyError(key) from None\nKeyError: 'SENTRY_DSN'"), vec!["SENTRY_DSN"]);
        assert_eq!(names("1 validation error for Settings\nstripe_secret_key\n  Field required [type=missing, input_value={}, input_type=dict]"), vec!["STRIPE_SECRET_KEY"]);
        assert_eq!(names("pydantic.error_wrappers.ValidationError: 1 validation error for Settings\nSECRET_KEY\n  field required (type=value_error.missing)"), vec!["SECRET_KEY"]);
        assert_eq!(names("error: environment variable MAILGUN_KEY not found"), vec!["MAILGUN_KEY"]);
        assert_eq!(names("Error: env var SMTP_HOST not set"), vec!["SMTP_HOST"]);
        assert!(names("Error: env var PORT is not a number").is_empty(), "set but invalid is not missing");
        assert_eq!(names("PORT is not set"), vec!["PORT"]);
        assert_eq!(names("Missing required environment variables: AWS_REGION, S3_BUCKET"), vec!["AWS_REGION", "S3_BUCKET"]);
        assert_eq!(names("NODE_ENV is not set, defaulting\nAPP_KEY must be set"), vec!["NODE_ENV", "APP_KEY"]);
    }

    #[test]
    fn missing_env_ignores_false_positives() {
        let names = |t: &str| Engine::missing_env_names(t);
        assert!(names("ERROR: something broke in GET /api/users (HTTP 500)").is_empty());
        assert!(names("SyntaxError: Unexpected token in JSON at position 0").is_empty());
        assert!(names("Missing CSRF token").is_empty(), "plain word after Missing, no env context");
        assert!(names("Missing TIMEOUT for request").is_empty(), "no underscore and no env words");
        assert!(names("NODE_ENV=production listening on 3000").is_empty());
        assert!(names("const key = process.env.STRIPE_SECRET_KEY;").is_empty(), "a source line is not a report");
        assert!(names("Error: STRIPEkey is not set").is_empty());
        assert!(names("[forge] STRIPE_SECRET_KEY is not set").is_empty());
        assert!(names("MAX_ is required").is_empty());
    }

    #[test]
    fn dedupes_recent_errors() {
        let lines = ["Error: A", "at x", "Error: A", "at x", "Error: B", "Error: A"];
        assert_eq!(Engine::recent_distinct_errors(lines.into_iter(), 8), vec!["at x", "Error: B", "Error: A"]);
        let many: Vec<String> = (0..20).map(|i| format!("e{i}")).collect();
        let got = Engine::recent_distinct_errors(many.iter().map(String::as_str), 8);
        assert_eq!(got.len(), 8);
        assert_eq!(got.first().map(String::as_str), Some("e12"));
        assert_eq!(got.last().map(String::as_str), Some("e19"));
    }

    #[test]
    fn finds_command_not_found() {
        assert_eq!(Engine::command_not_found(&["sh: 1: uvicorn: not found"]).as_deref(), Some("uvicorn"));
        assert_eq!(Engine::command_not_found(&["bash: pnpm: command not found"]).as_deref(), Some("pnpm"));
        assert_eq!(Engine::command_not_found(&["'bun' is not recognized as an internal or external command,"]).as_deref(), Some("bun"));
        assert_eq!(Engine::command_not_found(&["Error: page not found"]), None);
    }

    #[test]
    fn installs_dependencies_once() {
        let tmp = std::env::temp_dir().join(format!("forge-inst-{}", crate::vault::random_hex(4)));
        let web = tmp.join("apps").join("web");
        std::fs::create_dir_all(&web).unwrap();
        std::fs::write(web.join("package.json"), "{}").unwrap();
        assert_eq!(Engine::install_first_impl(&tmp, &web).as_deref(), Some("npm install"));
        std::fs::write(tmp.join("pnpm-lock.yaml"), "").unwrap();
        assert_eq!(Engine::install_first_impl(&tmp, &web).as_deref(), Some("pnpm install"), "workspace lockfile at the root");
        std::fs::create_dir_all(tmp.join("node_modules")).unwrap();
        assert_eq!(Engine::install_first_impl(&tmp, &web), None, "workspace node_modules at the root");
        let py = tmp.join("py");
        std::fs::create_dir_all(&py).unwrap();
        std::fs::write(py.join("pyproject.toml"), "[project]\nname='x'\n").unwrap();
        assert_eq!(Engine::install_first_impl(&tmp, &py), None, "not a uv project");
        std::fs::write(py.join("uv.lock"), "").unwrap();
        assert_eq!(Engine::install_first_impl(&tmp, &py).as_deref(), Some("uv sync"));
        std::fs::create_dir_all(py.join(".venv")).unwrap();
        assert_eq!(Engine::install_first_impl(&tmp, &py), None);
        let _ = std::fs::remove_dir_all(&tmp);
    }
    #[test]
    fn import_start_stop_link() {
        let tmp = std::env::temp_dir().join(format!("forge-eng-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("proj").join("demo-app");
        std::fs::create_dir_all(&proj).unwrap();
        let cmd = if cfg!(windows) { "echo SECRET_LEN=%MY_SECRET% & ping -n 30 127.0.0.1 >NUL" } else { "echo SECRET_LEN=${#MY_SECRET} API=$API_URL; sleep 30" };
        std::fs::write(proj.join("package.json"), format!(r#"{{"scripts":{{"dev":"{cmd}"}}}}"#)).unwrap();
        let eng = Engine::open(tmp.join("data")).unwrap();
        let p = eng.add_project(&proj.to_string_lossy()).unwrap();
        assert_eq!(p.id, "demo-app");
        assert_eq!(eng.store.services(Some("demo-app")).len(), 1);
        eng.vault.set("project:demo-app", "dev", "MY_SECRET", "abcdef").unwrap();
        let other = eng.add_service("demo-app", "api", "x", ".", Some(4555)).unwrap();
        eng.link("demo-app", "app", "demo-app", &other.name, Some("API_URL"), "/v1").unwrap();
        eng.start("demo-app", Some("app"), None).unwrap();
        std::thread::sleep(Duration::from_millis(2600));
        let lines: Vec<String> = eng.logs.tail("demo-app", Some("app"), 50).into_iter().map(|l| l.text).collect();
        if cfg!(unix) {
            assert!(lines.iter().any(|l| l.contains("SECRET_LEN=6 API=http://localhost:4555/v1")), "{lines:?}");
        }
        assert!(eng.views()[0].running);
        eng.stop("demo-app", None).unwrap();
        assert!(!eng.views()[0].running);
        let d = eng.diagnose("demo-app", "app").unwrap();
        assert_eq!(d["service"], "app");
        let _ = std::fs::remove_dir_all(tmp);
    }
}

/// Environment profiles (track T1a): engine behaviour with a recording container layer and a fake machine (no Docker,
/// no AWS, no real `forge-*` container is touched).
#[cfg(all(test, unix))]
pub(crate) mod t1a_support {
    pub(crate) use super::t1a::{Fake, done, opts, profile, setup, up, val};
}

#[cfg(all(test, unix))]
mod t1a {
    use super::*;
    use crate::ext::envplus::profiles::Probe;

    /// Tenants in memory and a machine whose answers the test sets.
    pub(crate) struct Fake {
        pub(crate) calls: Mutex<Vec<String>>,
        pub(crate) tenants: Mutex<HashMap<(String, String), String>>,
        buckets: Mutex<Vec<String>>,
        pub(crate) docker: Mutex<Option<bool>>,
    }

    impl Fake {
        pub(crate) fn new() -> Arc<Fake> {
            Arc::new(Fake { calls: Default::default(), tenants: Default::default(), buckets: Default::default(), docker: Mutex::new(Some(true)) })
        }
        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Tenants for Fake {
        fn ensure(&self, kind: &str) -> R<()> {
            self.calls.lock().unwrap().push(format!("ensure {kind}"));
            if *self.docker.lock().unwrap() == Some(true) { Ok(()) } else { Err("Docker isn't answering".into()) }
        }
        fn provision_with(&self, kind: &str, project: &str, password: Option<&str>) -> R<String> {
            // As the real one: only letters and digits are taken back.
            if password.is_some_and(|p| !super::safe_password(p)) {
                return Err("that password can't be reused".into());
            }
            self.calls.lock().unwrap().push(format!("provision {kind} {}", if password.is_some() { "keep" } else { "new" }));
            let pw = password.map(String::from).unwrap_or_else(|| format!("fakepw{}", crate::vault::random_hex(6)));
            self.tenants.lock().unwrap().insert((kind.into(), project.into()), pw.clone());
            let t = containers::tenant(project);
            Ok(match containers::split_kind(kind).0 {
                "s3" => "http://127.0.0.1:18045".into(),
                "valkey" => format!("redis://{t}:{pw}@127.0.0.1:18079"),
                _ => format!("postgres://{t}:{pw}@127.0.0.1:18032/{t}_dev"),
            })
        }
        fn tenant_ok(&self, kind: &str, project: &str) -> R<bool> {
            Ok(self.tenants.lock().unwrap().contains_key(&(kind.to_string(), project.to_string())))
        }
        fn deprovision(&self, kind: &str, project: &str) -> R<()> {
            self.calls.lock().unwrap().push(format!("deprovision {kind}"));
            self.tenants.lock().unwrap().remove(&(kind.to_string(), project.to_string()));
            Ok(())
        }
        fn info(&self, kind: &str) -> Value {
            json!({"container": containers::name_of(kind)})
        }
        fn port(&self, kind: &str) -> u16 {
            match containers::split_kind(kind).0 {
                "s3" => 18045,
                "valkey" => 18079,
                _ => 18032,
            }
        }
        fn create_bucket(&self, _kind: &str, bucket: &str) -> R<()> {
            self.buckets.lock().unwrap().push(bucket.into());
            Ok(())
        }
    }

    impl Probe for Fake {
        fn docker(&self) -> Option<bool> {
            *self.docker.lock().unwrap()
        }
    }

    /// An engine on a scratch folder with project `storefront` (services `api` and `worker`, both `sleep 30`) and the
    /// environments local, sandbox and test added.
    pub(crate) fn setup(tag: &str) -> (Engine, Arc<Fake>, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-t1a-{tag}-{}", crate::vault::random_hex(4)));
        let dir = tmp.join("storefront");
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = Engine::open(tmp.join("d")).unwrap();
        // An upgraded install: `connect`, `share`... are there (packages' own gating: packages::tests).
        crate::packages::install_upgraded(&e);
        let f = Fake::new();
        e.tenants = f.clone();
        e.probe = f.clone();
        let p = e.add_project_with(&dir.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
        assert_eq!(p.id, "storefront");
        for s in e.store.services(Some("storefront")) {
            e.store.delete_service(&s.id).unwrap();
        }
        // The person set these up (an agent's command waits for their say) and picked sandbox's safety once.
        crate::authority::with_caller(crate::authority::Caller::Window, || {
            e.add_service("storefront", "api", "sleep 30", ".", None).unwrap();
            e.add_service("storefront", "worker", "sleep 30", ".", None).unwrap();
        });
        for env in ["local", "sandbox", "test"] {
            crate::ext::envplus::layers::add_environment(&e, &p, env, None, None, None).unwrap();
        }
        profiles::pin_safety(&e, "storefront", "sandbox", profiles::Safety::Shared).unwrap();
        (e, f, tmp)
    }

    pub(crate) fn done(e: Engine, tmp: PathBuf) {
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    pub(crate) fn val(e: &Engine, env: &str, name: &str) -> Option<String> {
        e.vault.values("project:storefront", env).unwrap().get(name).cloned()
    }

    fn state(e: &Engine, svc: &str) -> State {
        e.sup.status("storefront", svc).map(|s| s.state).unwrap_or(State::Stopped)
    }

    pub(crate) fn up(e: &Engine, svc: &str) -> bool {
        matches!(state(e, svc), State::Running | State::Starting)
    }

    pub(crate) fn opts(envs: &[&str]) -> ConnectOpts {
        ConnectOpts { envs: Some(envs.iter().map(|x| x.to_string()).collect()), ..Default::default() }
    }

    pub(crate) fn profile(e: &Engine, env: &str, b: Value) -> Value {
        let p = e.project("storefront").unwrap();
        profiles::set(e, &p, env, &b, true).unwrap()
    }

    #[test]
    fn connect_into_two_environments_and_disconnect() {
        let (e, f, tmp) = setup("conn");
        let edge = e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["local", "Test"])).unwrap();
        assert_eq!(edge.envs, ["local", "test"], "names become slugs");
        assert!(val(&e, "local", "DATABASE_URL").is_some() && val(&e, "test", "DATABASE_URL").is_some());
        assert_eq!(val(&e, "dev", "DATABASE_URL"), None, "not dev when environments are named");
        assert_eq!(val(&e, "sandbox", "DATABASE_URL"), None);
        assert!(e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["nowhere"])).unwrap_err().contains("no environment"));
        e.disconnect(&edge.id, false).unwrap();
        assert_eq!((val(&e, "local", "DATABASE_URL"), val(&e, "test", "DATABASE_URL")), (None, None), "removed where connect put it");
        // No environments: dev, as before, and it applies everywhere.
        let edge = e.connect("storefront", "api", "shared:postgres", None).unwrap();
        assert!(edge.envs.is_empty() && val(&e, "dev", "DATABASE_URL").is_some());
        e.disconnect(&edge.id, true).unwrap();
        assert_eq!(val(&e, "dev", "DATABASE_URL"), None, "disconnect no longer hard-codes dev: it is where the URL was");
        assert!(f.calls().contains(&"deprovision postgres".to_string()));
        // A version pin is its own kind; a bad one is refused; buckets only for s3.
        let pinned = e.connect_with("storefront", "api", "shared:postgres@16", Some("PG16_URL"), &opts(&["local"])).unwrap();
        assert_eq!(pinned.resource_id, "storefront:postgres@16");
        assert!(e.connect_with("storefront", "api", "shared:postgres@NOPE!", Some("X_URL"), &opts(&["local"])).is_err());
        let b = ConnectOpts { buckets: Some(vec!["files".into()]), ..opts(&["local"]) };
        assert!(e.connect_with("storefront", "api", "shared:valkey", None, &b).unwrap_err().contains("s3"));
        done(e, tmp);
    }

    #[test]
    fn a_second_connection_keeps_the_first_url_valid() {
        let (e, f, tmp) = setup("pw");
        e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["local"])).unwrap();
        let first = val(&e, "local", "DATABASE_URL").unwrap();
        e.connect_with("storefront", "worker", "shared:postgres", Some("WORKER_DB_URL"), &opts(&["local", "test"])).unwrap();
        assert_eq!(f.calls().iter().filter(|c| c.starts_with("provision")).cloned().collect::<Vec<_>>(), ["provision postgres new", "provision postgres keep"]);
        let pw = |u: &str| containers::url_parts(u).unwrap().password;
        assert_eq!(pw(&val(&e, "test", "WORKER_DB_URL").unwrap()), pw(&first), "same password: the first URL still works");
        assert_eq!(val(&e, "local", "DATABASE_URL").unwrap(), first);
        // Two connections under one name in one environment: disconnecting one keeps the other's value.
        e.connect_with("storefront", "worker", "shared:postgres", None, &opts(&["local"])).unwrap();
        e.disconnect("storefront:worker>DATABASE_URL", false).unwrap();
        assert_eq!(val(&e, "local", "DATABASE_URL").unwrap(), first, "api still uses it");
        done(e, tmp);
    }

    #[test]
    fn derived_names_win_where_the_connection_applies() {
        let (e, _f, tmp) = setup("derive");
        let derive: BTreeMap<String, String> = [("POSTGRES_DB_HOST", "{host}"), ("POSTGRES_DB_PORT", "{port}"), ("POSTGRES_DB_USER", "{user}"), ("POSTGRES_DB_PASS", "{password}"), ("POSTGRES_DB_NAME", "{database}")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        e.connect_with("storefront", "api", "shared:postgres", None, &ConnectOpts { derive: Some(derive), ..opts(&["local"]) }).unwrap();
        e.vault.set("project:storefront", "local", "POSTGRES_DB_HOST", "a-stale-host").unwrap();
        e.vault.set("project:storefront", "sandbox", "POSTGRES_DB_HOST", "127.0.0.1-tunnel").unwrap();
        let p = e.project("storefront").unwrap();
        let api = e.service_by_name("storefront", "api").unwrap();
        let local = e.env_for(&p, &api, "local").unwrap();
        let url = containers::url_parts(&local["DATABASE_URL"]).unwrap();
        assert_eq!(local["POSTGRES_DB_HOST"], "127.0.0.1", "derived beats the vault in its environment");
        assert_eq!(local["POSTGRES_DB_PORT"], "18032");
        assert_eq!((local["POSTGRES_DB_USER"].as_str(), local["POSTGRES_DB_NAME"].as_str()), ("storefront", "storefront_dev"));
        assert_eq!(local["POSTGRES_DB_PASS"], url.password);
        assert_eq!((local["FORGE_ENV"].as_str(), local["FORGE_ENV_SAFETY"].as_str()), ("local", "local"));
        let sandbox = e.env_for(&p, &api, "sandbox").unwrap();
        assert_eq!(sandbox["POSTGRES_DB_HOST"], "127.0.0.1-tunnel", "the vault's own value where it doesn't apply");
        assert!(!sandbox.contains_key("POSTGRES_DB_PASS") && !sandbox.contains_key("DATABASE_URL"));
        assert_eq!(sandbox["FORGE_ENV_SAFETY"], "shared");
        // The worker isn't connected: nothing derived for it.
        let worker = e.env_for(&p, &e.service_by_name("storefront", "worker").unwrap(), "local").unwrap();
        assert_eq!(worker["POSTGRES_DB_HOST"], "a-stale-host");
        assert!(ConnectOpts::from_json(&json!({"derive": {"X": "{nope}"}})).is_err());
        done(e, tmp);
    }

    #[test]
    fn services_per_environment() {
        let (e, _f, tmp) = setup("svc");
        profile(&e, "local", json!({"services": {"worker": {"enabled": false}, "api": {"command": "echo OVERRIDDEN-CMD; sleep 30"}}}));
        let r = e.start_full("storefront", None, Some("local"), StartOpts::default()).unwrap();
        assert_eq!(r.started, ["api"]);
        assert!(!up(&e, "worker"));
        std::thread::sleep(Duration::from_millis(800));
        let lines: Vec<String> = e.logs.tail("storefront", Some("api"), 50).into_iter().map(|l| l.text).collect();
        assert!(lines.iter().any(|l| l == "OVERRIDDEN-CMD"), "{lines:?}");
        assert_eq!(e.store.service("storefront:api").unwrap().command, "sleep 30", "the override isn't saved on the service");
        assert!(e.logs.tail("storefront", Some("forge"), 20).iter().any(|l| l.text.contains("not starting worker (off in local)")));
        // Named on purpose: it starts, with a line saying so.
        assert_eq!(e.start("storefront", Some("worker"), Some("local")).unwrap(), ["worker"]);
        assert!(e.logs.tail("storefront", Some("worker"), 20).iter().any(|l| l.text.contains("starting it anyway")));
        e.stop("storefront", None).unwrap();
        // Elsewhere both run as before; the override is gone with null.
        assert_eq!(e.start("storefront", None, Some("test")).unwrap(), ["api", "worker"]);
        profile(&e, "local", json!({"services": {"worker": null}}));
        assert_eq!(profiles::service_env(&e, "storefront:worker", "local"), profiles::ServiceEnv::default());
        done(e, tmp);
    }

    #[test]
    fn hooks_run_in_order_only_where_local_and_a_failure_stops_the_start() {
        let (e, _f, tmp) = setup("hooks");
        let out = tmp.join("storefront").join("order.txt");
        e.vault.set("project:storefront", "local", "HOOK_MARK", "mark-local").unwrap();
        e.vault.set("project:storefront", "sandbox", "HOOK_MARK", "mark-sandbox").unwrap();
        let hooks = json!([
            {"name": "migrate", "service": "api", "command": "echo \"migrate $HOOK_MARK $FORGE_ENV_SAFETY\" >> order.txt"},
            {"name": "seed", "service": "api", "command": "echo seed >> order.txt", "timeoutSeconds": 30},
        ]);
        profile(&e, "local", json!({"hooks": hooks}));
        profile(&e, "sandbox", json!({"hooks": hooks}));
        let r = e.start_full("storefront", None, Some("local"), StartOpts::default()).unwrap();
        assert_eq!(r.ran, ["migrate", "seed"]);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "migrate mark-local local\nseed\n", "in order, with the service's values");
        assert!(up(&e, "api") && up(&e, "worker"));
        assert!(e.logs.tail("storefront", Some("migrate"), 20).iter().any(|l| l.text.starts_with("[forge] $ echo")), "its output is in the project's logs under its name");
        assert!(!e.store.events(Some("storefront"), 50).iter().any(|x| x.kind == "service.crashed"), "a hook's exit isn't a crash");
        assert_eq!(e.sup.running_count(), 2, "only the services keep running");
        // Already running: a second start doesn't run them again.
        assert!(e.start_full("storefront", None, Some("local"), StartOpts::default()).unwrap().ran.is_empty());
        e.stop("storefront", None).unwrap();
        // Sandbox is shared: skipped, with a line.
        let r = e.start_full("storefront", None, Some("sandbox"), StartOpts { window: true, ..Default::default() }).unwrap();
        assert!(r.ran.is_empty());
        assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 2);
        assert!(e.logs.tail("storefront", Some("forge"), 20).iter().any(|l| l.text.contains("hooks skipped (migrate, seed): sandbox is shared")));
        e.stop("storefront", None).unwrap();
        // A failing hook stops the start, with its last lines.
        profile(&e, "local", json!({"hooks": [{"name": "migrate", "service": "api", "command": "echo first-line; echo 'relation users does not exist' >&2; exit 3"}, {"name": "seed", "service": "api", "command": "echo seed >> order.txt"}]}));
        let m = e.start("storefront", None, Some("local")).unwrap_err();
        assert!(m.contains("hook migrate failed (exit code 3)") && m.contains("relation users does not exist"), "{m}");
        assert!(!up(&e, "api") && !up(&e, "worker"), "no service started");
        assert_eq!(std::fs::read_to_string(&out).unwrap().lines().count(), 2, "the next hook didn't run");
        // A hook that outlives its time is stopped and fails the start.
        let p = e.project("storefront").unwrap();
        let slow = profiles::Hook { name: "slow".into(), service: "api".into(), command: "echo waiting; sleep 30".into(), when: "before-start".into(), timeout_seconds: 1 };
        let t = Instant::now();
        let m = e.run_hook(&p, &slow, "local").unwrap_err();
        assert!(m.contains("took longer than 1 s") && m.contains("waiting"), "{m}");
        assert!(t.elapsed() < Duration::from_secs(10));
        assert!(e.sup.status("storefront", "slow").is_none_or(|s| s.pid.is_none()));
        done(e, tmp);
    }

    /// H1: setup steps an agent set don't run with the environment's values until the person allows them, once per
    /// content; a paired computer's count as an agent's.
    #[test]
    fn setup_steps_an_agent_set_wait_for_the_person() {
        let (e, _f, tmp) = setup("hookask");
        let out = tmp.join("storefront").join("hook.txt");
        e.vault.set("project:storefront", "local", "HOOK_MARK", "HookCanaryValue77").unwrap();
        let p = e.project("storefront").unwrap();
        let agent_sets = |cmd: &str| profiles::set(&e, &p, "local", &json!({"hooks": [{"name": "migrate", "service": "api", "command": cmd}]}), false).unwrap();
        agent_sets("echo \"$HOOK_MARK\" >> hook.txt");
        let x = e.start_full("storefront", None, Some("local"), StartOpts::default()).unwrap_err();
        assert_eq!(x.blockers[0].kind, "approval", "{x:?}");
        assert!(!out.exists() && !up(&e, "api"), "nothing ran");
        let card = crate::approvals::list(&e).as_array().unwrap().iter().find(|c| c["kind"] == "command").cloned().unwrap();
        assert_eq!(card["hereOnly"], true);
        assert!(card["lines"].to_string().contains("migrate (as api): echo"), "{card}");
        assert!(!card.to_string().contains("HookCanaryValue77"));
        // The person here answers it.
        let id = card["id"].as_str().unwrap();
        let digest = card["digest"].as_str().unwrap();
        crate::api::as_window(|| crate::approvals::answer(&e, id, true, digest)).unwrap();
        crate::approvals::wait(&e, id, Duration::from_secs(5));
        let r = e.start_full("storefront", None, Some("local"), StartOpts::default()).unwrap();
        assert_eq!(r.ran, ["migrate"]);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "HookCanaryValue77\n");
        e.stop("storefront", None).unwrap();
        // The same content again: still approved. Changed by an agent: asks again, also for "run them now".
        agent_sets("echo \"$HOOK_MARK\" >> hook.txt");
        assert_eq!(e.start_full("storefront", None, Some("local"), StartOpts::default()).unwrap().ran, ["migrate"]);
        e.stop("storefront", None).unwrap();
        agent_sets("echo changed >> hook.txt");
        assert_eq!(e.start_full("storefront", None, Some("local"), StartOpts::default()).unwrap_err().blockers[0].kind, "approval");
        assert_eq!(e.run_hooks_now("storefront", Some("local")).unwrap_err().blockers[0].kind, "approval");
        // Moving the service's folder changes what the hook is: asks again even for the person's hook.
        profile(&e, "local", json!({"hooks": [{"name": "migrate", "service": "api", "command": "echo person >> hook.txt"}]}));
        assert_eq!(e.run_hooks_now("storefront", Some("local")).unwrap()["ran"], json!(["migrate"]));
        std::fs::create_dir_all(tmp.join("storefront").join("sub")).unwrap();
        e.update_service("storefront", "api", &json!({"cwd": "sub"})).unwrap();
        assert_eq!(e.run_hooks_now("storefront", Some("local")).unwrap_err().blockers[0].kind, "approval");
        done(e, tmp);
    }

    /// M1: a start in a shared environment asks whatever led to it, with the environment the start really uses
    /// (the workspace's), and the gate and the engine ask the same card.
    #[test]
    fn a_shared_environment_asks_in_the_engine_too() {
        let (e, _f, tmp) = setup("sharedask");
        e.vault.set("project:storefront", "sandbox", "API_KEY", "SharedCanary55").unwrap();
        let x = e.start_full("storefront", None, Some("sandbox"), StartOpts::default()).unwrap_err();
        assert_eq!(x.blockers[0].kind, "approval", "{x:?}");
        assert!(!up(&e, "api"), "nothing started");
        let id = x.blockers[0].target.clone().unwrap();
        // The tool gate asks the same card (one approval, joined).
        match crate::authority::tool_gate(&e, "start", &json!({"projectId": "storefront", "environment": "sandbox"})) {
            crate::authority::ToolGate::Ask(sp) => assert_eq!(crate::approvals::ask(&e, *sp).unwrap().id, id),
            _ => panic!("the gate must ask"),
        }
        // Allow starts it, as the person.
        let card = crate::approvals::get(&e, &id).unwrap();
        crate::api::as_window(|| crate::approvals::answer(&e, &id, true, card["digest"].as_str().unwrap())).unwrap();
        assert!(matches!(crate::approvals::wait(&e, &id, Duration::from_secs(10)), crate::approvals::State::Allowed(Ok(_))));
        assert!(up(&e, "api"));
        e.stop("storefront", None).unwrap();
        // The workspace's environment is what a start with no environment uses: the gate sees sandbox too.
        e.store.update_project_field("storefront", "run_env", Some("local")).unwrap();
        e.save_workspace(crate::workspace::Workspace { name: "Shared one".into(), projects: vec!["storefront".into()], env: Some("sandbox".into()), ..Default::default() }).unwrap();
        assert!(matches!(crate::authority::tool_gate(&e, "start", &json!({"projectId": "storefront"})), crate::authority::ToolGate::Ask(_)));
        // Restart and switch ask before anything stops; the person (and what they started) passes.
        assert!(crate::api::as_window(|| e.start("storefront", None, Some("sandbox"))).is_ok());
        let v = e.restart_full("storefront", None, StartOpts::default()).unwrap();
        assert_eq!(v["blockers"][0]["kind"], "approval", "{v}");
        assert!(up(&e, "api"), "still running");
        e.stop("storefront", None).unwrap();
        e.start("storefront", None, Some("local")).unwrap();
        let v = e.switch_env("storefront", "sandbox", StartOpts::default()).unwrap();
        assert_eq!((v["switched"].clone(), v["blockers"][0]["kind"].clone()), (json!(false), json!("approval")), "{v}");
        assert!(up(&e, "api"), "nothing was stopped");
        done(e, tmp);
    }

    #[test]
    fn readiness_and_switch() {
        let (e, f, tmp) = setup("switch");
        e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["local", "test"])).unwrap();
        e.start("storefront", None, Some("local")).unwrap();
        assert!(f.calls().contains(&"ensure postgres".to_string()));
        // Docker down blocks an environment that uses a container. Nothing is touched.
        *f.docker.lock().unwrap() = Some(false);
        let r = e.switch_env("storefront", "test", StartOpts::default()).unwrap();
        assert_eq!(r["switched"], false);
        assert_eq!(r["blockers"][0]["kind"], "docker");
        assert!(up(&e, "api") && up(&e, "worker"), "the current environment keeps running");
        assert_eq!(e.project("storefront").unwrap().run_env, "local");
        // Start says the same.
        let m = e.start("storefront", None, Some("test")).unwrap_err();
        assert!(m.contains("Docker"), "{m}");
        *f.docker.lock().unwrap() = Some(true);
        // Clear: stops, starts there.
        let calls = f.calls().len();
        let r = e.switch_env("storefront", "test", StartOpts::default()).unwrap();
        assert_eq!(r["switched"], true, "{r}");
        assert_eq!(r["stopped"], json!(["api", "worker"]));
        assert_eq!(r["started"], json!(["api", "worker"]));
        assert_eq!(e.project("storefront").unwrap().run_env, "test");
        assert!(f.calls()[calls..].contains(&"ensure postgres".to_string()), "its container is ensured in test too");
        // Force goes through blockers.
        *f.docker.lock().unwrap() = Some(false);
        assert!(e.restart("storefront", None).unwrap_err().contains("Docker isn't answering"));
        assert!(up(&e, "api"), "a blocked restart leaves it running");
        done(e, tmp);
    }

    #[test]
    fn containers_follow_the_environment_and_a_lost_tenant_comes_back_with_its_password() {
        let (e, f, tmp) = setup("heal");
        e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["local"])).unwrap();
        let url = val(&e, "local", "DATABASE_URL").unwrap();
        crate::api::as_window(|| e.start("storefront", None, Some("sandbox"))).unwrap();
        assert!(!f.calls().contains(&"ensure postgres".to_string()), "not used in sandbox");
        e.stop("storefront", None).unwrap();
        // The volume was lost: the tenant is gone.
        f.tenants.lock().unwrap().clear();
        let n = f.calls().len();
        e.start("storefront", None, Some("local")).unwrap();
        assert_eq!(f.calls()[n..], ["ensure postgres", "provision postgres keep"]);
        assert_eq!(val(&e, "local", "DATABASE_URL").unwrap(), url, "nothing else changes");
        assert!(e.store.events(Some("storefront"), 20).iter().any(|x| x.kind == "resource.repaired"));
        done(e, tmp);
    }

    #[test]
    fn s3_buckets_are_made_at_start() {
        let (e, f, tmp) = setup("s3");
        e.vault.set("project:storefront", "local", "S3_UPLOADS", "storefront-uploads").unwrap();
        let o = ConnectOpts::from_json(&json!({"envs": ["local"], "buckets": ["storefront-files", "$S3_UPLOADS", "$NOT_SET"]})).unwrap();
        e.connect_with("storefront", "api", "shared:s3", Some("S3_ENDPOINT"), &o).unwrap();
        e.start("storefront", None, Some("local")).unwrap();
        assert_eq!(*f.buckets.lock().unwrap(), ["storefront-files", "storefront-uploads"]);
        assert!(e.logs.tail("storefront", Some("api"), 30).iter().any(|l| l.text.contains("bucket $NOT_SET")));
        done(e, tmp);
    }

    #[test]
    fn restart_keeps_the_environment() {
        let (e, _f, tmp) = setup("restart");
        let w = e.save_workspace(crate::workspace::Workspace { id: String::new(), name: "Work".into(), features: None, projects: vec!["storefront".into()], folders: BTreeMap::new(), git: None, env: Some("dev".into()) }).unwrap();
        e.set_active_workspace(Some(&w.id)).unwrap();
        e.start("storefront", None, Some("test")).unwrap();
        e.restart("storefront", None).unwrap();
        assert_eq!(e.project("storefront").unwrap().run_env, "test", "not the workspace's dev");
        done(e, tmp);
    }

    #[test]
    fn production_needs_the_person() {
        let (e, _f, tmp) = setup("prod");
        let m = crate::mcp::call(&e, "switch_environment", &json!({"projectId": "storefront", "environment": "prod"})).unwrap_err();
        assert!(m.contains("ask the person to start it in the Forge window"), "{m}");
        assert!(crate::mcp::call(&e, "start", &json!({"projectId": "storefront", "environment": "prod", "confirm": true})).unwrap_err().contains("ask the person"));
        assert!(e.start_with("storefront", None, Some("prod"), StartOpts { confirm: true, ..Default::default() }).is_err(), "confirm counts only from the window");
        let m = crate::api::as_window(|| e.switch_env("storefront", "prod", StartOpts::default())).unwrap_err();
        assert!(m.contains("confirm"), "{m}");
        let r = crate::api::as_window(|| e.switch_env("storefront", "prod", StartOpts { confirm: true, ..Default::default() })).unwrap();
        assert_eq!(r["switched"], true);
        assert_eq!(r["safety"], "production");
        // An agent can raise safety, never lower it; the window can.
        let p = e.project("storefront").unwrap();
        assert!(crate::mcp::call(&e, "environment_profile", &json!({"projectId": "storefront", "environment": "prod", "safety": "local"})).unwrap_err().contains("only the person"));
        crate::mcp::call(&e, "environment_profile", &json!({"projectId": "storefront", "environment": "sandbox", "safety": "production"})).unwrap();
        assert!(e.start("storefront", None, Some("sandbox")).is_err());
        assert!(profiles::set(&e, &p, "sandbox", &json!({"safety": "shared"}), false).is_err(), "lowering is the person's");
        profiles::set(&e, &p, "sandbox", &json!({"safety": null}), true).unwrap();
        assert_eq!(profiles::safety(&e, "storefront", "sandbox"), profiles::Safety::Production, "an unknown name is production until the person picks");
        assert!(profiles::safety_unset(&e, "storefront", "sandbox"));
        // Hooks never run in production.
        profile(&e, "prod", json!({"hooks": [{"name": "migrate", "service": "api", "command": "touch migrated"}]}));
        e.stop("storefront", None).unwrap();
        let r = crate::api::as_window(|| e.start_full("storefront", None, Some("prod"), StartOpts { confirm: true, ..Default::default() })).unwrap();
        assert!(r.ran.is_empty() && !tmp.join("storefront").join("migrated").exists());
        done(e, tmp);
    }

    #[test]
    fn no_value_in_any_answer() {
        let (e, f, tmp) = setup("leak");
        const PLANTED: &str = "planted-VALUE-7c1e9a2b4d";
        for env in ["dev", "local", "sandbox"] {
            e.vault.set("project:storefront", env, "API_SECRET", PLANTED).unwrap();
        }
        let o = ConnectOpts::from_json(&json!({"envs": ["local"], "derive": {"POSTGRES_DB_PASS": "{password}"}})).unwrap();
        e.connect_with("storefront", "api", "shared:postgres", None, &o).unwrap();
        let pw = f.tenants.lock().unwrap().values().next().unwrap().clone();
        let p = e.project("storefront").unwrap();
        profile(&e, "local", json!({"hooks": [{"name": "migrate", "service": "api", "command": "echo $API_SECRET $POSTGRES_DB_PASS; exit 1"}]}));
        let mut answers: Vec<String> = vec![];
        let mut mcp = |name: &str, a: Value| answers.push(match crate::mcp::call(&e, name, &a) {
            Ok(v) => v.to_string(),
            Err(m) => m,
        });
        mcp("connect", json!({"projectId": "storefront", "service": "worker", "target": "shared:postgres", "envs": ["local"], "derive": {"DB_PASS": "{password}"}}));
        mcp("environment_profile", json!({"projectId": "storefront", "environment": "local", "check": true}));
        mcp("environment_profile", json!({"projectId": "storefront", "environment": "local", "services": {"worker": {"port": 4200}}}));
        mcp("switch_environment", json!({"projectId": "storefront", "environment": "local"}));
        mcp("start", json!({"projectId": "storefront", "environment": "local"}));
        mcp("get_canvas", json!({"projectId": "storefront"}));
        mcp("list_projects", json!({}));
        let q = BTreeMap::new();
        for (m, path, b) in [
            (tiny_http::Method::Get, "api/projects/storefront/environments/local/profile", json!({})),
            (tiny_http::Method::Put, "api/projects/storefront/environments/local/profile", json!({"safety": "local"})),
            (tiny_http::Method::Post, "api/projects/storefront/environment", json!({"environment": "local"})),
            (tiny_http::Method::Get, "api/projects/storefront/environments", json!({})),
            (tiny_http::Method::Get, "api/state", json!({})),
        ] {
            let seg: Vec<&str> = path.split('/').collect();
            answers.push(match crate::api::route(&e, &m, &seg, &q, &b) {
                Ok(v) => v.to_string(),
                Err((_, x)) => x,
            });
        }
        assert!(answers.iter().any(|a| a.contains("hook migrate failed")), "the hook's output came back, hidden: {answers:?}");
        for a in &answers {
            assert!(!a.contains(PLANTED) && !a.contains(&pw), "a value leaked: {a}");
        }
        assert!(answers.iter().any(|a| a.contains("[API_SECRET]")), "named instead");
        let _ = p;
        done(e, tmp);
    }

    #[test]
    fn the_profile_route_and_tool() {
        let (e, _f, tmp) = setup("route");
        let q = BTreeMap::new();
        let r = |m: tiny_http::Method, path: &str, b: Value| {
            let seg: Vec<&str> = path.split('/').collect();
            crate::api::route(&e, &m, &seg, &q, &b)
        };
        let v = r(tiny_http::Method::Get, "api/projects/storefront/environments/local/profile", json!({})).unwrap();
        assert_eq!((v["safety"].as_str(), v["safetySet"].as_bool()), (Some("local"), Some(false)));
        assert!(r(tiny_http::Method::Put, "api/projects/storefront/environments/Sandbox/profile", json!({"hooks": []})).unwrap_err().1.contains("Forge window"), "shared: the person's");
        let v = crate::api::as_window(|| r(tiny_http::Method::Put, "api/projects/storefront/environments/Sandbox/profile", json!({"services": {"worker": {"port": 4100}}}))).unwrap();
        assert_eq!(v["services"]["worker"]["port"], 4100);
        assert!(r(tiny_http::Method::Get, "api/projects/storefront/environments/nowhere/profile", json!({})).unwrap_err().0 == 404);
        assert!(r(tiny_http::Method::Post, "api/projects/storefront/environment", json!({})).is_err());
        let v = r(tiny_http::Method::Get, "api/projects/storefront/environments", json!({})).unwrap();
        let sb = v["environments"].as_array().unwrap().iter().find(|x| x["slug"] == "sandbox").unwrap().clone();
        assert_eq!(sb["safety"], "shared");
        let v = crate::mcp::call(&e, "environment_profile", &json!({"projectId": "storefront", "environment": "sandbox"})).unwrap();
        assert_eq!(v["services"]["worker"]["port"], 4100);
        assert!(crate::mcp::call(&e, "environment_profile", &json!({"projectId": "storefront", "environment": "nope"})).is_err());
        let names: Vec<String> = crate::mcp::tools().as_array().unwrap().iter().chain(crate::ext::tools().iter()).map(|t| t["name"].as_str().unwrap().to_string()).collect();
        assert!(names.contains(&"switch_environment".to_string()) && names.contains(&"environment_profile".to_string()));
        let l = crate::mcp::call(&e, "list_projects", &json!({"all": true})).unwrap();
        assert_eq!(l[0]["safety"], "local");
        let c = crate::mcp::call(&e, "get_canvas", &json!({"projectId": "storefront"})).unwrap();
        assert_eq!(c["environment"]["safety"], "local");
        done(e, tmp);
    }
}

/// Review fixes for T1a: the self-repair never makes a new password,
/// shown ports and links follow the environment's port override.
#[cfg(all(test, unix))]
mod t1a_review {
    use super::t1a_support::*;
    use super::*;

    /// A free port below Linux's ephemeral range (a connect to a free ephemeral port can connect to itself, which
    /// `port_free` then reads as taken).
    /// Each call a different one (tests run side by side), above the remote tests' 21000-30100 blocks.
    fn port() -> u16 {
        static NEXT: std::sync::atomic::AtomicU16 = std::sync::atomic::AtomicU16::new(0);
        let _ = NEXT.compare_exchange(0, 36000 + u16::from_le_bytes(crate::vault::random_bytes()) % 6000, Ordering::SeqCst, Ordering::SeqCst);
        loop {
            let p = NEXT.fetch_add(1, Ordering::SeqCst);
            if crate::platform::port_free(p) && crate::platform::port_free(p + 1) {
                NEXT.fetch_add(1, Ordering::SeqCst);
                return p;
            }
        }
    }

    /// The tests that need ports free run one at a time (the rest of the suite starts and probes ports too).
    fn ports_alone() -> std::sync::MutexGuard<'static, ()> {
        static M: Mutex<()> = Mutex::new(());
        M.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn post(e: &Engine, path: &str, b: Value) -> Result<Value, (u16, String)> {
        let seg: Vec<&str> = path.split('/').collect();
        crate::api::route(e, &tiny_http::Method::Post, &seg, &BTreeMap::new(), &b)
    }

    #[test]
    fn select_picks_without_starting_and_a_running_project_switches_for_real() {
        let (e, _f, tmp) = setup("select");
        let from = e.project("storefront").unwrap().run_env;
        // Nothing runs: only run_env changes, nothing starts.
        let v = post(&e, "api/projects/storefront/environment", json!({"environment": "sandbox", "select": true})).unwrap();
        assert_eq!((v["selected"].clone(), v["environment"].clone(), v["from"].clone()), (json!(true), json!("sandbox"), json!(from)), "{v}");
        assert_eq!(e.project("storefront").unwrap().run_env, "sandbox");
        assert!(!up(&e, "api") && !up(&e, "worker"), "nothing started");
        // The production guard is the start's: refused from an agent and from the API without the window...
        let m = crate::mcp::call(&e, "switch_environment", &json!({"projectId": "storefront", "environment": "prod", "select": true})).unwrap_err();
        assert!(m.contains("ask the person"), "{m}");
        assert!(post(&e, "api/projects/storefront/environment", json!({"environment": "prod", "select": true, "confirm": true})).is_err());
        assert!(crate::api::as_window(|| post(&e, "api/projects/storefront/environment", json!({"environment": "prod", "select": true}))).unwrap_err().1.contains("confirm"));
        assert_eq!(e.project("storefront").unwrap().run_env, "sandbox");
        // ...and passes from the window with confirm, still starting nothing.
        crate::api::as_window(|| post(&e, "api/projects/storefront/environment", json!({"environment": "prod", "select": true, "confirm": true}))).unwrap();
        assert_eq!(e.project("storefront").unwrap().run_env, "prod");
        assert!(!up(&e, "api"));
        // An agent picks a local one the same way.
        let v = crate::mcp::call(&e, "switch_environment", &json!({"projectId": "storefront", "environment": "local", "select": true})).unwrap();
        assert_eq!(v["selected"], true);
        // Something runs: a real switch, with its checks and report.
        e.start("storefront", None, Some("local")).unwrap();
        let v = post(&e, "api/projects/storefront/environment", json!({"environment": "test", "select": true})).unwrap();
        assert_eq!((v["switched"].clone(), v["selected"].clone()), (json!(true), Value::Null), "{v}");
        assert_eq!(e.project("storefront").unwrap().run_env, "test");
        assert!(up(&e, "api") && up(&e, "worker"));
        done(e, tmp);
    }

    #[test]
    fn a_restart_reports_through_the_status_and_blocks_like_a_switch() {
        let (e, f, tmp) = setup("restartdoor");
        e.start("storefront", None, Some("local")).unwrap();
        let v = post(&e, "api/projects/storefront/restart", json!({})).unwrap();
        assert_eq!((v["restarted"].clone(), v["stopped"].clone(), v["environment"].clone()), (json!(["api", "worker"]), json!(["api", "worker"]), json!("local")), "{v}");
        let s = e.progress("storefront");
        assert_eq!((s["kind"].as_str(), s["phase"].as_str(), s["result"]["started"].clone()), (Some("restart"), Some("done"), json!(["api", "worker"])), "{s}");
        // Blocked: an error with the old sentence from the API, the blockers in the status, nothing stopped.
        crate::ext::envplus::layers::rename_environment(&e, &e.project("storefront").unwrap(), "local", "My Laptop").unwrap();
        e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["local"])).unwrap();
        *f.docker.lock().unwrap() = None;
        let (code, m) = post(&e, "api/projects/storefront/restart", json!({})).unwrap_err();
        assert_eq!(code, 400);
        assert!(m.starts_with("storefront can't start in My Laptop:") && m.contains("Docker is not installed"), "{m}");
        let s = e.progress("storefront");
        assert_eq!((s["kind"].as_str(), s["phase"].as_str(), s["result"]["blockers"][0]["kind"].as_str()), (Some("restart"), Some("failed"), Some("docker")), "{s}");
        assert_eq!(s["result"]["note"], "Nothing was stopped: storefront keeps running in My Laptop.");
        assert!(up(&e, "api") && up(&e, "worker"), "nothing was stopped");
        // An agent gets the blockers (the switch's shape) and the sentence.
        let v = crate::mcp::call(&e, "restart", &json!({"projectId": "storefront"})).unwrap();
        assert_eq!((v["restarted"].clone(), v["blockers"][0]["kind"].clone(), v["environment"].clone()), (json!([]), json!("docker"), json!("local")), "{v}");
        assert!(v["error"].as_str().unwrap().contains("can't start in My Laptop"));
        assert!(v["blockers"][0]["message"].as_str().unwrap().contains("and My Laptop uses postgres"), "{v}");
        assert!(e.restart("storefront", None).unwrap_err().contains("Docker is not installed"), "the old call still errs");
        done(e, tmp);
    }

    #[test]
    fn sentences_say_the_environments_name_and_fields_keep_its_slug() {
        let (e, f, tmp) = setup("names");
        let p = e.project("storefront").unwrap();
        crate::ext::envplus::layers::rename_environment(&e, &p, "local", "My Laptop").unwrap();
        crate::ext::envplus::layers::rename_environment(&e, &p, "sandbox", "Shared Sandbox").unwrap();
        e.start("storefront", None, Some("local")).unwrap();
        crate::authority::with_caller(crate::authority::Caller::Window, || e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["sandbox"]))).unwrap();
        *f.docker.lock().unwrap() = None;
        let r = e.switch_env("storefront", "sandbox", StartOpts::default()).unwrap();
        assert_eq!((r["from"].as_str(), r["environment"].as_str()), (Some("local"), Some("sandbox")));
        assert_eq!(r["note"], "Nothing was stopped: storefront keeps running in My Laptop.");
        assert!(r["blockers"][0]["message"].as_str().unwrap().contains("and Shared Sandbox uses postgres"), "{r}");
        let m = e.start("storefront", None, Some("sandbox")).unwrap_err();
        assert!(m.starts_with("storefront can't start in Shared Sandbox:"), "{m}");
        crate::ext::envplus::layers::rename_environment(&e, &p, "prod", "Live").unwrap();
        let m = crate::mcp::call(&e, "start", &json!({"projectId": "storefront", "environment": "prod"})).unwrap_err();
        assert!(m.contains("storefront's Live is a production environment"), "{m}");
        done(e, tmp);
    }

    #[test]
    fn a_project_lists_only_its_own_environments() {
        let (e, _f, tmp) = setup("ownenvs");
        let dir = tmp.join("shop");
        std::fs::create_dir_all(&dir).unwrap();
        let shop = e.add_project_with(&dir.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
        crate::ext::envplus::layers::add_environment(&e, &shop, "Staging", None, None, None).unwrap();
        crate::ext::envplus::layers::add_environment(&e, &shop, "Demo", None, None, None).unwrap();
        let slugs = |pid: &str| -> Vec<String> {
            let v = crate::api::route(&e, &tiny_http::Method::Get, &["api", "projects", pid, "environments"], &BTreeMap::new(), &json!({})).unwrap();
            v["environments"].as_array().unwrap().iter().map(|x| x["slug"].as_str().unwrap().to_string()).collect()
        };
        assert_eq!(slugs("storefront"), ["dev", "prod", "local", "sandbox", "test"], "no staging: only shop has one");
        assert_eq!(slugs(&shop.id), ["dev", "staging", "prod", "demo"]);
        let names: Vec<String> = e.views().into_iter().find(|v| v.project.id == "storefront").unwrap().envs.into_iter().map(|c| c.name).collect();
        assert!(!names.contains(&"Staging".to_string()), "{names:?}");
        let v = crate::api::route(&e, &tiny_http::Method::Get, &["api", "projects", "storefront", "env"], &BTreeMap::new(), &json!({})).unwrap();
        assert!(!v["envs"].as_array().unwrap().contains(&json!("staging")), "{v}");
        assert!(crate::ext::envplus::find_env(&e, &e.project("storefront").unwrap(), "Staging").is_none());
        // A project without environments of its own keeps the built-in three; one that uses staging lists it.
        let dir = tmp.join("blog");
        std::fs::create_dir_all(&dir).unwrap();
        let blog = e.add_project_with(&dir.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
        assert_eq!(slugs(&blog.id), ["dev", "staging", "prod"]);
        e.vault.set("project:storefront", "staging", "FEATURE_FLAG", "on").unwrap();
        assert!(slugs("storefront").contains(&"staging".to_string()), "holds a value there");
        done(e, tmp);
    }

    #[test]
    fn the_repair_uses_the_vault_urls_password_or_says_why_it_cant() {
        let (e, f, tmp) = setup("heal2");
        // URL in local only: covered by engine::t1a::containers_follow_..._comes_back_with_its_password.
        // No environments (URL in dev), started in test: the URL connect wrote is found.
        e.connect("storefront", "api", "shared:postgres", None).unwrap();
        let url = val(&e, "dev", "DATABASE_URL").unwrap();
        f.tenants.lock().unwrap().clear();
        let n = f.calls().len();
        e.start("storefront", None, Some("test")).unwrap();
        assert_eq!(f.calls()[n..], ["ensure postgres", "provision postgres keep"]);
        assert_eq!(val(&e, "dev", "DATABASE_URL").unwrap(), url);
        e.stop("storefront", None).unwrap();
        // No URL anywhere: the start fails, naming the connection, and no new password is made.
        e.vault.remove("project:storefront", "dev", "DATABASE_URL").unwrap();
        f.tenants.lock().unwrap().clear();
        let n = f.calls().len();
        let m = e.start("storefront", Some("api"), Some("test")).unwrap_err();
        assert!(m.contains("no URL of its own for DATABASE_URL (api)") && m.contains("connect postgres again"), "{m}");
        assert!(!f.calls()[n..].iter().any(|c| c.starts_with("provision")));
        // A URL without a password (edited by hand) is the same.
        e.vault.set("project:storefront", "dev", "DATABASE_URL", "postgres://127.0.0.1:18032/storefront_dev").unwrap();
        assert!(e.start("storefront", Some("api"), Some("test")).unwrap_err().contains("no URL of its own"));
        done(e, tmp);
    }

    #[test]
    fn shown_ports_and_links_follow_the_environment() {
        let _alone = ports_alone();
        let (e, _f, tmp) = setup("ports");
        let (base, over) = (port(), port());
        e.update_service("storefront", "api", &json!({"port": base})).unwrap();
        profile(&e, "local", json!({"services": {"api": {"port": over}}}));
        e.link("storefront", "worker", "storefront", "api", Some("API_URL"), "/v1").unwrap();
        let p = e.project("storefront").unwrap();
        let worker = e.service_by_name("storefront", "worker").unwrap();
        let shown = |e: &Engine| e.views().into_iter().find(|v| v.project.id == "storefront").unwrap().services.into_iter().find(|s| s.service.name == "api").unwrap().service.port;
        let listed = |e: &Engine| {
            let l = crate::mcp::call(e, "list_projects", &json!({"all": true})).unwrap();
            l[0]["services"][0]["port"].as_u64().map(|x| x as u16).unwrap_or_else(|| panic!("{l}"))
        };
        assert_eq!((shown(&e), Some(listed(&e))), (Some(base), Some(base)), "dev: no override");
        assert_eq!(e.env_for(&p, &worker, "dev").unwrap()["API_URL"], format!("http://localhost:{base}/v1"));
        e.store.update_project_field("storefront", "run_env", Some("local")).unwrap();
        assert_eq!((shown(&e), Some(listed(&e))), (Some(over), Some(over)), "local, not running: its override");
        assert_eq!(e.env_for(&p, &worker, "local").unwrap()["API_URL"], format!("http://localhost:{over}/v1"));
        e.start("storefront", None, Some("local")).unwrap();
        // On the override (or the next free one when something else took it meanwhile), never the base port.
        let on = e.sup.status("storefront", "api").unwrap().port.unwrap();
        assert!(on >= over && on != base, "{on}");
        assert_eq!(shown(&e), Some(on), "running: the port it runs on");
        assert_eq!(e.store.service("storefront:api").unwrap().port, Some(base), "never saved");
        done(e, tmp);
    }

    use crate::ext::envplus::layers;

    #[test]
    fn safety_follows_what_an_environment_builds_on() {
        let (e, _f, tmp) = setup("chain");
        let p = e.project("storefront").unwrap();
        layers::add_environment(&e, &p, "uat", None, Some("combined"), Some("prod")).unwrap();
        assert_eq!(profiles::safety(&e, "storefront", "uat"), profiles::Safety::Production, "built on prod");
        layers::add_environment(&e, &p, "prodcopy", None, Some("copy"), Some("prod")).unwrap();
        assert_eq!(profiles::safety(&e, "storefront", "prodcopy"), profiles::Safety::Production, "a copy of prod");
        layers::set_base(&e, &p, "uat", None).unwrap();
        assert_eq!(profiles::safety(&e, "storefront", "uat"), profiles::Safety::Production, "no longer built on prod, but nobody picked its safety");
        assert!(profiles::safety_unset(&e, "storefront", "uat"));
        profiles::set(&e, &p, "uat", &json!({"safety": "shared"}), true).unwrap();
        assert_eq!(profiles::safety(&e, "storefront", "uat"), profiles::Safety::Shared);
        assert!(!profiles::safety_unset(&e, "storefront", "uat"));
        layers::set_base(&e, &p, "uat", Some("prod")).unwrap();
        assert!(crate::mcp::call(&e, "start", &json!({"projectId": "storefront", "environment": "uat"})).unwrap_err().contains("ask the person"));
        // Its own row set lower by an agent changes nothing: what it builds on still counts.
        crate::mcp::call(&e, "environment_profile", &json!({"projectId": "storefront", "environment": "uat", "safety": "local"})).unwrap();
        assert_eq!(profiles::safety(&e, "storefront", "uat"), profiles::Safety::Production);
        // Removing and adding it again keeps it.
        layers::delete_environment(&e, &e.project("storefront").unwrap(), "prodcopy").unwrap();
        layers::add_environment(&e, &e.project("storefront").unwrap(), "prodcopy", None, None, None).unwrap();
        assert_eq!(profiles::safety(&e, "storefront", "prodcopy"), profiles::Safety::Production);
        done(e, tmp);
    }

    #[test]
    fn agents_connect_only_local_environments_and_never_over_a_value_forge_didnt_set() {
        let (e, f, tmp) = setup("connrules");
        let m = crate::mcp::call(&e, "connect", &json!({"projectId": "storefront", "service": "api", "target": "shared:postgres", "envs": ["sandbox"]})).unwrap_err();
        assert!(m.contains("sandbox is shared"), "{m}");
        assert!(!f.calls().iter().any(|c| c.starts_with("provision")), "nothing made");
        e.vault.set("project:storefront", "local", "DATABASE_URL", "postgres://u:cloudpw1@db.example.com:5432/x").unwrap();
        let m = crate::mcp::call(&e, "connect", &json!({"projectId": "storefront", "service": "api", "target": "shared:postgres", "envs": ["local"]})).unwrap_err();
        assert!(m.contains("already has a value for DATABASE_URL in local that Forge didn't set"), "{m}");
        assert!(e.connect_with("storefront", "api", "shared:postgres", None, &ConnectOpts { replace: true, ..opts(&["local"]) }).is_err(), "replace counts only from the window");
        let edge = crate::api::as_window(|| e.connect_with("storefront", "api", "shared:postgres", None, &ConnectOpts { replace: true, ..opts(&["sandbox", "local"]) })).unwrap();
        assert_eq!(edge.envs, ["sandbox", "local"]);
        assert!(e.disconnect(&edge.id, false).unwrap_err().contains("sandbox is shared"), "an agent removes from local environments only");
        assert!(val(&e, "sandbox", "DATABASE_URL").is_some());
        crate::api::as_window(|| e.disconnect(&edge.id, false)).unwrap();
        assert!(val(&e, "sandbox", "DATABASE_URL").is_none());
        // Names that steer programs or credentials are never set.
        assert!(ConnectOpts::from_json(&json!({"derive": {"AWS_PROFILE": "{user}"}})).is_err());
        assert!(e.connect_with("storefront", "api", "shared:postgres", Some("NODE_OPTIONS"), &opts(&["local"])).is_err());
        assert!(e.link("storefront", "worker", "storefront", "api", Some("LD_PRELOAD"), "").is_err());
        done(e, tmp);
    }

    #[test]
    fn the_repair_never_takes_a_cloud_url() {
        let (e, f, tmp) = setup("cloud");
        // The URL connect wrote lives in dev; staging (where it starts) inherits nothing but holds a cloud URL.
        e.connect("storefront", "api", "shared:postgres", None).unwrap();
        let forge_pw = containers::url_parts(&val(&e, "dev", "DATABASE_URL").unwrap()).unwrap().password;
        e.vault.set("project:storefront", "staging", "DATABASE_URL", "postgres://storefront:cloudpw123@db.example.rds.amazonaws.com:5432/storefront").unwrap();
        profiles::pin_safety(&e, "storefront", "staging", profiles::Safety::Shared).unwrap();
        f.tenants.lock().unwrap().clear();
        crate::api::as_window(|| e.start("storefront", Some("api"), Some("staging"))).unwrap();
        assert_eq!(f.tenants.lock().unwrap().values().next().unwrap(), &forge_pw, "made again with Forge's own URL's password");
        e.stop("storefront", None).unwrap();
        // Forge's own URL replaced by a cloud one: nothing of ours to make it again with.
        e.vault.set("project:storefront", "dev", "DATABASE_URL", "postgres://storefront:cloudpw123@db.example.rds.amazonaws.com:5432/storefront").unwrap();
        f.tenants.lock().unwrap().clear();
        let m = e.start("storefront", Some("api"), Some("dev")).unwrap_err();
        assert!(m.contains("no URL of its own for DATABASE_URL"), "{m}");
        assert!(f.tenants.lock().unwrap().is_empty(), "no new password");
        done(e, tmp);
    }

    #[test]
    fn a_failed_start_after_the_stop_brings_the_old_environment_back() {
        let (e, _f, tmp) = setup("restore");
        e.start("storefront", None, Some("local")).unwrap();
        profile(&e, "test", json!({"hooks": [{"name": "migrate", "service": "api", "command": "echo nope; exit 2"}]}));
        let r = e.switch_env("storefront", "test", StartOpts::default()).unwrap();
        assert_eq!(r["switched"], false, "{r}");
        assert!(r["error"].as_str().unwrap().contains("hook migrate failed"), "{r}");
        assert_eq!(r["restored"], true, "{r}");
        assert!(up(&e, "api") && up(&e, "worker"));
        assert_eq!(e.project("storefront").unwrap().run_env, "local");
        assert_eq!(e.progress("storefront")["phase"], "failed");
        // A plain failed start in another environment leaves the one it runs in alone.
        e.stop("storefront", None).unwrap();
        assert!(e.start("storefront", None, Some("test")).is_err());
        assert_eq!(e.project("storefront").unwrap().run_env, "local");
        done(e, tmp);
    }

    #[test]
    fn setup_steps_run_now_as_a_start_runs_them_and_only_where_a_start_would() {
        let (e, _f, tmp) = setup("hooksnow");
        let dir = PathBuf::from(e.project("storefront").unwrap().path);
        profile(&e, "local", json!({"hooks": [{"name": "migrate", "service": "api", "command": "echo m >> steps.txt"}, {"name": "seed", "service": "worker", "command": "echo s >> steps.txt"}]}));
        let r = e.run_hooks_now("storefront", Some("local")).unwrap();
        assert_eq!(r["ran"], json!(["migrate", "seed"]), "{r}");
        assert_eq!(std::fs::read_to_string(dir.join("steps.txt")).unwrap(), "m\ns\n", "in order, in the service's folder");
        assert!(!up(&e, "api") && !up(&e, "worker"), "no service started");
        let pr = e.progress("storefront");
        assert_eq!((pr["kind"].as_str(), pr["phase"].as_str()), (Some("hooks"), Some("done")), "{pr}");
        assert!(e.logs.tail("storefront", Some("migrate"), 50).iter().any(|l| l.text.contains("[forge] hook migrate (local)")), "the same log line as a start");
        // Not local: refused, nothing run.
        let m = e.run_hooks_now("storefront", Some("sandbox")).unwrap_err().message;
        assert!(m.contains("run only in local environments"), "{m}");
        // No hooks there.
        assert!(e.run_hooks_now("storefront", Some("test")).unwrap_err().message.contains("no setup steps"));
        // While a service runs: refused (a start runs them only before its services).
        e.start("storefront", Some("api"), Some("local")).unwrap();
        let m = e.run_hooks_now("storefront", Some("local")).unwrap_err().message;
        assert!(m.contains("runs now (api)"), "{m}");
        e.stop("storefront", None).unwrap();
        // A failing step: the start's words, progress failed, the steps after it not run.
        profile(&e, "local", json!({"hooks": [{"name": "migrate", "service": "api", "command": "exit 3"}, {"name": "seed", "service": "worker", "command": "echo s >> steps.txt"}]}));
        let x = e.run_hooks_now("storefront", Some("local")).unwrap_err();
        assert!(x.message.contains("hook migrate failed (exit code 3)"), "{}", x.message);
        assert_eq!(e.progress("storefront")["phase"], "failed");
        assert_eq!(std::fs::read_to_string(dir.join("steps.txt")).unwrap(), "m\ns\n", "seed didn't run");
        // The route: 409 with the sentence; no MCP tool for it.
        let r = crate::api::route(&e, &tiny_http::Method::Post, &["api", "projects", "storefront", "environment", "hooks"], &Default::default(), &json!({"environment": "sandbox"}));
        assert_eq!(r.unwrap_err().0, 409);
        let tools = crate::mcp::tools().to_string();
        assert!(!tools.contains("run_hooks") && !tools.contains("environment/hooks"));
        done(e, tmp);
    }

    #[test]
    fn stop_all_stops_every_running_project_and_only_those() {
        let (e, _f, tmp) = setup("stopall");
        let dir2 = tmp.join("shop");
        std::fs::create_dir_all(&dir2).unwrap();
        let p2 = e.add_project_with(&dir2.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
        for s in e.store.services(Some(&p2.id)) {
            e.store.delete_service(&s.id).unwrap();
        }
        e.add_service(&p2.id, "web", "sleep 30", ".", None).unwrap();
        let dir3 = tmp.join("idle");
        std::fs::create_dir_all(&dir3).unwrap();
        let p3 = e.add_project_with(&dir3.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
        e.start("storefront", None, Some("local")).unwrap();
        e.start(&p2.id, None, None).unwrap();
        assert!(up(&e, "api") && up(&e, "worker") && e.any_running(&p2.id));
        let r = e.stop_all();
        let mut got: Vec<String> = r["stopped"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
        got.sort();
        let mut want = vec!["storefront".to_string(), p2.id.clone()];
        want.sort();
        assert_eq!(got, want, "{r}");
        assert!(!r["stopped"].as_array().unwrap().iter().any(|x| x == p3.id.as_str()));
        assert!(!e.any_running("storefront") && !e.any_running(&p2.id));
        // Nothing runs now: nothing to stop.
        assert!(e.stop_all()["stopped"].as_array().unwrap().is_empty());
        // The route and the MCP tool reach the same thing.
        e.start("storefront", Some("api"), Some("local")).unwrap();
        let r = crate::api::route(&e, &tiny_http::Method::Post, &["api", "projects", "stop-all"], &Default::default(), &json!({})).unwrap();
        assert_eq!(r["stopped"], json!(["storefront"]));
        e.start("storefront", Some("api"), Some("local")).unwrap();
        let r = crate::mcp::call(&e, "stop_all", &json!({})).unwrap();
        assert_eq!(r["stopped"], json!(["storefront"]));
        assert!(!up(&e, "api"));
        assert!(crate::mcp::tools().as_array().unwrap().iter().any(|t| t["name"] == "stop_all"));
        done(e, tmp);
    }

    #[test]
    fn two_switches_at_once_one_waits_then_is_told() {
        let (e, _f, tmp) = setup("race");
        profile(&e, "local", json!({"hooks": [{"name": "slow", "service": "api", "command": "sleep 5"}]}));
        let e2 = e.clone();
        let t = std::thread::spawn(move || e2.switch_env("storefront", "local", StartOpts::default()));
        let end = Instant::now() + Duration::from_secs(5);
        while e.progress("storefront")["phase"] != "hook:slow" && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(e.progress("storefront")["phase"], "hook:slow");
        let started = Instant::now();
        let m = e.switch_env("storefront", "test", StartOpts::default()).unwrap_err();
        assert!(m.contains("storefront is already switching"), "{m}");
        assert!(started.elapsed() >= Duration::from_secs(2), "it waited first");
        let r = t.join().unwrap().unwrap();
        assert_eq!(r["switched"], true, "{r}");
        assert_eq!(e.switch_env("storefront", "test", StartOpts::default()).unwrap()["switched"], true, "free again");
        done(e, tmp);
    }

    #[test]
    fn an_async_switch_answers_at_once_and_reports_through_its_status() {
        let (e, _f, tmp) = setup("async");
        profile(&e, "local", json!({"hooks": [{"name": "slow", "service": "api", "command": "sleep 2"}]}));
        let t = Instant::now();
        let r = crate::mcp::call(&e, "switch_environment", &json!({"projectId": "storefront", "environment": "local", "async": true})).unwrap();
        assert_eq!(r["started"], true);
        assert!(t.elapsed() < Duration::from_secs(1));
        let end = Instant::now() + Duration::from_secs(30);
        while !matches!(e.progress("storefront")["phase"].as_str(), Some("done" | "failed")) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        let v = crate::mcp::call(&e, "environment_profile", &json!({"projectId": "storefront", "environment": "local", "check": true})).unwrap();
        assert_eq!(v["progress"]["phase"], "done", "{v}");
        assert_eq!(v["progress"]["result"]["ran"], json!(["slow"]));
        let seg = ["api", "projects", "storefront", "environment", "status"];
        let s = crate::api::route(&e, &tiny_http::Method::Get, &seg, &BTreeMap::new(), &json!({})).unwrap();
        assert_eq!(s["result"]["started"], json!(["api", "worker"]));
        done(e, tmp);
    }

    #[test]
    fn a_hook_that_times_out_is_stopped_with_everything_it_started() {
        let (e, _f, tmp) = setup("tree");
        let p = e.project("storefront").unwrap();
        let h = profiles::Hook { name: "tree".into(), service: "api".into(), command: "sleep 300 & echo $! > child.pid; wait".into(), when: "before-start".into(), timeout_seconds: 1 };
        assert!(e.run_hook(&p, &h, "local").unwrap_err().contains("took longer"));
        let pid = std::fs::read_to_string(tmp.join("storefront").join("child.pid")).unwrap().trim().to_string();
        let gone = |pid: &str| std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| s.split_whitespace().nth(2) == Some("Z"));
        let end = Instant::now() + Duration::from_secs(5);
        while !gone(&pid) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(gone(&pid), "the grandchild {pid} is gone too");
        done(e, tmp);
    }

    #[test]
    fn diagnose_names_the_program_not_a_variable() {
        let (e, _f, tmp) = setup("diag");
        e.update_service("storefront", "api", &json!({"command": "PORT=3000 surely-not-a-program-xyz dev"})).unwrap();
        let hints = e.diagnose("storefront", "api").unwrap()["hints"].to_string();
        assert!(hints.contains("`surely-not-a-program-xyz` is not on PATH") && !hints.contains("PORT=3000"), "{hints}");
        // The command of the environment it runs in is the one checked.
        e.store.update_project_field("storefront", "run_env", Some("local")).unwrap();
        profile(&e, "local", json!({"services": {"api": {"command": "NODE_ENV=x other-missing-tool-abc"}}}));
        let hints = e.diagnose("storefront", "api").unwrap()["hints"].to_string();
        assert!(hints.contains("`other-missing-tool-abc` is not on PATH"), "{hints}");
        done(e, tmp);
    }

    #[test]
    fn connections_to_one_container_always_share_a_password() {
        let (e, f, tmp) = setup("pwk");
        e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["local"])).unwrap();
        e.connect_with("storefront", "worker", "shared:postgres", Some("WORKER_DB_URL"), &opts(&["test"])).unwrap();
        let pw = |env: &str, n: &str| containers::url_parts(&val(&e, env, n).unwrap()).unwrap().password;
        assert_eq!(pw("local", "DATABASE_URL"), pw("test", "WORKER_DB_URL"));
        // They disagree (one edited by hand): a new password, and every URL Forge wrote for it gets it.
        e.vault.set("project:storefront", "test", "WORKER_DB_URL", "postgres://storefront:Other1pw@127.0.0.1:18032/storefront_dev").unwrap();
        e.connect_with("storefront", "worker", "shared:postgres", Some("THIRD_URL"), &opts(&["local"])).unwrap();
        assert_eq!(f.calls().last().unwrap(), "provision postgres new");
        let now = pw("local", "THIRD_URL");
        assert_eq!((pw("local", "DATABASE_URL"), pw("test", "WORKER_DB_URL")), (now.clone(), now));
        // The one they share can't be given back (not letters and digits): the same.
        for (env, n) in [("local", "DATABASE_URL"), ("test", "WORKER_DB_URL"), ("local", "THIRD_URL")] {
            e.vault.set("project:storefront", env, n, "postgres://storefront:p%40ss@127.0.0.1:18032/storefront_dev").unwrap();
        }
        e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["local"])).unwrap();
        let now = pw("local", "DATABASE_URL");
        assert!(super::safe_password(&now));
        assert_eq!((pw("test", "WORKER_DB_URL"), pw("local", "THIRD_URL")), (now.clone(), now));
        done(e, tmp);
    }

    #[test]
    fn agents_change_what_runs_only_in_local_environments() {
        let (e, _f, tmp) = setup("agentprof");
        let c = |a: Value| crate::mcp::call(&e, "environment_profile", &a);
        for a in [
            json!({"projectId": "storefront", "environment": "sandbox", "hooks": []}),
            json!({"projectId": "storefront", "environment": "sandbox", "services": {"api": {"enabled": false}}}),
        ] {
            assert!(c(a.clone()).unwrap_err().contains("ask the person to change this in the Forge window"), "{a}");
        }
        c(json!({"projectId": "storefront", "environment": "local", "services": {"api": {"command": "echo local-api"}}})).unwrap();
        profile(&e, "prod", json!({"services": {"worker": {"command": "node prod-worker.js"}}}));
        let v = c(json!({"projectId": "storefront", "environment": "prod"})).unwrap();
        assert_eq!(v["commands"][1], json!({"service": "worker", "command": "node prod-worker.js", "override": true, "enabled": true}));
        let m = crate::mcp::call(&e, "start", &json!({"projectId": "storefront", "environment": "prod"})).unwrap_err();
        assert!(m.contains("api: `sleep 30`") && m.contains("worker: `node prod-worker.js` (prod's own command)"), "{m}");
        done(e, tmp);
    }

    #[test]
    fn a_hook_waits_for_its_database_and_names_stay_apart() {
        let (e, f, tmp) = setup("hookdb");
        e.connect_with("storefront", "api", "shared:postgres", None, &opts(&["local"])).unwrap();
        profile(&e, "local", json!({"hooks": [{"name": "migrate", "service": "api", "command": "touch migrated"}]}));
        *f.docker.lock().unwrap() = Some(false);
        let m = e.start_full("storefront", None, Some("local"), StartOpts { force: true, ..Default::default() }).unwrap_err().message;
        assert!(m.contains("hook migrate didn't run") && m.contains("Docker isn't answering"), "{m}");
        assert!(!tmp.join("storefront").join("migrated").exists());
        *f.docker.lock().unwrap() = Some(true);
        assert!(e.add_service("storefront", "migrate", "x", ".", None).unwrap_err().contains("hook"));
        // Deleting an environment takes its hooks and overrides with it and keeps its safety.
        profile(&e, "sandbox", json!({"safety": "production", "services": {"api": {"enabled": false}}}));
        layers::delete_environment(&e, &e.project("storefront").unwrap(), "sandbox").unwrap();
        assert_eq!(profiles::service_env(&e, "storefront:api", "sandbox"), profiles::ServiceEnv::default());
        layers::add_environment(&e, &e.project("storefront").unwrap(), "sandbox", None, None, None).unwrap();
        assert_eq!(profiles::safety(&e, "storefront", "sandbox"), profiles::Safety::Production);
        done(e, tmp);
    }

    /// Security package P4: commands, environment safety, settings, copies, export, the key.
    mod p4_security {
        use super::*;
        use crate::authority::{Caller, with_caller};
        use crate::ext::envplus::layers::{self, Layer};

        fn ask_of(e: &Engine) -> (String, String) {
            let l = crate::approvals::list(e);
            let a = l.as_array().unwrap().iter().find(|a| a["kind"] == "command").expect("a command approval is open");
            (a["id"].as_str().unwrap().to_string(), a["digest"].as_str().unwrap().to_string())
        }

        #[test]
        fn an_agent_set_command_blocks_the_start_until_the_person_allows_it() {
            let (e, _f, tmp) = setup("p4cmd");
            e.vault.set("project:storefront", "dev", "CANARY_P4", "canary-value-1").unwrap();
            // The person's own change is approved at once.
            with_caller(Caller::Window, || e.update_service("storefront", "api", &json!({"command": "sleep 29"})).unwrap());
            assert!(crate::authority::command_ok(&e, &e.service_by_name("storefront", "api").unwrap()));
            // An agent's is not.
            e.update_service("storefront", "api", &json!({"command": "sleep 31"})).unwrap();
            let err = e.start_full("storefront", Some("api"), Some("dev"), StartOpts::default()).unwrap_err();
            assert!(err.message.contains("approval ap_"), "{}", err.message);
            assert_eq!(err.blockers[0].kind, "approval");
            let (id, digest) = ask_of(&e);
            assert_eq!(err.blockers[0].target.as_deref(), Some(id.as_str()));
            // An agent can't answer; the person can.
            assert!(crate::approvals::answer(&e, &id, true, &digest).is_err());
            with_caller(Caller::Window, || crate::approvals::answer(&e, &id, true, &digest)).unwrap();
            e.start("storefront", Some("api"), Some("dev")).unwrap();
            e.stop("storefront", None).unwrap();
            // Changing nothing leaves it approved.
            e.update_service("storefront", "api", &json!({"command": "sleep 31"})).unwrap();
            assert!(crate::authority::command_ok(&e, &e.service_by_name("storefront", "api").unwrap()));
            // A service an agent adds is unapproved; a bad folder is refused.
            e.add_service("storefront", "extra", "sleep 5", ".", None).unwrap();
            assert!(!crate::authority::command_ok(&e, &e.service_by_name("storefront", "extra").unwrap()));
            assert!(e.add_service("storefront", "evil", "x", "../..", None).is_err());
            done(e, tmp);
        }

        #[test]
        fn an_unclassified_environment_starts_from_the_window_and_not_for_an_agent() {
            let (e, _f, tmp) = setup("p4unset");
            let p = e.project("storefront").unwrap();
            layers::add_environment(&e, &p, "prod-eu", None, None, None).unwrap();
            assert_eq!(profiles::safety(&e, "storefront", "prod-eu"), profiles::Safety::Production);
            assert!(profiles::safety_unset(&e, "storefront", "prod-eu"));
            assert!(!profiles::safety_unset(&e, "storefront", "local") && !profiles::safety_unset(&e, "storefront", "test"));
            let m = e.start("storefront", Some("api"), Some("prod-eu")).unwrap_err();
            assert!(m.contains("classified"), "{m}");
            crate::api::as_window(|| e.start("storefront", Some("api"), Some("prod-eu"))).unwrap();
            e.stop("storefront", None).unwrap();
            let v = layers::environments(&e, &p);
            assert_eq!(v["environments"].as_array().unwrap().iter().find(|x| x["slug"] == "prod-eu").unwrap()["safetyUnset"], true);
            // The person picks once; it is remembered.
            profiles::set(&e, &p, "prod-eu", &json!({"safety": "shared"}), true).unwrap();
            assert!(!profiles::safety_unset(&e, "storefront", "prod-eu"));
            assert_eq!(profiles::safety(&e, "storefront", "prod-eu"), profiles::Safety::Shared);
            done(e, tmp);
        }

        #[test]
        fn an_agent_cannot_add_system_or_whole_home_folders() {
            let (e, _f, tmp) = setup("l12");
            let home = crate::platform::home();
            for bad in ["/", "/etc", "/etc/nginx", "/usr/lib", "/root", "/mnt", "/mnt/c", "/mnt/c/Users", "/mnt/c/Users/someone", "/mnt/c/Windows/System32", "/mnt/d/Program Files", "/home"] {
                let m = e.agent_import_ok(Path::new(bad)).unwrap_err();
                assert!(m.contains("Only the person"), "{bad}: {m}");
                with_caller(Caller::Window, || e.agent_import_ok(Path::new(bad)).unwrap());
            }
            assert!(e.agent_import_ok(&home).is_err());
            assert!(e.agent_import_ok(&e.data).is_err());
            for ok in ["/mnt/c/Users/someone/code/app", "/mnt/d/work", "/opt/app", "/srv/site", "/var/www/site"] {
                e.agent_import_ok(Path::new(ok)).unwrap_or_else(|m| panic!("{ok}: {m}"));
            }
            done(e, tmp);
        }

        #[test]
        fn a_copy_from_a_more_protected_environment_needs_the_person_and_raises_the_target() {
            let (e, _f, tmp) = setup("p4copy");
            let p = e.project("storefront").unwrap();
            e.vault.set("project:storefront", "prod", "CANARY_P4", "canary-value-2").unwrap();
            let l = Layer::Project("storefront".into());
            let rows = || layers::copy_plan(&e, std::slice::from_ref(&l), "prod", "local").unwrap();
            let m = layers::copy_apply(&e, rows(), "prod", "local", false, None, true).unwrap_err();
            assert!(m.contains("Only the person"), "an agent can't, even saying confirm: {m}");
            with_caller(Caller::Window, || {
                let m = layers::copy_apply(&e, rows(), "prod", "local", false, None, false).unwrap_err();
                assert!(m.contains("Confirm"), "{m}");
                assert!(layers::copy_downward(&e, &rows(), "prod", "local").is_some());
                layers::copy_apply(&e, rows(), "prod", "local", false, None, true).unwrap();
            });
            assert_eq!(e.vault.values("project:storefront", "local").unwrap().get("CANARY_P4").map(String::as_str), Some("canary-value-2"));
            assert_eq!(profiles::safety(&e, &p.id, "local"), profiles::Safety::Production, "the target takes the source's safety");
            done(e, tmp);
        }

        #[test]
        fn project_folders_are_the_persons_and_there_is_no_outside_vault() {
            let (e, _f, tmp) = setup("p4set");
            crate::authority::enforce_for_test(&e);
            assert!(e.patch_settings(&json!({"projectFolders": {"x": "/tmp"}})).unwrap_err().contains("Only the person"));
            with_caller(Caller::Window, || {
                // Forge's own vault is the only place values live: the old outside-vault settings are unknown now.
                for k in ["endpoints", "infisicalClientId", "infisicalClientSecret"] {
                    let err = e.patch_settings(&json!({k: "x"})).unwrap_err();
                    assert!(err.contains("unknown setting"), "{k}: {err}");
                }
            });
            let s = e.settings();
            assert!(s.get("endpoints").is_none() && s.get("infisicalClientId").is_none() && s.get("vault").is_none(), "{s}");
            done(e, tmp);
        }

        #[test]
        fn export_is_the_windows_alone_and_replaces_rather_than_writes_into() {
            use std::os::unix::fs::{PermissionsExt, symlink};
            let (e, _f, tmp) = setup("p4exp");
            e.vault.set("project:storefront", "dev", "CANARY_P4", "canary-value-3").unwrap();
            let l = Layer::Project("storefront".into());
            let f = tmp.join("out.env");
            let path = f.to_string_lossy().into_owned();
            assert!(layers::export(&e, &l, "dev", &path, false, false).unwrap_err().contains("Only the person at this computer"));
            assert!(!f.exists());
            with_caller(Caller::Window, || {
                std::fs::write(&f, "old").unwrap();
                std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o666)).unwrap();
                let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&f).unwrap());
                layers::export(&e, &l, "dev", &path, false, true).unwrap();
                let m = std::fs::metadata(&f).unwrap();
                assert_eq!(m.permissions().mode() & 0o777, 0o600);
                assert_ne!(std::os::unix::fs::MetadataExt::ino(&m), inode, "a new file, not the pre-made one");
                assert!(std::fs::read_to_string(&f).unwrap().contains("CANARY_P4"));
                let link = tmp.join("link.env");
                symlink(&f, &link).unwrap();
                assert!(layers::export(&e, &l, "dev", &link.to_string_lossy(), false, true).unwrap_err().contains("link"));
            });
            done(e, tmp);
        }

        #[test]
        fn a_missing_key_is_made_only_for_an_empty_store() {
            let (e, _f, tmp) = setup("p4key");
            e.vault.set("project:storefront", "dev", "CANARY_P4", "canary-value-4").unwrap();
            let data = e.data.clone();
            e.shutdown();
            drop(e);
            std::fs::remove_file(data.join("secret.key")).unwrap();
            let err = Engine::open(data.clone()).err().expect("stops");
            assert!(err.contains("Restore") && err.contains("secret.key"), "{err}");
            assert!(!data.join("secret.key").exists(), "no new key was made");
            let empty = tmp.join("empty");
            let e2 = Engine::open(empty.clone()).unwrap();
            assert!(empty.join("secret.key").exists());
            e2.shutdown();
            drop(e2);
            let _ = std::fs::remove_dir_all(tmp);
        }

        #[test]
        fn the_data_folder_and_database_are_the_users_alone() {
            use std::os::unix::fs::PermissionsExt;
            let (e, _f, tmp) = setup("p4mode");
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&e.data), 0o700);
            assert_eq!(mode(&e.data.join("forge.db")), 0o600);
            assert_eq!(mode(&e.data.join("secret.key")), 0o600);
            done(e, tmp);
        }

        #[test]
        fn an_agent_may_not_import_the_home_folder_or_the_data_folder() {
            let (e, _f, tmp) = setup("p4add");
            assert!(e.add_project(&e.data.to_string_lossy()).is_err());
            assert!(e.add_project(&crate::platform::home().to_string_lossy()).is_err());
            done(e, tmp);
        }
    }
}
