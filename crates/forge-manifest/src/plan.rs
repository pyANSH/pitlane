//! Resolution helpers: what starts, in which order, with which values, for one environment.

use std::collections::HashSet;

use crate::model::{Aws, Env, Limits, Manifest, Map, Runner, Safety};
use crate::parse::Problem;
use crate::shell::{classify, RunKind};

/// Everything `forge up` needs for one environment, in start order.
#[derive(Debug, Clone, PartialEq)]
pub struct StartPlan {
    pub env: String,
    pub safety: Safety,
    pub aws: Option<Aws>,
    /// Resources to start first (the environment's list, in file order).
    pub resources: Vec<String>,
    /// Private connections to open before the apps.
    pub tunnels: Vec<String>,
    /// Local port of each tunnel, same order as `tunnels`.
    pub tunnel_ports: Vec<u16>,
    /// Steps before start, in order (empty unless the environment is local).
    pub before: Vec<PlannedJob>,
    /// Apps in start order: everything an app needs comes before it.
    pub apps: Vec<PlannedApp>,
}

/// One port in use by a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortUse {
    /// App name, or tunnel name when `tunnel` is true.
    pub name: String,
    pub port: u16,
    pub tunnel: bool,
}

/// A value an app gets from a resource: `name` = `template` with `{url}`, `{host}`... filled by the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Given {
    pub resource: String,
    pub name: String,
    pub template: String,
}

/// An app with this environment's changes applied.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedApp {
    pub name: String,
    /// Folder from the project root (`.` when not set).
    pub dir: String,
    pub run: String,
    pub kind: RunKind,
    pub port: Option<u16>,
    pub open: bool,
    pub health: Option<String>,
    /// Apps and resources it needs.
    pub needs: Vec<String>,
    pub limits: Option<Limits>,
    pub runner: Runner,
    pub image: Option<String>,
    pub dockerfile: Option<String>,
    /// Plain values: environment `values`, then the app's, then the environment's change for it,
    /// then `PORT` when the app has a port.
    pub values: Map<String>,
    /// Names from `[secret]` this app gets. Values come from the vault, never from the file.
    pub secrets: Vec<String>,
    /// Values from the environment's resources (empty outside local environments).
    pub gives: Vec<Given>,
}

/// A job with this environment's changes applied.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedJob {
    pub name: String,
    pub dir: String,
    pub run: String,
    pub kind: RunKind,
    pub needs: Vec<String>,
    pub limits: Option<Limits>,
    pub runner: Runner,
    pub image: Option<String>,
    pub dockerfile: Option<String>,
    pub values: Map<String>,
    pub secrets: Vec<String>,
    pub gives: Vec<Given>,
    pub timeout_seconds: Option<u64>,
}

impl StartPlan {
    /// Ports the apps listen on and the local ports of the tunnels.
    pub fn ports(&self) -> Vec<PortUse> {
        let mut out: Vec<PortUse> = self
            .apps
            .iter()
            .filter_map(|a| a.port.map(|p| PortUse { name: a.name.clone(), port: p, tunnel: false }))
            .collect();
        out.extend(
            self.tunnels.iter().zip(&self.tunnel_ports).map(|(t, p)| PortUse { name: t.clone(), port: *p, tunnel: true }),
        );
        out
    }
    /// The app a person opens in a browser (`open = true`), if it is in this plan.
    pub fn open_app(&self) -> Option<&PlannedApp> {
        self.apps.iter().find(|a| a.open)
    }
    pub fn app(&self, name: &str) -> Option<&PlannedApp> {
        self.apps.iter().find(|a| a.name == name)
    }
}

pub(crate) const LOCAL_NAMES: &[&str] = &["local", "dev", "test"];
pub(crate) const PRODUCTION_NAMES: &[&str] = &["prod", "production", "live"];

impl Manifest {
    /// Environment names: the declared ones, or just `local` when the file has none.
    pub fn env_names(&self) -> Vec<String> {
        if self.env.is_empty() { vec!["local".to_string()] } else { self.env.keys().cloned().collect() }
    }

    /// The environment used when none is named.
    pub fn default_env(&self) -> &str {
        self.default_env.as_deref().unwrap_or("local")
    }

    /// An environment by name. A file with no `[env.*]` has an implicit `local` that starts every resource.
    pub fn env_or_implicit(&self, name: &str) -> Option<Env> {
        if self.env.is_empty() {
            return (name == "local")
                .then(|| Env { resources: self.resource.keys().cloned().collect(), ..Env::default() });
        }
        self.env.get(name).cloned()
    }

    /// How careful to be in `env`. The `safety` key wins; otherwise `prod`, `production`, `live` are
    /// production; `local`, `dev`, `test` and any environment that lists resources are local;
    /// everything else (and unknown names) is shared.
    pub fn safety(&self, env: &str) -> Safety {
        let e = self.env_or_implicit(env);
        if let Some(s) = e.as_ref().and_then(|e| e.safety) {
            return s;
        }
        let lower = env.to_ascii_lowercase();
        if PRODUCTION_NAMES.contains(&lower.as_str()) {
            return Safety::Production;
        }
        if LOCAL_NAMES.contains(&lower.as_str()) || e.is_some_and(|e| !e.resources.is_empty()) {
            return Safety::Local;
        }
        Safety::Shared
    }

    /// Does this app exist in `env` (its `envs` list, when set)?
    pub fn app_in_env(&self, app: &str, env: &str) -> bool {
        self.app.get(app).is_some_and(|a| a.envs.as_ref().is_none_or(|l| l.iter().any(|e| e == env)))
    }

    pub fn job_in_env(&self, job: &str, env: &str) -> bool {
        self.job.get(job).is_some_and(|j| j.envs.as_ref().is_none_or(|l| l.iter().any(|e| e == env)))
    }

    /// Secret names an app or job gets (entries with no `apps` go to everyone).
    pub fn secrets_for(&self, name: &str) -> Vec<String> {
        self.secret
            .iter()
            .filter(|(_, s)| s.apps.is_empty() || s.apps.iter().any(|a| a == name))
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// The app marked `open = true` (the first one when the file wrongly has several).
    pub fn open_app(&self) -> Option<&str> {
        self.app.iter().find(|(_, a)| a.open).map(|(k, _)| k.as_str())
    }

    fn gives_for(&self, env: &Env, safety: Safety) -> Vec<Given> {
        if safety != Safety::Local {
            return Vec::new();
        }
        env.resources
            .iter()
            .filter_map(|r| self.resource.get(r).map(|res| (r, res)))
            .flat_map(|(r, res)| {
                res.gives.iter().map(move |(k, v)| Given { resource: r.clone(), name: k.clone(), template: v.clone() })
            })
            .collect()
    }

    fn not_found(&self, path: &str, message: String, fix: impl Into<String>) -> Problem {
        Problem::new(self.spans.line(path), path, message, fix)
    }

    /// One app as it runs in `env`.
    pub fn planned_app(&self, name: &str, env: &str) -> Result<PlannedApp, Problem> {
        let e = self.env_or_implicit(env).ok_or_else(|| self.unknown_env(env))?;
        let safety = self.safety(env);
        let a = self.app.get(name).ok_or_else(|| {
            self.not_found("app", format!("There is no app called `{name}`."), format!("Apps in this file: {}.", list(self.app.keys())))
        })?;
        let o = e.app.get(name).cloned().unwrap_or_default();
        let mut values = e.values.clone();
        values.extend(a.values.clone());
        values.extend(o.values.clone());
        let port = o.port.or(a.port);
        if let Some(p) = port {
            values.insert("PORT".to_string(), p.to_string());
        }
        let run = o.run.unwrap_or_else(|| a.run.clone());
        Ok(PlannedApp {
            name: name.to_string(),
            dir: o.dir.or_else(|| a.dir.clone()).unwrap_or_else(|| ".".to_string()),
            kind: classify(&run),
            run,
            port,
            open: a.open,
            health: o.health.or_else(|| a.health.clone()),
            needs: o.needs.unwrap_or_else(|| a.needs.clone()),
            limits: o.limits.or_else(|| a.limits.clone()),
            runner: a.runner,
            image: a.image.clone(),
            dockerfile: a.dockerfile.clone(),
            values,
            secrets: self.secrets_for(name),
            gives: self.gives_for(&e, safety),
        })
    }

    /// One job as it runs in `env` (for "Run" and for `before`).
    pub fn planned_job(&self, name: &str, env: &str) -> Result<PlannedJob, Problem> {
        let e = self.env_or_implicit(env).ok_or_else(|| self.unknown_env(env))?;
        let safety = self.safety(env);
        let j = self.job.get(name).ok_or_else(|| {
            self.not_found("job", format!("There is no job called `{name}`."), format!("Jobs in this file: {}.", list(self.job.keys())))
        })?;
        let o = e.job.get(name).cloned().unwrap_or_default();
        let mut values = e.values.clone();
        values.extend(j.values.clone());
        values.extend(o.values.clone());
        let run = o.run.unwrap_or_else(|| j.run.clone());
        Ok(PlannedJob {
            name: name.to_string(),
            dir: o.dir.or_else(|| j.dir.clone()).unwrap_or_else(|| ".".to_string()),
            kind: classify(&run),
            run,
            needs: o.needs.unwrap_or_else(|| j.needs.clone()),
            limits: o.limits.or_else(|| j.limits.clone()),
            runner: j.runner,
            image: j.image.clone(),
            dockerfile: j.dockerfile.clone(),
            values,
            secrets: self.secrets_for(name),
            gives: self.gives_for(&e, safety),
            timeout_seconds: j.timeout_seconds,
        })
    }

    fn unknown_env(&self, env: &str) -> Problem {
        self.not_found(
            "env",
            format!("There is no environment called `{env}`."),
            format!("Environments in this file: {}.", list(self.env_names().iter())),
        )
    }

    /// What to start for `env`. `only` = these apps and what they need; `None` = every app in the
    /// environment. Resources and tunnels are always the environment's full lists; `before` jobs only
    /// run where safety is local.
    pub fn plan(&self, env: &str, only: Option<&[&str]>) -> Result<StartPlan, Problem> {
        let e = self.env_or_implicit(env).ok_or_else(|| self.unknown_env(env))?;
        let safety = self.safety(env);
        let wanted: Vec<String> = match only {
            Some(names) => {
                for n in names {
                    if !self.app.contains_key(*n) {
                        return Err(self.not_found(
                            "app",
                            format!("There is no app called `{n}`."),
                            format!("Apps in this file: {}.", list(self.app.keys())),
                        ));
                    }
                }
                names.iter().map(|s| s.to_string()).collect()
            }
            None => self.app.keys().filter(|a| self.app_in_env(a, env)).cloned().collect(),
        };
        // Close over `needs` (apps only; resources start first anyway).
        let mut planned: Map<PlannedApp> = Map::new();
        let mut stack = wanted;
        while let Some(n) = stack.pop() {
            if planned.contains_key(&n) {
                continue;
            }
            if !self.app_in_env(&n, env) {
                return Err(self.not_found(
                    &format!("app.{n}.envs"),
                    format!("The app `{n}` is not part of the `{env}` environment."),
                    "Add the environment to its `envs` list, or start it in another environment.",
                ));
            }
            let p = self.planned_app(&n, env)?;
            for need in &p.needs {
                if self.app.contains_key(need) {
                    stack.push(need.clone());
                } else if !self.resource.contains_key(need) {
                    return Err(self.not_found(
                        &format!("app.{n}.needs"),
                        format!("The app `{n}` needs `{need}`, but nothing has that name."),
                        "Fix the name in `needs`.",
                    ));
                }
            }
            planned.insert(n, p);
        }
        let apps = self.topo(planned)?;
        let before = if safety == Safety::Local {
            e.before.iter().map(|j| self.planned_job(j, env)).collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };
        Ok(StartPlan {
            env: env.to_string(),
            safety,
            aws: e.aws.clone(),
            resources: if safety == Safety::Local { e.resources.clone() } else { Vec::new() },
            tunnel_ports: e.tunnels.iter().map(|t| self.tunnel.get(t).map(|t| t.local_port()).unwrap_or(0)).collect(),
            tunnels: e.tunnels.clone(),
            before,
            apps,
        })
    }

    /// Order apps so each comes after the apps it needs; ties keep file order.
    fn topo(&self, mut set: Map<PlannedApp>) -> Result<Vec<PlannedApp>, Problem> {
        let order: Vec<String> = self.app.keys().filter(|k| set.contains_key(*k)).cloned().collect();
        let mut done: HashSet<String> = HashSet::new();
        let mut out = Vec::new();
        while out.len() < order.len() {
            let next = order.iter().find(|n| {
                !done.contains(*n) && set[*n].needs.iter().all(|d| !set.contains_key(d) || done.contains(d))
            });
            match next {
                Some(n) => {
                    done.insert(n.clone());
                    out.push(n.clone());
                }
                None => {
                    let stuck: Vec<&String> = order.iter().filter(|n| !done.contains(*n)).collect();
                    let first = stuck[0];
                    return Err(self.not_found(
                        &format!("app.{first}.needs"),
                        format!("These apps need each other in a circle: {}.", list(stuck.iter())),
                        "Remove one of the names from `needs` so one app can start first.",
                    ));
                }
            }
        }
        Ok(out.into_iter().map(|n| set.shift_remove(&n).expect("planned")).collect())
    }
}

pub(crate) fn list<I, S>(items: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let v: Vec<String> = items.into_iter().map(|s| format!("`{}`", s.as_ref())).collect();
    if v.is_empty() { "none".to_string() } else { v.join(", ") }
}
