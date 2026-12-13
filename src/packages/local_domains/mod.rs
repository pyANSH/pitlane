//! Package `local-domains` (PLAN-v5 §11 "No config, no URLs"): every service with a port gets a name,
//! `<service>.<project>.localhost` (the suffix and single names are configurable), served by a built-in proxy
//! (`proxy`) on 127.0.0.1, port 80 when this computer lets Forge listen there, else [`FALLBACK_PORT`]. The window, MCP
//! `list_projects` and every "Open" button show the name instead of `localhost:<port>` while the proxy listens
//! (`url_for`, used by `Engine::service_view`).
//!
//! HTTPS (`https: true`, the default): a local certificate authority made here ([`ca`], `rcgen`), a certificate per
//! name made on first use, and a second listener with rustls ([`tls`]) on 443, else [`FALLBACK_HTTPS_PORT`]. Trusting
//! the CA is the person's: Settings > Local domains shows the file and the command per OS, and a Trust button runs the
//! per-user command on Windows / macOS (WSL: Windows' store, where the browser is) only when clicked. Addresses turn
//! `https://` once the person says the CA is trusted (the button, or "I trusted it"); until then both listeners
//! serve every name and addresses stay `http://`.
//!
//!   GET  /api/local-domains          {listening, httpsListening, suffix, https, secure, trusted, ca, names: [...]}
//!   POST /api/local-domains/trust    runs the per-user trust command (the person at this computer only)
//!   POST /api/local-domains/trusted  {trusted}: the person says the CA is (or is no longer) trusted

pub mod ca;
pub mod proxy;
pub mod tls;

use super::{Check, Field, Kind, Package, Routed, UiHooks, config};
use crate::engine::Engine;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tiny_http::Method;

pub struct LocalDomains;

pub const NAME: &str = "local-domains";
/// Where the proxy listens when port 80 is not allowed (Linux without the capability, a port 80 in use).
pub const FALLBACK_PORT: u16 = 18080;
/// Where the HTTPS listener goes when port 443 is not allowed.
pub const FALLBACK_HTTPS_PORT: u16 = 18443;
/// The store setting that says the person trusted the local CA (addresses turn `https://`).
pub const TRUSTED: &str = "local-domains.trusted";

impl Package for LocalDomains {
    fn name(&self) -> &'static str {
        NAME
    }
    fn title(&self) -> &'static str {
        "Local domains"
    }
    fn summary(&self) -> &'static str {
        "Names like api.myapp.localhost instead of ports, over HTTP and HTTPS (a local certificate authority)."
    }
    fn doc(&self) -> &'static str {
        include_str!("PACKAGE.md")
    }
    fn config(&self) -> &'static [Field] {
        &[
            Field { key: "suffix", kind: Kind::Text, default: "localhost", about: "the name every project's names end with (browsers send *.localhost to this computer by themselves)" },
            Field { key: "port", kind: Kind::Int, default: "80", about: "where the proxy listens (80: names without a port); when it can't, 18080" },
            Field { key: "https", kind: Kind::Bool, default: "true", about: "HTTPS too, with certificates from a local certificate authority Forge makes (trusting it is your step: Settings > Local domains)" },
            Field { key: "https_port", kind: Kind::Int, default: "443", about: "where the HTTPS listener listens (443: names without a port); when it can't, 18443" },
            Field { key: "names", kind: Kind::Map, default: "{}", about: "`project/service` -> name (a project's own file: `service` -> name), when <service>.<project>.<suffix> is not wanted" },
        ]
    }
    fn claims_route(&self, _m: &Method, seg: &[&str]) -> bool {
        matches!(seg, ["api", "local-domains"] | ["api", "local-domains", "trust" | "trusted"])
    }
    fn route(&self, e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, b: &Value) -> Routed {
        match (m, seg) {
            (Method::Get, ["api", "local-domains"]) => Some(Ok(view(e))),
            (Method::Post, ["api", "local-domains", "trust"]) => Some(trust(e)),
            (Method::Post, ["api", "local-domains", "trusted"]) => Some(mark_trusted(e, b["trusted"].as_bool().unwrap_or(true))),
            _ => None,
        }
    }
    fn background(&self, e: &Engine) {
        let (e, job) = (e.clone(), super::job(e, NAME));
        std::thread::spawn(move || keep_table(&e, &job));
    }
    fn ui(&self) -> UiHooks {
        UiHooks { pages: &[], project_tab: None, settings: Some("Local domains") }
    }
    fn checks(&self, e: &Engine, config: &Map<String, Value>) -> Vec<Check> {
        let mut v = vec![];
        let https = config.get("https").and_then(|x| x.as_bool()).unwrap_or(true);
        if https {
            v.push(match ca::shared(e) {
                Ok(_) => Check::ok("local certificate authority"),
                Err(x) => Check::fail("local certificate authority", x),
            });
        }
        let suffix = config.get("suffix").and_then(|x| x.as_str()).unwrap_or("localhost");
        if !valid_suffix(suffix) {
            v.push(Check::fail("suffix", format!("`{suffix}` is not a name ending (letters, digits, dashes and dots)")));
        } else if suffix != "localhost" && !suffix.ends_with(".localhost") {
            v.push(Check::fail("suffix", format!("browsers only send names ending in .localhost to this computer on their own; `{suffix}` needs a DNS or hosts entry")));
        }
        // Background jobs only run in a real engine: the proxy is judged there.
        if super::ENGINES.lock().unwrap().contains(&e.data) {
            v.push(match listening() {
                Some(p) => Check::ok(&format!("proxy listens on port {p}")),
                None => Check::fail("proxy", format!("the proxy couldn't listen on port {} or {FALLBACK_PORT}", config.get("port").and_then(|x| x.as_i64()).unwrap_or(80))),
            });
            if https {
                let g = state();
                v.push(match (g.tls_listening, &g.tls_problem) {
                    (Some(p), _) => Check::ok(&format!("HTTPS listens on port {p}")),
                    (None, Some(x)) => Check::fail("https", x.clone()),
                    (None, None) => Check::fail("https", "the HTTPS listener hasn't started yet"),
                });
            }
        }
        v
    }
    #[cfg(feature = "ui")]
    fn settings_ui(&self, app: &mut crate::ui::App, ui: &mut eframe::egui::Ui) {
        crate::ui::local_domains::settings(app, ui);
    }
}

// names ------------------------------------------------------------------------------------------------------------------

/// One name: `web.shop.localhost` -> port 3000 (service `web` of project `shop`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub host: String,
    pub project: String,
    pub service: String,
    pub port: u16,
}

/// A label for a name: lower case letters, digits and dashes (`Shop App_2` -> `shop-app-2`).
pub fn label(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let t = out.trim_matches('-');
    let t: String = t.chars().take(63).collect();
    if t.is_empty() { "app".into() } else { t.trim_end_matches('-').to_string() }
}

pub fn valid_suffix(s: &str) -> bool {
    !s.is_empty() && s.len() <= 200 && s.split('.').all(|p| !p.is_empty() && p.len() <= 63 && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') && !p.starts_with('-'))
}

/// A configured name: a full name is kept, a single label gets the suffix.
fn named(n: &str, suffix: &str) -> Option<String> {
    let n = n.trim().trim_end_matches('.').to_ascii_lowercase();
    if n.is_empty() || !valid_suffix(&n) {
        return None;
    }
    Some(if n.contains('.') { n } else { format!("{n}.{suffix}") })
}

/// Every service with a port: its name. A configured name wins; two services wanting one name: the first keeps it,
/// the other gets `<service>-<n>`.
pub fn routes(services: &[(String, String, u16)], suffix: &str, global: &Map<String, Value>, per_project: &HashMap<String, Map<String, Value>>) -> Vec<Route> {
    let mut out: Vec<Route> = vec![];
    for (project, service, port) in services {
        let own = per_project.get(project).and_then(|m| m.get(service)).and_then(|v| v.as_str());
        let glob = global.get(&format!("{project}/{service}")).and_then(|v| v.as_str());
        let mut host = own.or(glob).and_then(|n| named(n, suffix)).unwrap_or_else(|| format!("{}.{}.{suffix}", label(service), label(project)));
        let mut k = 2;
        while out.iter().any(|r| r.host == host) {
            host = format!("{}-{k}.{}.{suffix}", label(service), label(project));
            k += 1;
        }
        out.push(Route { host, project: project.clone(), service: service.clone(), port: *port });
    }
    out
}

struct Table {
    routes: Vec<Route>,
    /// Addresses are `https://` (HTTPS on and the CA trusted).
    secure: bool,
}

struct State {
    /// The port the proxy listens on (once per process).
    listening: Option<u16>,
    /// The port the HTTPS listener listens on, and why it doesn't.
    tls_listening: Option<u16>,
    tls_problem: Option<String>,
    /// Each engine's names, by its data folder (one engine in real life; tests make many).
    tables: BTreeMap<PathBuf, Table>,
    /// The engine the proxy asks again when a name is missing.
    engine: Option<Engine>,
}

static STATE: Mutex<State> = Mutex::new(State { listening: None, tls_listening: None, tls_problem: None, tables: BTreeMap::new(), engine: None });
/// The HTTPS listener answers only while `https` is on (it stays bound once started).
static HTTPS_ON: AtomicBool = AtomicBool::new(false);

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn listening() -> Option<u16> {
    state().listening
}

/// The package's global settings, defaults where unset.
struct Settings {
    suffix: String,
    port: u16,
    https: bool,
    https_port: u16,
    names: Map<String, Value>,
}

fn settings_of(e: &Engine) -> Settings {
    let g = config::read(&config::global_path(e, NAME)).ok().flatten().map(|d| d.front).unwrap_or_default();
    let port_of = |k: &str, d: u16| g.get(k).and_then(|v| v.as_u64()).filter(|p| *p > 0 && *p < 65536).unwrap_or(d as u64) as u16;
    Settings {
        suffix: g.get("suffix").and_then(|v| v.as_str()).filter(|s| valid_suffix(s)).unwrap_or("localhost").to_ascii_lowercase(),
        port: port_of("port", 80),
        https: g.get("https").and_then(|v| v.as_bool()).unwrap_or(true),
        https_port: port_of("https_port", 443),
        names: g.get("names").and_then(|v| v.as_object()).cloned().unwrap_or_default(),
    }
}

/// Whether the person said the local CA is trusted.
pub fn trusted(e: &Engine) -> bool {
    e.store.setting(TRUSTED).is_some_and(|v| v["trusted"] == true)
}

/// A name's address: `scheme://host` with `:port` unless it is the scheme's own.
fn address(secure: bool, host: &str, port: u16) -> String {
    match (secure, port) {
        (true, 443) => format!("https://{host}"),
        (true, p) => format!("https://{host}:{p}"),
        (false, 80) => format!("http://{host}"),
        (false, p) => format!("http://{host}:{p}"),
    }
}

/// The scheme and port addresses use now: HTTPS when this engine's table says so and its listener is up.
fn served(g: &State, secure: bool) -> Option<(bool, u16)> {
    match (secure, g.tls_listening, g.listening) {
        (true, Some(t), _) => Some((true, t)),
        (_, _, Some(p)) => Some((false, p)),
        _ => None,
    }
}

/// This engine's names now.
pub fn compute(e: &Engine) -> Vec<Route> {
    let Settings { suffix, names, .. } = settings_of(e);
    let mut services = vec![];
    let mut per_project = HashMap::new();
    for p in e.store.projects() {
        if let Ok(Some(d)) = config::read(&config::project_path(Path::new(&p.path), NAME))
            && let Some(m) = d.front.get("names").and_then(|v| v.as_object())
        {
            per_project.insert(p.id.clone(), m.clone());
        }
        for s in e.store.services(Some(&p.id)) {
            if let Some(port) = e.effective_port(&s) {
                services.push((p.id.clone(), s.name.clone(), port));
            }
        }
    }
    routes(&services, &suffix, &names, &per_project)
}

pub fn refresh(e: &Engine) {
    let routes = compute(e);
    let secure = settings_of(e).https && trusted(e);
    state().tables.insert(e.data.clone(), Table { routes, secure });
}

/// The address a running service is shown and opened at: its name while the proxy listens and the package is
/// installed (this engine has a table), else `http://localhost:<port>`.
pub fn url_for(e: &Engine, project: &str, service: &str, port: u16) -> String {
    let g = state();
    if let Some(t) = g.tables.get(&e.data)
        && let Some((secure, lp)) = served(&g, t.secure)
        && let Some(r) = t.routes.iter().find(|r| r.project == project && r.service == service)
    {
        return address(secure, &r.host, lp);
    }
    format!("http://localhost:{port}")
}

fn find(host: &str) -> Option<Route> {
    let look = |g: &State| g.tables.values().flat_map(|t| t.routes.iter()).find(|r| r.host == host).cloned();
    if let Some(r) = look(&state()) {
        return Some(r);
    }
    // A service added or moved since the last refresh.
    let e = state().engine.clone()?;
    refresh(&e);
    look(&state())
}

fn known() -> Vec<String> {
    let mut v: Vec<String> = state().tables.values().flat_map(|t| t.routes.iter().map(|r| r.host.clone())).collect();
    v.sort();
    v
}

/// Starts the proxy once per process.
fn ensure_proxy(e: &Engine) {
    let mut g = state();
    if g.listening.is_some() {
        return;
    }
    let port = settings_of(e).port;
    let Some((got, listeners)) = proxy::listen(port, FALLBACK_PORT) else { return };
    crate::ext::network::proxy::own_port(got);
    g.listening = Some(got);
    g.engine = Some(e.clone());
    drop(g);
    for l in listeners {
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                std::thread::spawn(move || proxy::handle(c, "http", &find, &known));
            }
        });
    }
}

/// Starts the HTTPS listener once per process (the CA made on first use), when `https` is on. A failure is kept
/// (the check shows it) and not tried again until the next start of Forge.
fn ensure_tls(e: &Engine) {
    let st = settings_of(e);
    HTTPS_ON.store(st.https, Ordering::SeqCst);
    {
        let g = state();
        if !st.https || g.tls_listening.is_some() || g.tls_problem.is_some() {
            return;
        }
    }
    let ca = match ca::shared(e) {
        Ok(c) => c,
        Err(x) => {
            state().tls_problem = Some(x);
            return;
        }
    };
    // Certificates only for the local names: anything under .localhost, and a name in the table (a custom suffix).
    let resolver = std::sync::Arc::new(tls::PerName::new(ca, Box::new(|n: &str| n.ends_with(".localhost") || find(n).is_some())));
    let cfg = match tls::server_config(resolver) {
        Ok(c) => c,
        Err(x) => {
            state().tls_problem = Some(x);
            return;
        }
    };
    let Some((got, listeners)) = proxy::listen(st.https_port, FALLBACK_HTTPS_PORT) else {
        state().tls_problem = Some(format!("the HTTPS listener couldn't listen on port {} or {FALLBACK_HTTPS_PORT}", st.https_port));
        return;
    };
    crate::ext::network::proxy::own_port(got);
    state().tls_listening = Some(got);
    for l in listeners {
        let cfg = cfg.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                if !HTTPS_ON.load(Ordering::SeqCst) {
                    continue;
                }
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    if let Ok(s) = tls::TlsStream::new(c, cfg) {
                        proxy::handle(s, "https", &find, &known);
                    }
                });
            }
        });
    }
}

/// The Trust button: runs the per-user trust command (Windows' certutil -user, macOS's login keychain; WSL: Windows'
/// store). Only the person at this computer, only on their click.
fn trust(e: &Engine) -> Result<Value, (u16, String)> {
    crate::authority::require_person_here("trust Forge's local certificate authority").map_err(|x| (403, x))?;
    let c = ca::shared(e).map_err(|x| (409, x))?;
    let out = ca::run_trust(&c.path).map_err(|x| (409, x))?;
    mark_trusted(e, true)?;
    Ok(json!({"ok": true, "trusted": true, "output": out}))
}

/// The person says the CA is trusted (after running the commands by hand), or no longer.
fn mark_trusted(e: &Engine, on: bool) -> Result<Value, (u16, String)> {
    crate::authority::require_person("say Forge's local certificate authority is trusted").map_err(|x| (403, x))?;
    e.store.set_setting(TRUSTED, &json!({"trusted": on, "at": crate::store::now()})).map_err(|x| (500, x.to_string()))?;
    if state().tables.contains_key(&e.data) {
        refresh(e);
    }
    e.bump();
    Ok(json!({"ok": true, "trusted": on}))
}

/// Keeps this engine's names fresh (every 3 s) and the proxy listening; drops them when the package is uninstalled
/// (the proxy then answers 404 and every address is `localhost:<port>` again).
fn keep_table(e: &Engine, job: &super::Job) {
    ensure_proxy(e);
    loop {
        ensure_tls(e);
        if !job.alive() {
            state().tables.remove(&e.data);
            e.bump();
            return;
        }
        let before = state().tables.get(&e.data).map(|t| t.routes.clone());
        refresh(e);
        if state().tables.get(&e.data).map(|t| t.routes.clone()) != before {
            e.bump();
        }
        job.sleep(Duration::from_secs(3));
    }
}

/// The names for the window and agents.
pub fn view(e: &Engine) -> Value {
    let st = settings_of(e);
    let trusted = trusted(e);
    let (routes, lp, tp, problem, serve) = {
        let g = state();
        let routes = g.tables.get(&e.data).map(|t| t.routes.clone());
        (routes, g.listening, g.tls_listening, g.tls_problem.clone(), served(&g, st.https && trusted))
    };
    let routes = routes.unwrap_or_else(|| compute(e));
    let names: Vec<Value> = routes
        .iter()
        .map(|r| {
            json!({"project": r.project, "service": r.service, "host": r.host, "port": r.port,
                "url": serve.map(|(s, p)| address(s, &r.host, p)),
                "httpsUrl": tp.filter(|_| st.https).map(|p| address(true, &r.host, p))})
        })
        .collect();
    let ca = if st.https { ca_view(e) } else { Value::Null };
    json!({
        "listening": lp, "fallbackPort": FALLBACK_PORT, "suffix": st.suffix, "https": st.https,
        "httpsListening": tp.filter(|_| st.https), "httpsProblem": problem.filter(|_| st.https), "fallbackHttpsPort": FALLBACK_HTTPS_PORT,
        "secure": serve.is_some_and(|(s, _)| s), "trusted": trusted, "ca": ca, "names": names,
    })
}

/// The CA for the window: its file, fingerprint, how to trust it per OS, whether the Trust button can run here.
pub fn ca_view(e: &Engine) -> Value {
    match ca::shared(e) {
        Ok(c) => {
            let path = c.path.to_string_lossy().into_owned();
            let os = ca::this_os();
            let wp = if os == ca::Os::Wsl { ca::windows_path_cached(&path) } else { None };
            json!({
                "path": path, "windowsPath": wp, "fingerprint": c.fingerprint,
                "instructions": ca::instructions(&path, wp.as_deref()),
                "canTrust": os != ca::Os::Linux,
                "trustsIn": match os { ca::Os::Windows | ca::Os::Wsl => "Windows", ca::Os::Mac => "macOS", ca::Os::Linux => "Linux" },
            })
        }
        Err(x) => json!({"error": x}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_come_from_service_and_project_with_overrides() {
        let svcs = vec![("Shop App".to_string(), "web".to_string(), 3000), ("Shop App".to_string(), "API_v2".to_string(), 8000), ("blog".to_string(), "web".to_string(), 4000), ("blog".to_string(), "web".to_string(), 4001)];
        let mut global = Map::new();
        global.insert("blog/web".into(), json!("www"));
        let mut per = HashMap::new();
        let mut m = Map::new();
        m.insert("API_v2".into(), json!("api.shop.localhost"));
        per.insert("Shop App".to_string(), m);
        let r = routes(&svcs, "localhost", &global, &per);
        assert_eq!(r.iter().map(|x| x.host.as_str()).collect::<Vec<_>>(), ["web.shop-app.localhost", "api.shop.localhost", "www.localhost", "web-2.blog.localhost"]);
        assert_eq!(label("--Shop  App_2--"), "shop-app-2");
        assert_eq!(label("!!!"), "app");
        assert!(valid_suffix("dev.localhost") && !valid_suffix("a..b") && !valid_suffix("-x") && !valid_suffix(""));
        assert_eq!(named("bad name!", "localhost"), None);
    }

    #[test]
    fn urls_are_ports_until_the_proxy_has_a_table() {
        let tmp = std::env::temp_dir().join(format!("forge-ld-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        assert_eq!(url_for(&e, "shop", "web", 3000), "http://localhost:3000");
        super::super::install(&e, NAME, None).unwrap();
        let repo = tmp.join("shop");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("package.json"), r#"{"scripts":{"dev":"vite --port 5173"}}"#).unwrap();
        let p = e.add_project(&repo.to_string_lossy()).unwrap();
        let v = view(&e);
        assert_eq!(v["listening"], Value::Null);
        assert!(v["names"].as_array().unwrap().iter().any(|n| n["host"] == format!("{}.{}.localhost", label(&e.store.services(Some(&p.id))[0].name), label(&p.id)).as_str()), "{v}");
        // Without a listening proxy (tests never bind it), still a port.
        refresh(&e);
        let s = &e.store.services(Some(&p.id))[0];
        assert!(url_for(&e, &p.id, &s.name, 5173).starts_with("http://localhost:") || listening().is_some());
        state().tables.remove(&e.data);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn https_has_a_ca_and_trusting_it_is_the_persons() {
        use crate::authority::{Caller, with_caller};
        assert_eq!(address(true, "web.shop.localhost", 443), "https://web.shop.localhost");
        assert_eq!(address(true, "web.shop.localhost", 18443), "https://web.shop.localhost:18443");
        assert_eq!(address(false, "web.shop.localhost", 80), "http://web.shop.localhost");
        let tmp = std::env::temp_dir().join(format!("forge-ld-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        super::super::install(&e, NAME, None).unwrap();
        let v = view(&e);
        assert_eq!(v["https"], true, "on by default: {v}");
        assert_eq!(v["trusted"], false);
        assert_eq!(v["secure"], false);
        let path = v["ca"]["path"].as_str().unwrap();
        assert!(std::path::Path::new(path).exists() && path.ends_with(ca::CERT_FILE), "{v}");
        assert_eq!(v["ca"]["instructions"].as_array().unwrap().len(), 3);
        assert!(LocalDomains.checks(&e, &Map::new()).iter().any(|c| c.name == "local certificate authority" && c.ok));
        // Agents can't run the trust command or say it is trusted.
        let r = with_caller(Caller::agent(), || LocalDomains.route(&e, &Method::Post, &["api", "local-domains", "trust"], &BTreeMap::new(), &json!({})));
        assert_eq!(r.unwrap().unwrap_err().0, 403);
        let r = with_caller(Caller::agent(), || LocalDomains.route(&e, &Method::Post, &["api", "local-domains", "trusted"], &BTreeMap::new(), &json!({"trusted": true})));
        assert_eq!(r.unwrap().unwrap_err().0, 403);
        assert!(crate::authority::closed_while_observing(&Method::Post, &["api", "local-domains", "trust"], &BTreeMap::new()));
        assert!(!trusted(&e));
        // The person says it is trusted: the table turns secure (addresses go https once the listener is up).
        let r = with_caller(Caller::Window, || LocalDomains.route(&e, &Method::Post, &["api", "local-domains", "trusted"], &BTreeMap::new(), &json!({"trusted": true})));
        assert_eq!(r.unwrap().unwrap()["trusted"], true);
        assert!(trusted(&e));
        refresh(&e);
        assert!(state().tables.get(&e.data).unwrap().secure);
        state().tables.remove(&e.data);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
