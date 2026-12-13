//! Feature modules (milestone 2+). Each one owns its file(s) and plugs in here: its tables (one migration each,
//! in this order, never reordered), its API routes, its MCP tools, its background jobs and its CLI verbs.

use crate::engine::Engine;
use serde_json::Value;
use std::collections::BTreeMap;
use tiny_http::Method;

pub mod deploys;
pub mod git;
pub mod network;
pub mod setup;
pub mod envplus;
pub mod devtools;
/// No tables: it copies the whole database instead.
pub mod backup;
/// Storage guard for Forge's databases. No tables (settings only).
pub mod dbguard;
/// The SQL of removed modules' migrations (kept so old databases keep their history).
pub mod retired;

/// Module names, in the same order as SCHEMAS (they name the migrations).
pub const NAMES: &[&str] = &["objectives", "deploys", "portfolio", "git", "network", "authenticator", "setup", "envplus", "devtools", "agents"];

/// Appended after store.rs's base schema, one migration per module. Order is fixed forever.
// `authenticator` stays as an empty historical migration slot; removed modules' slots keep their SQL (`retired`).
pub const SCHEMAS: &[&str] = &[retired::OBJECTIVES, deploys::SCHEMA, retired::PORTFOLIO, git::SCHEMA, network::SCHEMA, "", setup::SCHEMA, envplus::SCHEMA, devtools::SCHEMA, retired::AGENTS];

pub type Routed = Option<Result<Value, (u16, String)>>;

pub fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Routed {
    // Packages first (the package manager and installed packages: deploy, git, share, databases...).
    crate::packages::route(e, m, seg, q, b)
        .or_else(|| setup::route(e, m, seg, q, b))
        .or_else(|| envplus::route(e, m, seg, q, b))
        .or_else(|| devtools::route(e, m, seg, q, b))
        .or_else(|| backup::route(e, m, seg, q, b))
        .or_else(|| crate::extras::route(e, m, seg, q, b))
}

/// Core modules' tools. Packages' tools come from `packages::all_tools` (mcp::all_tools).
pub fn tools() -> Vec<Value> {
    let mut v = vec![];
    v.extend(setup::tools());
    v.extend(envplus::tools());
    v
}

pub fn call(e: &Engine, name: &str, a: &Value) -> Option<Result<Value, String>> {
    crate::packages::call(e, name, a).or_else(|| setup::call(e, name, a)).or_else(|| envplus::call(e, name, a))
}

pub fn background(e: &Engine) {
    setup::background(e);
    envplus::background(e);
    devtools::background(e);
    // The disk guard of Forge's database containers stays on whether or not the databases package is installed:
    // projects that already use a database keep starting it.
    dbguard::background(e);
    // Forge's skill for Claude Code on this computer (was part of the sharing loop's start).
    if !cfg!(test) {
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_secs(2));
            setup::agent::install_machine_skill();
        });
    }
    // Installed packages' jobs (deploy recovery, open shares...).
    crate::packages::background(e);
}

pub fn cli(cmd: &str, rest: &[&str]) -> Option<i32> {
    crate::packages::cli(cmd, rest).or_else(|| setup::cli(cmd, rest)).or_else(|| envplus::cli(cmd, rest))
}
