//! Tenants in memory and a machine whose answers the test sets (instances and task tests).

use crate::engine::{Engine, R, Tenants};
use crate::ext::envplus::profiles::Probe;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub(crate) struct Fake {
    pub calls: Mutex<Vec<String>>,
    /// (kind, project) -> password
    pub tenants: Mutex<HashMap<(String, String), String>>,
    /// The engine's containers: tenant names come from the real `tenant_name` (recorded in `dbTenants`, hashed on a
    /// clash), so a test sees the name the real one would use.
    containers: crate::containers::Containers,
    /// Set: `provision_with` fails (Docker not answering).
    pub fail: std::sync::atomic::AtomicBool,
}

impl Fake {
    pub fn install(e: &mut Engine) -> Arc<Fake> {
        let f = Arc::new(Fake { calls: Default::default(), tenants: Default::default(), containers: e.containers.clone(), fail: Default::default() });
        e.tenants = f.clone();
        e.probe = f.clone();
        f
    }
    pub fn has(&self, kind: &str, project: &str) -> bool {
        self.tenants.lock().unwrap().contains_key(&(kind.to_string(), project.to_string()))
    }
    /// The tenant name a project's database has (the real naming).
    pub fn tenant(&self, project: &str) -> String {
        self.containers.tenant_name(project, false)
    }
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Tenants for Fake {
    fn ensure(&self, kind: &str) -> R<()> {
        self.calls.lock().unwrap().push(format!("ensure {kind}"));
        Ok(())
    }
    fn provision_with(&self, kind: &str, project: &str, password: Option<&str>) -> R<String> {
        self.calls.lock().unwrap().push(format!("provision {kind} {project}"));
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("Docker isn't answering".into());
        }
        let pw = password.map(String::from).unwrap_or_else(|| format!("fakepw{}", crate::vault::random_hex(6)));
        self.tenants.lock().unwrap().insert((kind.into(), project.into()), pw.clone());
        let t = self.containers.tenant_name(project, true);
        Ok(match crate::containers::split_kind(kind).0 {
            "s3" => "http://127.0.0.1:18045".into(),
            "valkey" => format!("redis://{t}:{pw}@127.0.0.1:18079"),
            _ => format!("postgres://{t}:{pw}@127.0.0.1:18032/{t}_dev"),
        })
    }
    fn tenant_ok(&self, kind: &str, project: &str) -> R<bool> {
        Ok(self.has(kind, project))
    }
    fn deprovision(&self, kind: &str, project: &str) -> R<()> {
        self.calls.lock().unwrap().push(format!("deprovision {kind} {project}"));
        self.tenants.lock().unwrap().remove(&(kind.to_string(), project.to_string()));
        Ok(())
    }
    fn info(&self, kind: &str) -> Value {
        json!({"container": crate::containers::name_of(kind)})
    }
    fn port(&self, kind: &str) -> u16 {
        match crate::containers::split_kind(kind).0 {
            "s3" => 18045,
            "valkey" => 18079,
            _ => 18032,
        }
    }
    fn create_bucket(&self, _kind: &str, _bucket: &str) -> R<()> {
        Ok(())
    }
}

impl Probe for Fake {
    fn docker(&self) -> Option<bool> {
        Some(true)
    }
}
