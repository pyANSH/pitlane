//! Package `databases`: databases, caches, queues and search in Docker, started on demand, and `connect` (an app gets
//! its own database and user, the URL goes into the vault). Wraps what core had (PLAN-v4): the shared containers
//! (`containers.rs`), the `connect` tool (`mcp.rs`), the Databases page and the size guard's routes and tool
//! (`ext::dbguard`). Projects that already use a database keep starting it when not installed (their data is never
//! cut off); the size guard's watch stays on in core for the same reason.

use super::{Package, PageHook, Routed, UiHooks};
use crate::engine::Engine;
use serde_json::Value;
use std::collections::BTreeMap;
use tiny_http::Method;

pub struct Databases;

impl Package for Databases {
    fn name(&self) -> &'static str {
        "databases"
    }
    fn title(&self) -> &'static str {
        "Databases"
    }
    fn summary(&self) -> &'static str {
        "Databases, caches, queues and search in Docker, started when a project needs them; connect gives an app its own."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["connect", "database_sizes"]
    }
    fn tools(&self) -> Vec<Value> {
        // `connect` is defined with core's tools (mcp.rs); the size guard's tool here.
        crate::ext::dbguard::tools()
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        crate::ext::dbguard::call(e, name, a)
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "containers", ..] | ["api", "databases", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
        crate::ext::dbguard::route(e, m, seg, q, b)
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[PageHook { id: "databases", title: "Databases" }], ..Default::default() }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["database-sizes"]
    }
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::pages::databases(app, ui);
    }
}
