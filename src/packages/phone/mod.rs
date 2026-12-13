//! Package `phone` (PLAN-v5 §7): monitoring from the Forge Android app (`mobile/android`, `dev.forge.phone`). The
//! engine runs its own listener for the app ([`server`]), bound to this computer's home-network or Tailscale address
//! only while the package is installed. The app shows every project's health, posts alerts, and answers approvals
//! (Allow / Deny), over a Server-Sent Events link its foreground service holds open.
//!
//! - [`devices`]: pairing by QR code (one-time code), a key per phone, revoke, the PIN a `here_only` Allow needs.
//! - [`alerts`]: incidents (one alert each), carried to the app in the health payload.
//! - [`data`]: the health payload.
//!
//! Window routes (the person's): `GET /api/phone`, `POST /api/phone/pair`, `DELETE /api/phone/devices/:id`,
//! `POST /api/phone/test`. MCP: `phone_status`, `phone_test_alert`.

pub mod alerts;
pub mod data;
pub mod devices;
pub mod server;
#[cfg(test)]
mod tests;

use super::{Check, Field, Kind, Migration, Package, Routed, UiHooks, config};
use crate::engine::Engine;
use crate::mcp::{s, tool};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::time::Duration;
use tiny_http::Method;

pub struct Phone;

/// The package's settings (its global config, defaults where unset).
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub network: String,
    pub port: u16,
    pub alerts: Vec<String>,
    pub disk_low_percent: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { network: "lan".into(), port: 7791, alerts: alerts::KINDS.iter().map(|s| s.to_string()).collect(), disk_low_percent: 10 }
    }
}

impl Settings {
    pub fn from_front(f: &Map<String, Value>) -> Settings {
        let d = Settings::default();
        let text = |k: &str, d: &str| f.get(k).and_then(|v| v.as_str()).map(String::from).unwrap_or_else(|| d.to_string());
        Settings {
            network: text("network", &d.network),
            port: f.get("port").and_then(|v| v.as_u64()).and_then(|p| u16::try_from(p).ok()).filter(|p| *p >= 1024).unwrap_or(d.port),
            alerts: f.get("alerts").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or(d.alerts),
            disk_low_percent: f.get("disk_low_percent").and_then(|v| v.as_i64()).unwrap_or(d.disk_low_percent),
        }
    }
}

pub fn settings(e: &Engine) -> Settings {
    config::read(&config::global_path(e, "phone")).ok().flatten().map(|d| Settings::from_front(&d.front)).unwrap_or_default()
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS phone_devices (
  id TEXT PRIMARY KEY, name TEXT NOT NULL, key_hash TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, last_seen INTEGER,
  revoked_at INTEGER, push TEXT, cred_id TEXT, cred_key TEXT, sign_count INTEGER NOT NULL DEFAULT 0, pin TEXT);
CREATE TABLE IF NOT EXISTS phone_pairings (token_hash TEXT PRIMARY KEY, created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, used_at INTEGER);
CREATE TABLE IF NOT EXISTS phone_incidents (
  id INTEGER PRIMARY KEY AUTOINCREMENT, key TEXT NOT NULL, kind TEXT NOT NULL, project_id TEXT, title TEXT NOT NULL, body TEXT NOT NULL,
  opened_at INTEGER NOT NULL, closed_at INTEGER, alerted_at INTEGER);
CREATE INDEX IF NOT EXISTS phone_incidents_open ON phone_incidents(key, closed_at);
CREATE TABLE IF NOT EXISTS phone_digests (day TEXT PRIMARY KEY, sent_at INTEGER NOT NULL, body TEXT NOT NULL);
";

/// Keys of older versions of this package's config (the PWA's HTTPS, push quiet hours, the daily digest): ignored
/// when read, dropped on the next write (`config::retired`).
pub const RETIRED: &[&str] = &["https", "quiet_hours", "digest_time"];

/// The window's view: the listener, the Android app download, the paired phones (and which hold the alert link
/// open now), open incidents, the settings.
pub fn view(e: &Engine) -> Value {
    let s = settings(e);
    let (url, problem) = match server::status(e) {
        Ok(a) => (Some(format!("http://{a}")), None),
        Err(x) => (None, Some(x)),
    };
    let watching = server::watching(e);
    let apk = match (&url, server::apk_file()) {
        (Some(u), Some(_)) => Some(format!("{u}/forge.apk")),
        _ => None,
    };
    json!({
        "listening": url.is_some(), "url": url, "problem": problem, "network": s.network, "port": s.port,
        "apk": {"name": server::apk_name(), "url": apk},
        "devices": devices::list(e).iter().map(|d| {
            let mut v = d.view();
            v["watching"] = json!(watching.contains(&d.id));
            v
        }).collect::<Vec<_>>(),
        "incidents": alerts::list(e, false, 20).iter().map(|i| i.view(e)).collect::<Vec<_>>(),
        "alerts": s.alerts, "kinds": alerts::KINDS, "diskLowPercent": s.disk_low_percent,
        "lastTest": e.store.setting("phone.lastTest"),
    })
}

/// A new pairing code and the URL the QR code carries, as the Android app reads it: `http://<address>:<port>/#pair=<code>`
/// (the code in the fragment: never sent in a request line).
pub fn pair(e: &Engine) -> Result<Value, String> {
    let addr = server::status(e)?;
    let (token, expires) = devices::pair_start(e)?;
    Ok(json!({"url": format!("http://{addr}/#pair={token}"), "expiresAt": expires}))
}

/// A test alert: a `test` incident in the health payload, so every phone whose app holds the alert link open
/// notifies at once. `delivered`: those phones (setup's "done" reads it).
pub fn test_alert(e: &Engine) -> Value {
    alerts::open_test(e);
    let watching = server::watching(e);
    let names: Vec<String> = devices::list(e).into_iter().filter(|d| watching.contains(&d.id)).map(|d| d.name).collect();
    let paired = devices::list(e).len();
    let why = match (paired, names.len()) {
        (0, _) => Some("No phone is paired: Settings > Phone > Pair a phone."),
        (_, 0) => Some("No paired phone has the Forge app connected right now: open the app (Tailscale on), allow notifications, then try again."),
        _ => None,
    };
    let r = json!({"delivered": names.len(), "phones": names, "paired": paired, "problem": why, "at": crate::store::now()});
    let _ = e.store.set_setting("phone.lastTest", &r);
    r
}

impl Package for Phone {
    fn name(&self) -> &'static str {
        "phone"
    }
    fn title(&self) -> &'static str {
        "Phone"
    }
    fn summary(&self) -> &'static str {
        "Monitoring from the Forge Android app: health, approvals and alerts over Tailscale."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "network", kind: Kind::OneOf(&["lan", "tailscale", "off"]), default: "lan", about: "where the phone reaches Forge: the home network, Tailscale, or nowhere" },
            Field { key: "port", kind: Kind::Int, default: "7791", about: "the phone listener's port" },
            Field { key: "alerts", kind: Kind::List, default: "[crash, crash-loop, health, deploy-failed, disk-low, secret-found]", about: "what the phone alerts on" },
            Field { key: "disk_low_percent", kind: Kind::Int, default: "10", about: "alert when Forge's drive has less free space than this" },
        ]
    }
    fn needs_setup(&self) -> bool {
        true
    }
    fn setup_brief(&self) -> &'static str {
        "- [ ] Ask the person to install the Forge Android app on their phone: Forge > Settings > Phone shows where to get it (forge-<version>-android.apk). The phone and this computer must both be on Tailscale (or the same home network with network: lan).\n\
         - [ ] Ask them to pair it: Settings > Phone > Pair a phone shows a QR code; they scan it in the app (never put the code in chat).\n\
         - [ ] Have them allow notifications when the app asks (it keeps a quiet \"Watching\" notification while connected).\n\
         - [ ] Call phone_test_alert: delivered must be at least 1 (the phone shows \"Forge: test alert\"). If it is 0, read its problem to them.\n\
         - [ ] Finish with package_config_set {done: true}: done means a paired phone got the test alert."
    }
    fn migrations(&self) -> &'static [Migration] {
        &[Migration { id: "1", sql: SCHEMA }]
    }
    fn tables(&self) -> &'static [&'static str] {
        &["phone_devices", "phone_pairings", "phone_incidents", "phone_digests"]
    }
    fn tool_names(&self) -> &'static [&'static str] {
        &["phone_status", "phone_test_alert"]
    }
    fn tools(&self) -> Vec<Value> {
        let _ = s;
        vec![
            tool("phone_status", "The phone package: whether its listener runs (and why not), where the Android app comes from, paired phones (names, whether the app is connected now, whether it has a PIN), open incidents and the alert settings. Never keys.", json!({}), &[]),
            tool("phone_test_alert", "Send a test alert to every paired phone whose Forge app is connected. Returns how many got it (`delivered`) and why none did.", json!({}), &[]),
        ]
    }
    fn call(&self, e: &Engine, name: &str, _a: &Value) -> Option<Result<Value, String>> {
        Some(match name {
            "phone_status" => Ok(view(e)),
            "phone_test_alert" => Ok(test_alert(e)),
            _ => return None,
        })
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "phone", ..])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, _b: &Value) -> Routed {
        use Method::*;
        Some(match (m, seg) {
            (Get, ["api", "phone"]) => Ok(view(e)),
            (Post, ["api", "phone", "pair"]) => pair(e).map_err(|x| (409, x)),
            (Delete, ["api", "phone", "devices", id]) => devices::revoke(e, id).map(|_| json!({"ok": true})).map_err(|x| (404, x)),
            (Post, ["api", "phone", "test"]) => Ok(test_alert(e)),
            _ => return None,
        })
    }
    fn background(&self, e: &Engine) {
        let (e, job) = (e.clone(), super::job(e, "phone"));
        std::thread::Builder::new()
            .name("phone".into())
            .spawn(move || {
                let mut last_tick = std::time::Instant::now() - Duration::from_secs(60);
                loop {
                    // Uninstalled: one last round with no settings closes the listener, then the job ends.
                    let on = job.alive() && super::installed(&e, "phone");
                    let s = on.then(|| settings(&e));
                    server::reconcile(&e, s.as_ref());
                    if let Some(s) = &s
                        && last_tick.elapsed() >= Duration::from_secs(10)
                    {
                        last_tick = std::time::Instant::now();
                        alerts::tick(&e, s);
                    }
                    if !on && !job.alive() {
                        return;
                    }
                    std::thread::sleep(Duration::from_secs(5));
                }
            })
            .ok();
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[], project_tab: None, settings: Some("Phone") }
    }
    fn phone_widgets(&self) -> &'static [&'static str] {
        &["status", "alerts", "approvals"]
    }
    fn checks(&self, e: &Engine, c: &Map<String, Value>) -> Vec<Check> {
        let s = Settings::from_front(c);
        let mut v = vec![];
        let unknown: Vec<&String> = s.alerts.iter().filter(|k| !alerts::KINDS.contains(&k.as_str())).collect();
        v.push(if unknown.is_empty() { Check::ok("alerts") } else { Check::fail("alerts", format!("unknown alert kinds: {unknown:?}; known: {}", alerts::KINDS.join(", "))) });
        let phones = devices::list(e);
        v.push(if phones.is_empty() { Check::fail("paired phone", "No phone is paired yet: Settings > Phone > Pair a phone.") } else { Check::ok("paired phone") });
        v
    }
    #[cfg(feature = "ui")]
    fn settings_ui(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::phone::settings(app, ui);
    }
}
