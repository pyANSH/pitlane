//! Forge's window: a native app. It talks to the engine as the person (signed, see windowid.rs) and has four pages:
//! Projects, Databases, Sharing and Settings. Nothing here decides anything the engine doesn't: every page is what the
//! engine says, and every button is one call to it.

pub(crate) mod agents;
pub(crate) mod checkpoints;
pub(crate) mod cleanup;
pub(crate) mod clock;
mod gate;
pub(crate) mod git;
mod find;
mod group;
pub(crate) mod insights;
pub(crate) mod layout;
pub(crate) mod local_domains;
pub(crate) mod logq;
pub(crate) mod packages;
pub(crate) mod pages;
pub(crate) mod phone;
pub(crate) mod pipelines;
pub(crate) mod project;
mod registry;
mod projects;
mod savedialog;
pub(crate) mod security;
pub(crate) mod team;
mod text;
pub mod theme;
pub(crate) mod tour;
mod vaultbackup;
pub(crate) mod worktrees;

use crate::client::{Client, Trust};
use eframe::egui::{self, pos2, vec2};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// what the engine says --------------------------------------------------------------------------------------------------

#[derive(Clone, Default, Debug)]
pub struct Svc {
    pub name: String,
    pub command: String,
    pub port: Option<u16>,
    pub url: Option<String>,
    pub state: String,
    /// healthy | degraded | down | starting | stopped (the engine's health checks).
    pub health: String,
}

#[derive(Clone, Default, Debug)]
pub struct Proj {
    pub id: String,
    pub name: String,
    pub path: String,
    pub stack: String,
    pub run_env: String,
    pub running: bool,
    pub safety: String,
    /// When it last ran or was worked on (ms), 0 when never.
    pub last: i64,
    pub needs: Vec<String>,
    /// (slug, name)
    pub envs: Vec<(String, String)>,
    pub services: Vec<Svc>,
    /// The worst health of its services (healthy | degraded | down | starting | stopped).
    pub health: String,
}

impl Svc {
    /// Its state with its health folded in: a running app that fails its check is `degraded` or `down`.
    pub fn shown(&self) -> &str {
        match (self.state.as_str(), self.health.as_str()) {
            ("running", "down" | "degraded") => self.health.as_str(),
            (s, _) => s,
        }
    }
}

impl Proj {
    /// crashed, down (running but not answering, or crashing over and over), starting, stopping, degraded (its
    /// health check fails now and then), running or stopped: the worst of its services. The one state every screen shows.
    pub fn state(&self) -> &'static str {
        let any = |s: &str| self.services.iter().any(|x| x.state == s);
        if any("crashed") {
            "crashed"
        } else if self.health == "down" || self.services.iter().any(|x| x.health == "down") {
            "down"
        } else if any("starting") {
            "starting"
        } else if any("stopping") {
            "stopping"
        } else if self.health == "degraded" {
            "degraded"
        } else if self.running || any("running") {
            "running"
        } else {
            "stopped"
        }
    }

    pub fn url(&self) -> Option<String> {
        self.services.iter().find_map(|s| s.url.clone().filter(|_| s.state == "running"))
    }

    pub fn env_name(&self, slug: &str) -> String {
        self.envs.iter().find(|e| e.0 == slug).map(|e| e.1.clone()).unwrap_or_else(|| slug.to_string())
    }
}

/// Something an agent asked for that only the person can allow.
#[derive(Clone, Default, Debug)]
pub struct Ask {
    pub id: String,
    pub title: String,
    pub lines: Vec<String>,
    pub action: String,
    pub digest: String,
}

/// A key an agent needs and can't see: the person types it in.
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Want {
    pub project: String,
    pub name: String,
    pub why: String,
}

/// A group of projects (storefront and its sub-projects): its parent (when it has one) and its members, parent first.
#[derive(Clone, Default, Debug)]
pub struct Grp {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    /// Every project of the family, the parent first.
    pub members: Vec<String>,
    /// Where the family runs: a slug, `mixed`, or empty.
    pub place: String,
}

#[derive(Clone, Default, Debug)]
pub struct St {
    pub version: u64,
    pub projects: Vec<Proj>,
    pub groups: Vec<Grp>,
    pub asks: Vec<Ask>,
    pub wants: Vec<Want>,
    pub update: Value,
    /// The engine computer's zone (`clock` of the state).
    pub clock: Option<crate::tz::Zone>,
}

fn text_of(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or("").to_string()
}

impl St {
    pub fn parse(v: &Value) -> St {
        let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
        let projects = list("projects")
            .iter()
            .map(|p| Proj {
                id: text_of(p, "id"),
                name: text_of(p, "name"),
                path: text_of(p, "path"),
                stack: text_of(p, "stack"),
                run_env: text_of(p, "run_env"),
                running: p["running"] == true,
                safety: text_of(p, "safety"),
                last: p["last_run"].as_i64().unwrap_or(0).max(p["last_touched"].as_i64().unwrap_or(0)),
                needs: p["needs"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
                envs: p["envs"].as_array().map(|a| a.iter().map(|e| (text_of(e, "slug"), text_of(e, "name"))).collect()).unwrap_or_default(),
                services: p["services"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|s| Svc {
                                name: text_of(s, "name"),
                                command: text_of(s, "command"),
                                port: s["port"].as_u64().filter(|p| *p > 0 && *p < 65536).map(|p| p as u16),
                                url: s["url"].as_str().filter(|u| !u.is_empty()).map(String::from),
                                state: text_of(s, "state"),
                                health: text_of(s, "health"),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                health: text_of(p, "health"),
            })
            .collect();
        let asks = list("approvals")
            .iter()
            .map(|a| Ask {
                id: text_of(a, "id"),
                title: text_of(a, "title"),
                lines: a["lines"].as_array().map(|l| l.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
                action: text_of(a, "action"),
                digest: text_of(a, "digest"),
            })
            .collect();
        let wants = list("pendingSecrets").iter().map(|w| Want { project: text_of(w, "projectId"), name: text_of(w, "name"), why: text_of(w, "why") }).collect();
        let strs = |x: &Value| x.as_array().map(|a| a.iter().filter_map(|i| i.as_str().map(String::from)).collect()).unwrap_or_default();
        let groups = list("groups")
            .iter()
            .map(|g| Grp { id: text_of(g, "id"), name: text_of(g, "name"), parent: g["parent"].as_str().map(String::from), members: strs(&g["members"]), place: text_of(g, "place") })
            .filter(|g| !g.id.is_empty())
            .collect();
        let clock = v["clock"]["offset"].as_i64().map(|offset| crate::tz::Zone { offset, name: text_of(&v["clock"], "zone") });
        St { version: v["version"].as_u64().unwrap_or(0), projects, groups, asks, wants, update: v["update"].clone(), clock }
    }

    pub fn project(&self, id: &str) -> Option<&Proj> {
        self.projects.iter().find(|p| p.id == id)
    }

    pub fn group(&self, id: &str) -> Option<&Grp> {
        self.groups.iter().find(|g| g.id == id)
    }

    /// The group a project belongs to: as a member, or as the group's parent.
    pub fn group_of(&self, pid: &str) -> Option<&Grp> {
        self.groups.iter().find(|g| g.members.iter().any(|m| m == pid))
    }

    /// The projects of a group that Forge knows, parent first.
    pub fn members(&self, g: &Grp) -> Vec<&Proj> {
        g.members.iter().filter_map(|m| self.project(m)).collect()
    }

    /// The keys agents wait for, per project: (project id, how many).
    pub fn wants_by_project(&self) -> Vec<(String, usize)> {
        let mut out: Vec<(String, usize)> = vec![];
        for w in &self.wants {
            match out.iter_mut().find(|x| x.0 == w.project) {
                Some(x) => x.1 += 1,
                None => out.push((w.project.clone(), 1)),
            }
        }
        out
    }
}

#[derive(Clone, Debug, Default)]
pub struct LogLine {
    /// When it was printed (ms since epoch; 0 unknown).
    pub ts: u64,
    /// The project's id (a group's combined logs tag each line with it).
    pub project: String,
    pub service: String,
    pub level: String,
    pub text: String,
}

impl LogLine {
    pub fn from_json(l: &Value) -> LogLine {
        LogLine { ts: l["ts"].as_u64().unwrap_or(0), project: text_of(l, "project"), service: text_of(l, "service"), level: text_of(l, "level"), text: text_of(l, "text") }
    }
}

/// What the window and its background threads share.
#[derive(Default)]
pub struct Shared {
    pub st: Arc<St>,
    /// The engine answers.
    pub online: bool,
    /// The window is starting the engine now.
    pub starting: bool,
    /// The person stopped the engine from Settings: nothing starts it until they say so.
    pub hold: bool,
    pub start_error: Option<String>,
    pub trust: Trust,
    /// Answers of the engine by key (see [`App::fetch`]).
    pub data: HashMap<String, Value>,
    asked: HashMap<String, Instant>,
    /// (text, good news, since)
    pub toasts: Vec<(String, bool, Instant)>,
    /// Buttons whose call hasn't come back.
    pub busy: HashSet<String>,
    /// The logs on screen: which project (or `group:<id>`, every project of the group) and service, and what came
    /// so far.
    pub log_of: Option<(String, Option<String>)>,
    pub logs: Vec<LogLine>,
    /// Ends the threads.
    pub closed: bool,
}

const LOG_KEEP: usize = 4000;
/// `log_of` for a group's combined logs: `group:<id>`.
pub const GROUP_LOGS: &str = "group:";
/// How soon a fetch that failed is asked again.
const FETCH_RETRY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Projects,
    Project,
    /// A group's page (`App::group`): its projects, Start all / Stop all and their logs in one view.
    Group,
    /// A page of an installed package, by its id (`databases`, `sharing`...): `Package::page` draws it.
    Package(&'static str),
    Settings,
}

/// A question in the middle of the window.
#[derive(Clone)]
pub enum Dialog {
    Confirm { title: String, text: String, yes: String, danger: bool, call: Call },
    AddProject,
    PasteKeys { project: String, env: String },
    ExportKeys { project: String, env: String },
    Profile { editing: bool },
    MoveEngine { to: Option<String> },
}

/// One call to the engine a button makes.
#[derive(Clone, Default)]
pub struct Call {
    /// Marks the button busy until it comes back.
    pub key: String,
    pub method: &'static str,
    pub path: String,
    pub body: Value,
    /// Said when it worked (nothing when empty).
    pub done: String,
    /// Fetched answers that are stale after it.
    pub refresh: Vec<String>,
}

pub struct App {
    pub ctx: egui::Context,
    pub c: Client,
    pub port: u16,
    pub sh: Arc<Mutex<Shared>>,
    pub page: Page,
    pub project: Option<String>,
    /// The group on the Group page.
    pub group: Option<String>,
    pub tab: usize,
    pub search: String,
    pub filter: usize,
    pub focus_search: bool,
    pub fields: HashMap<String, String>,
    pub dialog: Option<Dialog>,
    pub follow_logs: bool,
    pub show_passed: bool,
    /// A page drew a filter box last frame: Ctrl+F and `/` focus it instead of going to Projects.
    pub filter_drawn: bool,
    /// Search everywhere (Ctrl+K), when open.
    pub palette: Option<find::Palette>,
    /// Times in the engine's zone instead of this computer's (Settings > General > Times).
    pub times_server: bool,
}

pub fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// When something happened: "just now", "3 min ago", then "today 14:05", "yesterday 09:12", "Dec 3 14:05", in the
/// zone Settings > General > Times picks (`clock`).
pub fn ago(at_ms: i64) -> String {
    clock::when(at_ms)
}

/// `/home/me/projects/app` as `~/projects/app`.
pub fn tilde(path: &str) -> String {
    let home = crate::platform::home();
    match path.strip_prefix(home.to_string_lossy().as_ref()) {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => path.to_string(),
    }
}

pub fn place_label(t: &Option<crate::runtime::WslTarget>) -> String {
    match t {
        Some(t) => format!("WSL ({})", t.distro),
        None if cfg!(windows) => "Windows".into(),
        None => "this computer".into(),
    }
}

/// The WSL distro the engine runs in, if any. Tests (screenshots) never read this computer's files.
pub fn engine_wsl() -> Option<crate::runtime::WslTarget> {
    if cfg!(test) { None } else { crate::runtime::wsl_target() }
}

/// Only http and https addresses go to the browser.
pub fn web_address(url: &str) -> bool {
    let l = url.trim().to_ascii_lowercase();
    (l.starts_with("http://") || l.starts_with("https://")) && !url.chars().any(|c| c.is_control() || c == '"' || c == ' ')
}

// rows ------------------------------------------------------------------------------------------------------------------

/// What leads a row: a state dot, an icon in a colour, or nothing.
pub enum Lead<'a> {
    Dot(&'a str),
    Icon(theme::Icon, egui::Color32),
    None,
}

/// A row inside a card: its lead, a title (with an optional badge), one line under it, and its buttons on the right
/// (added right to left). Long text is cut before the buttons, the whole of it on hover.
pub fn item(ui: &mut egui::Ui, lead: Lead, title: &str, tag: Option<(&str, theme::Tone)>, sub: &str, actions: impl FnOnce(&mut egui::Ui)) {
    use theme::*;
    let t = tok();
    let h = match (sub.is_empty(), layout::compact()) {
        (true, false) => 40.0,
        (false, false) => 52.0,
        (true, true) => 34.0,
        (false, true) => 44.0,
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), egui::Sense::hover());
    let time = ui.input(|i| i.time) as f32;
    let mut x = rect.left() + 4.0;
    match lead {
        Lead::Dot(state) => {
            status_dot(ui.painter(), pos2(x + 8.0, rect.center().y), state, None, time);
            x += 26.0;
        }
        Lead::Icon(icon, color) => {
            icon(ui.painter(), egui::Rect::from_center_size(pos2(x + 9.0, rect.center().y), vec2(16.0, 16.0)), color);
            x += 28.0;
        }
        Lead::None => {}
    }
    // A child that takes no room from the page: `scope_builder` would hand the page its buttons' rect, which moves the
    // cursor back up to the row's middle, so whatever follows overlapped the lower half of the row.
    let mut buttons = ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::right_to_left(egui::Align::Center)));
    buttons.spacing_mut().item_spacing.x = 6.0;
    actions(&mut buttons);
    let room = (buttons.min_rect().left().min(rect.right()) - x - 12.0).max(40.0);
    let p = ui.painter();
    let title_g = text::clipped(p, title, font(Type::Name), t.text1, if tag.is_some() { room * 0.6 } else { room });
    let ty = if sub.is_empty() { rect.center().y - title_g.size().y / 2.0 } else { rect.top() + 8.0 };
    let tw = title_g.size().x;
    p.galley(pos2(x, ty), title_g, t.text1);
    if let Some((text, tone)) = tag {
        badge_at_max(p, pos2(x + tw + 8.0, ty - 1.0), text, tone, (room - tw - 24.0).max(40.0));
    }
    if !sub.is_empty() {
        let g = text::clipped(p, sub, regular(12.5), t.text2, room);
        let cut = g.elided;
        p.galley(pos2(x, rect.bottom() - 8.0 - g.size().y), g, t.text2);
        if cut {
            resp.on_hover_text(sub);
        }
    }
}

/// A hairline between two rows of a card.
pub fn hairline(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(r, 0.0, theme::tok().hairline);
}

// threads ---------------------------------------------------------------------------------------------------------------

/// Keeps the engine's state on screen: a long poll that returns when something changed. No answer: the engine stopped
/// (it does when idle), so it is started again unless the person stopped it.
fn state_thread(c: Client, port: u16, sh: Arc<Mutex<Shared>>, ctx: egui::Context) {
    std::thread::spawn(move || {
        let mut version = 0u64;
        loop {
            let (hold, closed) = {
                let g = sh.lock().unwrap();
                (g.hold, g.closed)
            };
            if closed {
                return;
            }
            if hold {
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            match c.send_full("GET", &format!("/api/state?since={version}"), &Value::Null) {
                Ok(v) => {
                    let st = St::parse(&v);
                    version = st.version;
                    let trust = c.trust();
                    let mut g = sh.lock().unwrap();
                    // A service that just crashed says so wherever the person is looking.
                    if g.online {
                        for p in &st.projects {
                            for s in p.services.iter().filter(|s| s.state == "crashed") {
                                let was = g.st.project(&p.id).and_then(|q| q.services.iter().find(|x| x.name == s.name)).map(|x| x.state.clone());
                                if was.is_some_and(|w| w != "crashed") {
                                    let what = if p.services.len() > 1 { format!("{} ({})", p.name, s.name) } else { p.name.clone() };
                                    g.toasts.push((format!("{what} stopped with an error."), false, Instant::now()));
                                }
                            }
                        }
                    }
                    g.st = Arc::new(st);
                    g.online = true;
                    g.start_error = None;
                    g.trust = trust;
                }
                Err(x) if x.status == 0 => {
                    version = 0;
                    {
                        let mut g = sh.lock().unwrap();
                        g.online = false;
                        g.starting = true;
                    }
                    ctx.request_repaint();
                    let r = c.ensure(port);
                    let trust = if r.is_ok() { c.check_trust() } else { c.trust() };
                    let failed = r.is_err();
                    {
                        let mut g = sh.lock().unwrap();
                        g.starting = false;
                        g.start_error = r.err();
                        g.trust = trust;
                    }
                    if failed {
                        ctx.request_repaint();
                        std::thread::sleep(Duration::from_secs(4));
                    }
                }
                Err(_) => {
                    // It answers but refuses this window: the trust screen says why.
                    let trust = match c.trust() {
                        Trust::Unknown | Trust::Ok => c.check_trust(),
                        t => t,
                    };
                    sh.lock().unwrap().trust = trust;
                    ctx.request_repaint();
                    std::thread::sleep(Duration::from_secs(2));
                }
            }
            ctx.request_repaint();
        }
    });
}

/// Follows the logs of the project on screen (only while a Logs tab is open).
fn logs_thread(c: Client, sh: Arc<Mutex<Shared>>, ctx: egui::Context) {
    std::thread::spawn(move || {
        let mut of: Option<(String, Option<String>)> = None;
        let mut cursor = String::new();
        loop {
            let (want, closed, online) = {
                let g = sh.lock().unwrap();
                (g.log_of.clone(), g.closed, g.online)
            };
            if closed {
                return;
            }
            if want != of {
                of = want.clone();
                cursor.clear();
                sh.lock().unwrap().logs.clear();
            }
            let Some((project, service)) = want.filter(|_| online) else {
                std::thread::sleep(Duration::from_millis(250));
                continue;
            };
            // A group: the logs of every project of it in one stream (the engine tags each line with its project).
            let mut path = match project.strip_prefix(GROUP_LOGS) {
                Some(gid) => {
                    let st = sh.lock().unwrap().st.clone();
                    let ids: Vec<String> = st.group(gid).map(|g| g.members.iter().map(|m| enc(m)).collect()).unwrap_or_default();
                    if ids.is_empty() {
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                    format!("/api/logs?projects={}&limit=500", ids.join(","))
                }
                None => format!("/api/logs?project={}&limit=500", enc(&project)),
            };
            if let Some(s) = &service {
                path.push_str(&format!("&service={}", enc(s)));
            }
            if !cursor.is_empty() {
                path.push_str(&format!("&after={}", enc(&cursor)));
            }
            let mut got = 0;
            if let Ok(v) = c.get(&path) {
                let lines: Vec<LogLine> = v["lines"].as_array().map(|a| a.iter().map(LogLine::from_json).collect()).unwrap_or_default();
                got = lines.len();
                let mut g = sh.lock().unwrap();
                if g.log_of == of {
                    if v["reset"] == true {
                        g.logs.clear();
                    }
                    g.logs.extend(lines);
                    let over = g.logs.len().saturating_sub(LOG_KEEP);
                    g.logs.drain(..over);
                    cursor = match &v["cursor"] {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        _ => cursor,
                    };
                }
            }
            if got > 0 {
                ctx.request_repaint();
            }
            std::thread::sleep(Duration::from_millis(if got >= 500 { 30 } else { 700 }));
        }
    });
}

// the app ---------------------------------------------------------------------------------------------------------------

impl App {
    pub fn new(ctx: egui::Context, c: Client, port: u16, sh: Arc<Mutex<Shared>>) -> App {
        let cfg = crate::runtime::load();
        App {
            ctx,
            c,
            port,
            sh,
            page: Page::Projects,
            project: None,
            group: None,
            tab: 0,
            search: String::new(),
            filter: cfg.projects_view.unwrap_or(0).min(2) as usize,
            focus_search: false,
            fields: HashMap::new(),
            dialog: None,
            follow_logs: true,
            show_passed: false,
            filter_drawn: false,
            palette: None,
            times_server: cfg.times.as_deref() == Some("server"),
        }
    }

    pub fn st(&self) -> Arc<St> {
        self.sh.lock().unwrap().st.clone()
    }

    pub fn field(&mut self, k: &str) -> &mut String {
        self.fields.entry(k.to_string()).or_default()
    }

    pub fn toast(&self, text: impl Into<String>, ok: bool) {
        self.sh.lock().unwrap().toasts.push((text.into(), ok, Instant::now()));
    }

    pub fn busy(&self, key: &str) -> bool {
        self.sh.lock().unwrap().busy.contains(key)
    }

    pub fn open_group(&mut self, id: &str) {
        self.group = Some(id.to_string());
        self.page = Page::Group;
    }

    pub fn open_project(&mut self, id: &str, tab: usize) {
        // A plain open (tab 0) lands on the person's default tab (Settings > Layout).
        let tab = layout::default_tab(self, tab);
        self.project = Some(id.to_string());
        self.tab = tab;
        self.page = Page::Project;
    }

    /// One call to the engine, off the frame. Its button is busy until it answers; a refusal becomes a toast, or a
    /// question when the engine wants a yes first (production, something in the way).
    pub fn call(&mut self, call: Call) {
        let (c, sh, ctx) = (self.c.clone(), self.sh.clone(), self.ctx.clone());
        {
            let mut g = sh.lock().unwrap();
            if !g.busy.insert(call.key.clone()) {
                return;
            }
            // Stopping the engine: nothing starts it again until the person says so.
            if call.key == "engine-stop" {
                g.hold = true;
            }
        }
        std::thread::spawn(move || {
            let r = c.send_full(call.method, &call.path, &call.body);
            if call.key == "engine-stop" {
                let mut g = sh.lock().unwrap();
                g.busy.remove(&call.key);
                g.online = false;
                g.data.clear();
                drop(g);
                return ctx.request_repaint();
            }
            let mut g = sh.lock().unwrap();
            g.busy.remove(&call.key);
            for k in &call.refresh {
                g.asked.remove(k);
            }
            match r {
                Ok(v) => {
                    g.data.insert(format!("answer:{}", call.key), v);
                    if !call.done.is_empty() {
                        g.toasts.push((call.done.clone(), true, Instant::now()));
                    }
                }
                Err(x) => {
                    let blockers: Vec<String> = x.body["blockers"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|b| ["title", "text", "message", "sentence"].iter().find_map(|k| b[*k].as_str()).or(b.as_str()).map(String::from)).collect())
                        .unwrap_or_default();
                    let production = x.error.to_lowercase().contains("production environment") && call.body["confirm"] != true;
                    if production || (!blockers.is_empty() && call.body["force"] != true) {
                        g.data.insert("refused".into(), json!({"error": x.error, "blockers": blockers, "production": production}));
                        g.data.insert("refused-call".into(), json!({"key": call.key, "method": call.method, "path": call.path, "body": call.body, "done": call.done, "refresh": call.refresh}));
                    } else {
                        g.toasts.push((x.error, false, Instant::now()));
                    }
                }
            }
            drop(g);
            ctx.request_repaint();
        });
    }

    /// The short way: a POST / PUT / DELETE with a toast when it worked.
    pub fn act(&mut self, key: &str, method: &'static str, path: String, body: Value, done: &str, refresh: &[&str]) {
        self.call(Call { key: key.to_string(), method, path, body, done: done.to_string(), refresh: refresh.iter().map(|s| s.to_string()).collect() });
    }

    /// An answer of the engine, asked again every `every` (and at once after a call that names it in `refresh`; an
    /// error after [`FETCH_RETRY`]). None until the first answer.
    pub fn fetch(&mut self, key: &str, path: &str, every: Duration) -> Option<Value> {
        let mut g = self.sh.lock().unwrap();
        // Tests (screenshots) read only what they put in `data`: nothing is asked of an engine.
        let due = !cfg!(test) && g.online && g.asked.get(key).is_none_or(|t| t.elapsed() >= every);
        if due {
            g.asked.insert(key.to_string(), Instant::now());
            let (c, sh, ctx, key, path) = (self.c.clone(), self.sh.clone(), self.ctx.clone(), key.to_string(), path.to_string());
            std::thread::spawn(move || {
                // No answer at all (a kept-alive connection the other end had closed, an engine that just restarted):
                // once more on a new connection before it shows as an error.
                let r = match c.send_full("GET", &path, &Value::Null) {
                    Err(x) if x.status == 0 => c.send_full("GET", &path, &Value::Null),
                    r => r,
                };
                let mut g = sh.lock().unwrap();
                let v = match r {
                    Ok(v) => v,
                    Err(x) => {
                        // An error is asked again soon, not after the answer's whole period.
                        if let Some(at) = Instant::now().checked_sub(every.saturating_sub(FETCH_RETRY)) {
                            g.asked.insert(key.clone(), at);
                        }
                        json!({"error": x.error})
                    }
                };
                g.data.insert(key, v);
                drop(g);
                ctx.request_repaint();
            });
        }
        g.data.get(key).cloned()
    }

    /// The answer of the last [`App::call`] with this key, once.
    pub fn answer(&self, key: &str) -> Option<Value> {
        self.sh.lock().unwrap().data.remove(&format!("answer:{key}"))
    }

    pub fn start(&mut self, p: &Proj, service: Option<&str>) {
        let body = service.map(|s| json!({"service": s})).unwrap_or(json!({}));
        self.act(&format!("run:{}", p.id), "POST", format!("/api/projects/{}/start", enc(&p.id)), body, "", &[]);
    }

    pub fn stop(&mut self, p: &Proj, service: Option<&str>) {
        let body = service.map(|s| json!({"service": s})).unwrap_or(json!({}));
        self.act(&format!("run:{}", p.id), "POST", format!("/api/projects/{}/stop", enc(&p.id)), body, "", &[]);
    }

    pub fn restart(&mut self, p: &Proj) {
        self.act(&format!("run:{}", p.id), "POST", format!("/api/projects/{}/restart", enc(&p.id)), json!({}), "", &[]);
    }

    pub fn open_web(&self, url: &str) {
        if !web_address(url) {
            return self.toast("Only http:// and https:// addresses open.", false);
        }
        if let Err(e) = crate::platform::open(url.trim()) {
            self.toast(format!("Could not open the browser: {e}"), false);
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        use theme::*;
        let t = tok();
        ui.add_space(16.0);
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), egui::Sense::hover());
        let c = pos2(r.left() + 16.0, r.center().y);
        logo(ui.painter(), c, 8.5);
        ui.painter().text(pos2(c.x + 16.0, c.y), egui::Align2::LEFT_CENTER, "Forge", semibold(15.0), t.text1);
        ui.add_space(14.0);
        // Search everywhere: a field-shaped button (Ctrl+K from anywhere).
        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), egui::Sense::click());
        let h = motion::anim(ui.ctx(), resp.id, resp.hovered(), motion::FAST);
        let p = ui.painter();
        p.rect_filled(r, 8.0, mix(t.surface1, t.surface2, h));
        p.rect_stroke(r, 8.0, egui::Stroke::new(1.0, t.hairline), egui::StrokeKind::Inside);
        icon_search(p, egui::Rect::from_center_size(pos2(r.left() + 16.0, r.center().y), vec2(14.0, 14.0)), t.text3);
        p.text(pos2(r.left() + 30.0, r.center().y), egui::Align2::LEFT_CENTER, "Search", regular(13.0), t.text3);
        let cap = if cfg!(target_os = "macos") { "⌘K" } else { "Ctrl K" };
        let g = p.layout_no_wrap(cap.to_string(), egui::FontId::monospace(11.0), t.text2);
        kbd_at(p, pos2(r.right() - g.size().x - 18.0, r.center().y), cap);
        if resp.on_hover_text("Search everywhere: projects, apps, keys, packages, settings and logs").on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            self.open_palette();
        }
        ui.add_space(12.0);
        let st = self.st();
        let running = st.projects.iter().filter(|p| p.state() != "stopped").count();
        let waiting = st.asks.len() + st.wants_by_project().len();
        let shares = self.sh.lock().unwrap().data.get("shares").and_then(|v| v["shares"].as_array().map(|a| a.len())).unwrap_or(0);
        let mut active: Option<egui::Rect> = None;
        // The bottom first (measured), so the list above gets exactly the room that is left.
        let area = ui.available_rect_before_wrap();
        let mut foot = ui.new_child(egui::UiBuilder::new().max_rect(area).layout(egui::Layout::bottom_up(egui::Align::Min)));
        {
            let ui = &mut foot;
            ui.add_space(10.0);
            let (online, starting, hold) = {
                let g = self.sh.lock().unwrap();
                (g.online, g.starting, g.hold)
            };
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(14.0, 28.0), egui::Sense::hover());
                ui.painter().circle_filled(r.center() + vec2(4.0, 0.0), 3.5, if online { t.ok } else if hold { t.text3 } else { t.warn });
                let place = place_label(&engine_wsl());
                let words = match (online, hold, starting) {
                    (true, ..) => format!("Running on {place}"),
                    (_, true, _) => "Engine stopped".to_string(),
                    (_, _, true) => "Starting…".to_string(),
                    _ => "Not answering".to_string(),
                };
                ui.add_sized([(ui.available_width() - 4.0).max(40.0), 28.0], egui::Label::new(rt(words, Type::Caption, t.text2)).truncate())
                    .on_hover_text(format!("Forge {} · {} · port {}", env!("CARGO_PKG_VERSION"), place, self.port));
            });
            let (line, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), egui::Sense::hover());
            ui.painter().rect_filled(line, 0.0, t.hairline);
        }
        let bottom_h = area.bottom() - foot.min_rect().top() + 8.0;
        let scroll = egui::ScrollArea::vertical().auto_shrink([false, true]).max_height((area.height() - bottom_h).max(80.0)).show(ui, |ui| {
            // Core pages around the installed packages' pages.
            let mut nav: Vec<(&str, Page)> = vec![("Projects", Page::Projects)];
            nav.extend(layout::sidebar(packages::sidebar_pages(self)).into_iter().map(|(title, id)| (title, Page::Package(id))));
            nav.push(("Settings", Page::Settings));
            let setting_up = packages::pages_setting_up(self);
            for (label, page) in nav {
                let count = match page {
                    Page::Projects if waiting > 0 => Some((waiting.to_string(), Tone::Warn)),
                    Page::Projects if running > 0 => Some((running.to_string(), Tone::Ok)),
                    Page::Package("sharing") if shares > 0 => Some((shares.to_string(), Tone::Accent)),
                    _ => None,
                };
                let on = self.page == page || (page == Page::Projects && matches!(self.page, Page::Project | Page::Group));
                let r = nav_item(ui, label, on, count.as_ref().map(|(s, tone)| (s.as_str(), *tone)));
                // A package still setting up: a small spinner on its page.
                if count.is_none() && matches!(page, Page::Package(id) if setting_up.contains(&id)) {
                    spin_at(ui.painter(), pos2(r.rect.right() - 16.0, r.rect.center().y), 5.0, ui.input(|i| i.time) as f32, tok().accent);
                }
                if on {
                    active = Some(r.rect);
                }
                if r.clicked() {
                    self.page = page;
                }
            }
            // What runs now: one click back to it from anywhere.
            let live: Vec<&Proj> = st.projects.iter().filter(|p| p.state() != "stopped").collect();
            if !live.is_empty() {
                ui.add_space(14.0);
                let (h, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), egui::Sense::hover());
                let g = ui.painter().layout_job(job("Running", Type::Micro, t.text3));
                ui.painter().galley(pos2(h.left() + 12.0, h.center().y - g.size().y / 2.0), g, t.text3);
                let time = ui.input(|i| i.time) as f32;
                for p in live.iter().take(8) {
                    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 30.0), egui::Sense::click());
                    let h = motion::anim(ui.ctx(), resp.id, resp.hovered(), motion::FAST);
                    let on = self.page == Page::Project && self.project.as_deref() == Some(p.id.as_str());
                    if on || h > 0.0 {
                        ui.painter().rect_filled(r, 8.0, if on { t.nav_on } else { t.hover.gamma_multiply(h) });
                    }
                    status_dot(ui.painter(), pos2(r.left() + 18.0, r.center().y), p.state(), None, time);
                    text::put(ui.painter(), pos2(r.left() + 32.0, r.center().y), egui::Align2::LEFT_CENTER, &p.name, regular(13.0), mix(t.text2, t.text1, h.max(if on { 1.0 } else { 0.0 })), r.width() - 44.0);
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        let id = p.id.clone();
                        self.open_project(&id, 0);
                    }
                }
                if live.len() > 8 {
                    ui.add_space(2.0);
                    ui.horizontal(|ui| {
                        ui.add_space(12.0);
                        ui.label(rt(format!("and {} more", live.len() - 8), Type::Caption, t.text3));
                    });
                }
            }
            ui.add_space(8.0);
        });
        // One accent bar slides to the page on screen.
        let id = egui::Id::unique("nav-bar");
        let seen = motion::anim(ui.ctx(), id.with("a"), active.is_some(), motion::BASE);
        if let Some(r) = active {
            let (top, bottom) = motion::stretch(ui.ctx(), id.with("y"), r.center().y - 8.0, r.center().y + 8.0);
            let bar = egui::Rect::from_min_max(pos2(r.left(), top), pos2(r.left() + 2.0, bottom));
            ui.painter().with_clip_rect(scroll.inner_rect.expand2(vec2(4.0, 0.0))).rect_filled(bar, 1.0, t.accent.gamma_multiply(seen));
        }
    }

    /// The question on screen, if any.
    fn dialogs(&mut self, ctx: &egui::Context) {
        use theme::*;
        // The engine wants a yes before it does what a button asked.
        let refused = self.sh.lock().unwrap().data.remove("refused");
        if let Some(r) = refused
            && let Some(c) = self.sh.lock().unwrap().data.remove("refused-call")
        {
            let production = r["production"] == true;
            let mut body = c["body"].clone();
            body[if production { "confirm" } else { "force" }] = json!(true);
            let mut lines = vec![text_of(&r, "error")];
            lines.extend(r["blockers"].as_array().into_iter().flatten().filter_map(|b| b.as_str().map(|s| format!("• {s}"))));
            let method = match c["method"].as_str() {
                Some("PUT") => "PUT",
                Some("DELETE") => "DELETE",
                _ => "POST",
            };
            self.dialog = Some(Dialog::Confirm {
                title: if production { "Start in production?".into() } else { "Something is in the way".into() },
                text: lines.join("\n"),
                yes: if production { "Start in production".into() } else { "Start anyway".into() },
                danger: production,
                call: Call { key: text_of(&c, "key"), method, path: text_of(&c, "path"), body, done: text_of(&c, "done"), refresh: c["refresh"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() },
            });
        }
        let Some(d) = self.dialog.clone() else { return };
        let t = tok();
        let id = egui::Id::unique("dialog");
        let a = modal_motion(ctx, id, motion::POP);
        let mut close = false;
        let m = // The frost is modal_motion's, under the modal: egui's own backdrop would sit in the modal's layer.
        egui::Modal::new(id).backdrop_color(egui::Color32::TRANSPARENT).frame(modal_frame()).show(ctx, |ui| {
            ui.multiply_opacity(a);
            match &d {
                Dialog::Confirm { title, text, yes, danger, call } => {
                    ui.set_max_width(440.0);
                    ui.label(rt(title, Type::Heading, t.text1));
                    ui.add_space(6.0);
                    ui.label(rt(text, Type::Body, t.text2));
                    ui.add_space(20.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if button(ui, yes, if *danger { Kind::Danger } else { Kind::Primary }, Size::Md).clicked() {
                            self.call(call.clone());
                            close = true;
                        }
                        if ghost(ui, "Cancel").clicked() {
                            close = true;
                        }
                    });
                }
                Dialog::AddProject => close = projects::add_dialog(self, ui),
                Dialog::PasteKeys { project, env } => close = project::paste_dialog(self, ui, project, env),
                Dialog::ExportKeys { project, env } => close = project::export_dialog(self, ui, project, env),
                Dialog::Profile { editing } => close = pages::profile_dialog(self, ui, *editing),
                Dialog::MoveEngine { to } => close = pages::move_dialog(self, ui, to.clone()),
            }
        });
        if m.should_close() || close {
            self.dialog = None;
        }
    }

    fn toasts(&mut self, ctx: &egui::Context) {
        use theme::*;
        let t = tok();
        let list: Vec<(String, bool, Instant)> = {
            let mut g = self.sh.lock().unwrap();
            g.toasts.retain(|x| x.2.elapsed() < Duration::from_secs(if x.1 { 4 } else { 8 }));
            let over = g.toasts.len().saturating_sub(4);
            g.toasts.drain(..over);
            g.toasts.clone()
        };
        if list.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(400));
        let screen = ctx.content_rect();
        egui::Area::new(egui::Id::unique("toasts")).order(egui::Order::Tooltip).anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -20.0)).interactable(false).show(ctx, |ui| {
            ui.set_max_width((screen.width() - 80.0).clamp(200.0, 520.0));
            ui.vertical_centered(|ui| {
                for (text, ok, since) in &list {
                    let a = motion::fade(*since, motion::BASE);
                    ui.scope(|ui| {
                        ui.multiply_opacity(a);
                        egui::Frame::new().fill(t.surface3).stroke(egui::Stroke::new(1.0, t.edge)).shadow(t.e2.key).corner_radius(10).inner_margin(egui::Margin::symmetric(14, 10)).show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let (r, _) = ui.allocate_exact_size(vec2(16.0, 18.0), egui::Sense::hover());
                                if *ok {
                                    icon_check(ui.painter(), r.shrink2(vec2(1.0, 2.0)), t.ok);
                                } else {
                                    icon_alert(ui.painter(), r.shrink2(vec2(0.0, 1.0)), t.bad);
                                }
                                ui.add(egui::Label::new(rt(text, Type::Body, t.text1)).wrap());
                            });
                        });
                    });
                    ui.add_space(6.0);
                }
            });
        });
    }

    /// One frame: the gate (engine down, window not trusted) or the pages.
    pub fn frame(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        theme::frame_begin(&ctx);
        clock::sync(self.times_server, self.sh.lock().unwrap().st.clock.as_ref());
        layout::apply(&ctx);
        let t = theme::tok();
        if gate::blocking(self) {
            egui::CentralPanel::default().frame(egui::Frame::new().fill(t.bg)).show(ui, |ui| gate::screen(self, ui));
            self.dialogs(&ctx);
            self.toasts(&ctx);
            theme::motion::frame_end(&ctx);
            return;
        }
        // Ctrl/Cmd+K: Search everywhere (again: closes it).
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K)) && self.dialog.is_none() {
            if self.palette.is_some() {
                self.palette = None;
            } else {
                self.open_palette();
            }
        }
        // Ctrl/Cmd+F or "/" (when no field has the keys): the filter box of the page on screen (a list, the logs), or
        // the search of the Projects page when it has none.
        let had_filter = std::mem::take(&mut self.filter_drawn);
        let slash = ctx.input(|i| i.key_pressed(egui::Key::Slash)) && !ctx.egui_wants_keyboard_input();
        if (slash || ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::F))) && self.dialog.is_none() && self.palette.is_none() {
            if !had_filter {
                self.page = Page::Projects;
            }
            self.focus_search = true;
        }
        egui::Panel::left("nav").resizable(false).exact_size(224.0).frame(egui::Frame::new().fill(t.sidebar).inner_margin(egui::Margin::symmetric(12, 0))).show(ui, |ui| self.sidebar(ui));
        egui::CentralPanel::default().frame(egui::Frame::new().fill(t.bg).inner_margin(egui::Margin { left: 28, right: 28, top: 20, bottom: 8 })).show(ui, |ui| {
            let logs_open = (self.page == Page::Project && self.tab == 1) || self.page == Page::Group;
            if !logs_open {
                self.sh.lock().unwrap().log_of = None;
            }
            // Pages fill the window up to a wide cap, left-aligned (logs take the whole width). A page's scroll area
            // reaches into the right margin: its bar sits there, clear of the cards.
            let max = if logs_open { f32::INFINITY } else { theme::PAGE_MAX };
            let room = ui.available_rect_before_wrap();
            theme::set_scroll_edge(&ctx, room.right() + 22.0);
            let w = room.width().min(max);
            let rect = egui::Rect::from_min_size(room.min, vec2(w, room.height()));
            ui.scope_builder(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::top_down(egui::Align::Min)), |ui| match self.page {
                Page::Projects => projects::page(self, ui),
                Page::Project => project::page(self, ui),
                Page::Group => group::page(self, ui),
                Page::Package(id) => packages::page(self, ui, id),
                Page::Settings => pages::settings(self, ui),
            });
        });
        tour::show(self, &ctx);
        find::show(self, &ctx);
        self.dialogs(&ctx);
        self.toasts(&ctx);
        theme::motion::frame_end(&ctx);
    }
}

impl eframe::App for App {
    /// The theme's own background behind everything.
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.sh.lock().unwrap().closed = true;
    }
}

/// The saved look (theme, accent, motion) before the first frame, so the window opens in it.
pub fn init_look(ctx: &egui::Context) {
    let cfg = crate::runtime::load();
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let choice = env("FORGE_THEME").or(cfg.theme.clone()).and_then(|v| theme::Choice::parse(&v)).unwrap_or(theme::Choice::System);
    let accent = env("FORGE_ACCENT").or(cfg.accent.clone()).and_then(|v| theme::Accent::parse(&v)).unwrap_or(theme::Accent::Ember);
    theme::set_choice(choice, accent);
    let motion = cfg.motion.clone().unwrap_or_else(|| if cfg.reduced_motion { "calm" } else { "full" }.to_string());
    theme::motion::init(theme::motion::Level::parse(&motion).unwrap_or(theme::motion::Level::Full));
    theme::probe_os_theme(Some(ctx));
    theme::apply(ctx);
}

/// `forge` on Windows and `forge ui`: opens the window and stays until it closes.
pub fn run() -> i32 {
    // Typed in WSL while Forge on Windows is installed: that app is the window (one window per computer).
    if crate::platform::in_wsl()
        && std::env::var_os("FORGE_HOME").is_none()
        && std::env::var_os("FORGE_LINUX_WINDOW").is_none()
        && let Some(exe) = crate::runtime::windows_homes_from_wsl().into_iter().map(|h| h.join("AppData/Local/Programs/Forge/forge.exe")).find(|p| p.is_file())
    {
        use std::process::Stdio;
        return match std::process::Command::new(&exe).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
            Ok(_) => {
                println!("Opened Forge on Windows.");
                0
            }
            Err(e) => {
                eprintln!("forge: could not open {}: {e}", exe.display());
                1
            }
        };
    }
    // This process is the window: it signs as the person, and agrees to where the engine runs on its first start.
    crate::windowid::mark_window_process();
    crate::runtime::pin_location_if_unset();
    let port = crate::client::resolve_port(crate::api::PORT);
    let c = Client::new(port).window();
    let sh = Arc::new(Mutex::new(Shared { starting: true, ..Default::default() }));
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Forge")
            .with_app_id("forge")
            .with_icon(egui::IconData { rgba: include_bytes!("../../packaging/forge-64.rgba").to_vec(), width: 64, height: 64 })
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };
    let r = eframe::run_native(
        "Forge",
        opts,
        Box::new(move |cc| {
            init_look(&cc.egui_ctx);
            state_thread(c.clone(), port, sh.clone(), cc.egui_ctx.clone());
            logs_thread(c.clone(), sh.clone(), cc.egui_ctx.clone());
            Ok(Box::new(App::new(cc.egui_ctx.clone(), c, port, sh)))
        }),
    );
    match r {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("forge: the window could not open: {e}");
            1
        }
    }
}

#[cfg(test)]
mod shot;

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> Value {
        json!({"version": 7, "projects": [
            {"id": "shop", "name": "shop", "path": "/p/shop", "stack": "node", "run_env": "dev", "running": true, "last_run": 5, "last_touched": 9,
             "envs": [{"slug": "dev", "name": "Development"}],
             "services": [{"id": "s1", "name": "web", "command": "npm run dev", "port": 3000, "url": "http://localhost:3000", "state": "running"}, {"id": "s2", "name": "api", "state": "crashed"}]},
            {"id": "blog", "name": "blog", "services": []}],
          "approvals": [{"id": "ap_1", "title": "Add a project", "lines": ["/p/new"], "action": "add", "digest": "d"}],
          "pendingSecrets": [{"projectId": "shop", "name": "STRIPE_KEY", "why": "payments"}, {"projectId": "shop", "name": "DB_URL", "why": ""}, {"projectId": "blog", "name": "TOKEN", "why": ""}]})
    }

    #[test]
    fn the_engines_state_reads_into_projects_asks_and_keys() {
        let st = St::parse(&state());
        assert_eq!(st.version, 7);
        assert_eq!(st.projects.len(), 2);
        let shop = st.project("shop").unwrap();
        assert_eq!(shop.state(), "crashed", "the worst service names the project's state");
        assert_eq!(shop.last, 9);
        assert_eq!(shop.url().as_deref(), Some("http://localhost:3000"));
        assert_eq!(shop.env_name("dev"), "Development");
        assert_eq!(st.project("blog").unwrap().state(), "stopped");
        assert_eq!(st.asks[0].digest, "d");
        // Many keys of one project are one line, not one card each.
        assert_eq!(st.wants_by_project(), vec![("shop".to_string(), 2), ("blog".to_string(), 1)]);
    }

    #[test]
    fn only_web_addresses_open() {
        assert!(web_address("http://localhost:3000/x"));
        assert!(web_address("https://a.ts.net"));
        for bad in ["file:///etc/passwd", "javascript:alert(1)", "http://a b", "cmd.exe", "http://x\"y"] {
            assert!(!web_address(bad), "{bad}");
        }
    }

    #[test]
    fn paths_and_times_read_plainly() {
        assert_eq!(enc("a b/c"), "a%20b%2Fc");
        let home = crate::platform::home().to_string_lossy().to_string();
        assert_eq!(tilde(&format!("{home}/projects/x")), "~/projects/x");
        assert_eq!(tilde("/elsewhere/x"), "/elsewhere/x");
        let now = crate::logs::now_ms() as i64;
        assert_eq!(ago(now - 5_000), "just now");
        assert_eq!(ago(now - 3 * 60_000), "3 min ago");
        assert!(ago(now - 26 * 3_600_000).chars().any(|c| c.is_ascii_digit()) && !ago(now - 26 * 3_600_000).contains("ago"), "a day back is a clock time");
    }
}
