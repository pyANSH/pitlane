//! Package `share`: share a running service over Tailscale (the tailnet, a public link, or one named person). Wraps
//! `ext::network` (its tables stay in `ext::SCHEMAS`, slot `network`).

use super::{Package, PageHook, Routed, UiHooks};
use crate::engine::Engine;
use serde_json::Value;
use std::collections::BTreeMap;
use tiny_http::Method;

pub struct Share;

impl Package for Share {
    fn name(&self) -> &'static str {
        "share"
    }
    fn title(&self) -> &'static str {
        "Sharing"
    }
    fn summary(&self) -> &'static str {
        "Share a running app over Tailscale: your tailnet, a public link, or one named person."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn tables(&self) -> &'static [&'static str] {
        &["shares"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["share", "close_share", "share_targets"]
    }
    fn tools(&self) -> Vec<Value> {
        crate::ext::network::tools()
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        crate::ext::network::call(e, name, a)
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "shares", ..] | ["api", "share-targets"] | ["api", "tailscale", ..] | ["api", "projects", _, "sharing"])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
        crate::ext::network::route(e, m, seg, q, b)
    }
    fn background(&self, e: &Engine) {
        crate::ext::network::background(e, super::job(e, "share"));
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[PageHook { id: "sharing", title: "Sharing" }], project_tab: Some("Sharing"), settings: None }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["open-shares"]
    }
    #[cfg(feature = "ui")]
    fn page(&self, _id: &str, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::pages::sharing(app, ui);
    }
    #[cfg(feature = "ui")]
    fn project_tab(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui, p: &crate::ui::Proj) {
        crate::ui::project::sharing_tab(app, ui, p);
    }
}
