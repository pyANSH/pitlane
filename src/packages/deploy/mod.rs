//! Package `deploy`: SSH / Docker deploys (Kamal, static, Coolify, artefacts) and rollback. Wraps `ext::deploys`
//! (its tables stay in `ext::SCHEMAS`, slot `deploys`). Replaces the old Deploy extra.

use super::{Package, Routed};
use crate::engine::Engine;
use serde_json::Value;
use std::collections::BTreeMap;
use tiny_http::Method;

pub struct Deploy;

impl Package for Deploy {
    fn name(&self) -> &'static str {
        "deploy"
    }
    fn title(&self) -> &'static str {
        "Deploy"
    }
    fn summary(&self) -> &'static str {
        "Deploy targets (SSH, Docker, Kamal, Coolify, static), deploys and rollback."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn tables(&self) -> &'static [&'static str] {
        &["deploys", "deploy_targets"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["deploy_targets", "deploy", "deploy_status", "rollback"]
    }
    fn tools(&self) -> Vec<Value> {
        crate::ext::deploys::tools()
    }
    fn call(&self, e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
        crate::ext::deploys::call(e, name, a)
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "deploy-targets", ..] | ["api", "deploys", ..] | ["api", "artefacts", ..] | ["api", "projects", _, "deploys" | "deploy-settings" | "rollback", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
        crate::ext::deploys::route(e, m, seg, q, b)
    }
    fn background(&self, e: &Engine) {
        crate::ext::deploys::background(e);
    }
    fn cli_verbs(&self) -> &'static [&'static str] {
        &["deploys"]
    }
    fn cli(&self, cmd: &str, rest: &[&str]) -> Option<i32> {
        crate::ext::deploys::cli(cmd, rest)
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["last-deploy"]
    }
}
