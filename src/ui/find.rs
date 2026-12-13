//! Finding things: the filter box every list page shares (`filter_box`, `hit`) and Search everywhere (Ctrl+K, or the
//! Search field at the top of the sidebar): projects, groups, apps, environments, key NAMES (never values), packages,
//! pages, settings and log lines, each a jump to where it lives. It reads only what the window already holds (the
//! engine's state, fetched answers, the logs on screen); what it asks the engine for (key names, a log search) goes
//! through `App::fetch`, off the frame.

use super::theme::*;
use super::{App, LogLine, Page, St, enc, project};
use eframe::egui::{self, Id, pos2};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;

// the filter box --------------------------------------------------------------------------------------------------------

/// A list page's filter box (the Projects search's look; Ctrl+F and `/` focus it). Returns what to look for,
/// lowercased and trimmed: empty shows everything.
pub fn filter_box(app: &mut App, ui: &mut egui::Ui, key: &str, hint: &str, width: f32) -> String {
    let mut focus = app.focus_search;
    let w = width.min(ui.available_width() - 8.0).max(120.0);
    search_input(ui, app.field(key), hint, w, &mut focus);
    app.focus_search = focus;
    app.filter_drawn = true;
    app.field(key).trim().to_lowercase()
}

/// A filter box on its own row, right-aligned (above a list).
pub fn filter_row(app: &mut App, ui: &mut egui::Ui, key: &str, hint: &str) -> String {
    let mut out = String::new();
    tall_row(ui, |ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            out = filter_box(app, ui, key, hint, 260.0);
        });
    });
    ui.add_space(6.0);
    out
}

/// The text fields of an engine row (its top-level strings), to filter it by.
pub fn strings(v: &Value) -> String {
    v.as_object().map(|m| m.values().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default()
}

/// Every word of `needle` (lowercase) is in one of `fields`. An empty needle keeps everything.
pub fn hit(needle: &str, fields: &[&str]) -> bool {
    if needle.is_empty() {
        return true;
    }
    let hay: Vec<String> = fields.iter().map(|f| f.to_lowercase()).collect();
    needle.split_whitespace().all(|w| hay.iter().any(|h| h.contains(w)))
}

/// How well `q` (lowercase) names `s`: the whole of it, its start, a word's start, anywhere, or its letters in order.
/// None: not at all.
pub fn score(q: &str, s: &str) -> Option<i32> {
    if q.is_empty() {
        return Some(0);
    }
    let s = s.to_lowercase();
    if s == q {
        return Some(100);
    }
    if s.starts_with(q) {
        return Some(80 - (s.len() as i32 - q.len() as i32).min(20));
    }
    if let Some(i) = s.find(q) {
        let word = s[..i].ends_with(|c: char| !c.is_alphanumeric());
        return Some(if word { 60 } else { 40 } - (i as i32).min(15));
    }
    // Every word somewhere ("shop api" finds "api" of "shop").
    if q.contains(' ') && q.split_whitespace().all(|w| s.contains(w)) {
        return Some(35);
    }
    // Letters in order ("nfy" finds "netify").
    let mut it = s.chars();
    let mut gaps = 0;
    for c in q.chars().filter(|c| !c.is_whitespace()) {
        let mut skipped = 0;
        loop {
            match it.next() {
                Some(x) if x == c => break,
                Some(_) => skipped += 1,
                None => return None,
            }
        }
        gaps += skipped;
    }
    (gaps <= s.len() as i32 / 2 + 2).then_some(20 - gaps.min(15))
}

// Search everywhere -----------------------------------------------------------------------------------------------------

/// Where a result goes.
#[derive(Clone, Debug, PartialEq)]
pub enum Go {
    Project(String),
    Group(String),
    /// A project's tab (1 Logs, 2 Keys, others are packages').
    Tab(String, usize),
    /// An app of a project: its logs.
    Service(String, String),
    /// An environment of a project: its keys.
    Env(String, String),
    /// A key by name: the project's Keys tab on that environment, filtered to it.
    Key(String, String, String),
    Page(Page),
    /// A section of Settings, by its heading: the page scrolls to it.
    Setting(String),
    /// Logs of a project (or `group:<id>`) with this query; `history`: the engine's files, not the live lines.
    Logs { of: String, q: String, history: bool },
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub title: String,
    pub sub: String,
    pub kind: &'static str,
    pub score: i32,
    pub go: Go,
}

/// What Search everywhere looks through: the engine's state plus what the window already fetched.
#[derive(Default)]
pub struct Sources {
    /// (project id, environment slug, key names).
    pub keys: Vec<(String, String, Vec<String>)>,
    /// (title, summary, its page when installed and it has one).
    pub packages: Vec<(String, String, Option<Page>)>,
    /// Sidebar pages and Settings sections: (title, words, page).
    pub pages: Vec<(String, String, Page)>,
    /// Project tabs of installed packages: (label, index).
    pub tabs: Vec<(String, usize)>,
    /// The lines on screen and whose they are (`log_of`).
    pub live: Vec<LogLine>,
    pub live_of: Option<String>,
    /// What the engine's log search found.
    pub found: Vec<LogLine>,
}

/// Settings sections (all on the Settings page).
const SETTINGS: [(&str, &str); 13] = [
    ("General", "times time zone timezone clock local server utc"),
    ("Look", "theme accent dark light motion"),
    ("Layout", "density text size sidebar default tab"),
    ("Health", "doctor docker tailscale checks"),
    ("Vault backup", "export import passphrase keys"),
    ("Editor", "code editor open"),
    ("Packages", "install uninstall registry browse"),
    ("Git profiles", "git identity ssh"),
    ("Agents", "t3 claude code connect mcp"),
    ("Agentic workflow", "model effort jobs"),
    ("Automation", "auto actions"),
    ("Updates", "update version"),
    ("Forge's engine", "engine port stop wsl data"),
];

/// Everything that matches `q`, best first (at most 60; log lines at most 8).
pub fn hits(st: &St, src: &Sources, q: &str) -> Vec<Hit> {
    let q = q.trim().to_lowercase();
    let mut out: Vec<Hit> = vec![];
    let mut add = |title: String, sub: String, kind: &'static str, weight: i32, go: Go, also: &[&str]| {
        let best = std::iter::once(title.as_str()).chain(also.iter().copied()).filter_map(|s| score(&q, s)).max();
        let best = best.or_else(|| (!q.is_empty() && hit(&q, &[&title, &sub])).then_some(10));
        if let Some(s) = best {
            out.push(Hit { title, sub, kind, score: s + weight, go });
        }
    };
    let mut recent: Vec<&super::Proj> = st.projects.iter().collect();
    recent.sort_by_key(|p| -p.last);
    for p in &recent {
        add(p.name.clone(), [p.stack.as_str(), &super::tilde(&p.path)].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join(" · "), "Project", 8, Go::Project(p.id.clone()), &[&p.id]);
    }
    for g in &st.groups {
        add(g.name.clone(), format!("{} projects", g.members.len()), "Group", 7, Go::Group(g.id.clone()), &[&g.id]);
    }
    for p in &recent {
        for s in &p.services {
            let what = if s.command.is_empty() { project::state_word(s.shown()).to_string() } else { format!("{} · {}", project::state_word(s.shown()), s.command) };
            add(format!("{} › {}", p.name, s.name), what, "App", 5, Go::Service(p.id.clone(), s.name.clone()), &[&s.name]);
        }
        for (slug, name) in &p.envs {
            add(format!("{} › {name}", p.name), "Environment: its keys".into(), "Environment", 3, Go::Env(p.id.clone(), slug.clone()), &[name, slug]);
        }
        // A tab only when the query names it ("shop logs", "keys"), not for every project whose name matches.
        let tabs = project::TABS.iter().enumerate().skip(1).map(|(i, l)| (l.to_string(), i)).chain(src.tabs.iter().cloned());
        for (label, i) in tabs {
            let low = label.to_lowercase();
            if q.split_whitespace().any(|w| w.len() >= 2 && low.starts_with(w)) {
                add(format!("{} › {label}", p.name), String::new(), "Tab", 0, Go::Tab(p.id.clone(), i), &[&label]);
            }
        }
    }
    for (pid, env, names) in &src.keys {
        let pname = st.project(pid).map_or(pid.as_str(), |p| p.name.as_str());
        let ename = st.project(pid).map(|p| p.env_name(env)).unwrap_or_else(|| env.clone());
        for n in names {
            add(n.clone(), format!("Key of {pname} · {ename}"), "Key", 4, Go::Key(pid.clone(), env.clone(), n.clone()), &[]);
        }
    }
    for (title, words, page) in &src.pages {
        add(title.clone(), words.clone(), "Page", 6, Go::Page(*page), &[words]);
    }
    for (title, words) in SETTINGS {
        add(format!("Settings › {title}"), String::new(), "Setting", 2, Go::Setting(title.to_string()), &[title, words]);
    }
    for (title, summary, page) in &src.packages {
        let (kind, go) = match page {
            Some(p) => ("Package", Go::Page(*p)),
            None => ("Package", Go::Page(Page::Settings)),
        };
        add(title.clone(), summary.clone(), kind, 1, go, &[]);
    }
    // Log lines: only for a real query, the newest first.
    if q.chars().count() >= 2 {
        let mut n = 0;
        let mut seen: Vec<&str> = vec![];
        let live = src.live.iter().rev().filter(|l| l.text.to_lowercase().contains(&q)).map(|l| (l, false));
        let found = src.found.iter().rev().map(|l| (l, true));
        for (l, from_engine) in live.chain(found) {
            if n >= 8 || seen.contains(&l.text.as_str()) {
                continue;
            }
            seen.push(&l.text);
            let pname = st.project(&l.project).map_or(l.project.clone(), |p| p.name.clone());
            let of = match (&src.live_of, from_engine) {
                (Some(of), false) => of.clone(),
                _ => l.project.clone(),
            };
            let text = project::plain(&l.text);
            out.push(Hit { title: crate::logs::clip(text.trim(), 160).into_owned(), sub: format!("{pname}/{}", l.service), kind: "Log", score: 9 - n, go: Go::Logs { of, q: q.clone(), history: from_engine } });
            n += 1;
        }
    }
    if q.is_empty() {
        // Nothing typed: recent projects and the pages.
        out.retain(|h| matches!(h.kind, "Project" | "Group" | "Page"));
    }
    out.sort_by_key(|h| std::cmp::Reverse(h.score));
    out.truncate(60);
    out
}

/// Search everywhere's own state while it is open.
#[derive(Default)]
pub struct Palette {
    pub q: String,
    pub sel: usize,
    focus: bool,
    /// The query the log search last asked for and since when the typing paused.
    asked: String,
    typed: (String, f64),
}

impl App {
    pub fn open_palette(&mut self) {
        self.palette = Some(Palette { focus: true, ..Default::default() });
    }
}

/// What the window holds that the palette looks through; asks (off the frame) for the key names of every project and
/// for a log search when the query has settled.
fn sources(app: &mut App, q: &str, time: f64) -> Sources {
    let st = app.st();
    let mut src = Sources::default();
    // Key names: the same answers the Keys tab shows (`env:<project>:<env>`), asked for each project's running (or
    // first) environment. Names only: the engine never sends a value there.
    for p in st.projects.iter().take(60) {
        let env = if p.run_env.is_empty() { p.envs.first().map_or("dev".to_string(), |e| e.0.clone()) } else { p.run_env.clone() };
        let k = format!("env:{}:{env}", p.id);
        if let Some(v) = app.fetch(&k, &format!("/api/projects/{}/env?env={}", enc(&p.id), enc(&env)), Duration::from_secs(60)) {
            let names = names_of(&v);
            if !names.is_empty() {
                src.keys.push((p.id.clone(), env, names));
            }
        }
    }
    // And every environment's names the Keys tabs fetched already.
    for k in keys_in(&app.sh.lock().unwrap().data) {
        if !src.keys.iter().any(|x| x.0 == k.0 && x.1 == k.1) {
            src.keys.push(k);
        }
    }
    let installed: Vec<&'static str> = super::packages::installed(app).iter().map(|p| p.name()).collect();
    for p in crate::packages::ALL.iter() {
        let on = installed.contains(&p.name());
        let page = p.ui().pages.first().filter(|_| on).map(|x| Page::Package(x.id));
        let summary = if on { p.summary().to_string() } else { format!("Not installed · {}", p.summary()) };
        src.packages.push((p.title().to_string(), summary, page));
    }
    src.pages.push(("Projects".into(), "list running recent".into(), Page::Projects));
    for (title, id) in super::packages::sidebar_pages(app) {
        src.pages.push((title.to_string(), String::new(), Page::Package(id)));
    }
    src.pages.push(("Settings".into(), "preferences options".into(), Page::Settings));
    src.tabs = super::packages::project_tabs(app).iter().enumerate().map(|(i, (l, _))| (l.to_string(), project::TABS.len() + i)).collect();
    {
        let g = app.sh.lock().unwrap();
        src.live = g.logs.iter().rev().take(2000).rev().cloned().collect();
        src.live_of = g.log_of.as_ref().map(|(of, _)| of.clone());
    }
    // The engine's log search (the last day, every project), once typing pauses.
    let q = q.trim().to_string();
    if let Some(p) = app.palette.as_mut() {
        if p.typed.0 != q {
            p.typed = (q.clone(), time);
        }
        if q.chars().count() >= 3 && time - p.typed.1 >= 0.3 && p.asked != q {
            let old = std::mem::replace(&mut p.asked, q.clone());
            app.sh.lock().unwrap().data.remove(&format!("palette-logs:{old}"));
        }
    }
    let asked = app.palette.as_ref().map(|p| p.asked.clone()).unwrap_or_default();
    if !asked.is_empty() && q.starts_with(&asked) {
        let path = format!("/api/logs?q={}&since=1d&limit=20", enc(&asked));
        if let Some(v) = app.fetch(&format!("palette-logs:{asked}"), &path, Duration::from_secs(3600)) {
            src.found = super::logq::parse_lines(&v).into_iter().filter(|l| l.text.to_lowercase().contains(&q.to_lowercase())).collect();
        }
    }
    src
}

fn names_of(v: &Value) -> Vec<String> {
    v["names"].as_array().map(|a| a.iter().filter_map(|k| k["name"].as_str().or(k.as_str()).map(String::from)).collect()).unwrap_or_default()
}

/// Goes where a result points.
pub fn go(app: &mut App, to: Go) {
    match to {
        Go::Project(id) => app.open_project(&id, 0),
        Go::Group(id) => app.open_group(&id),
        Go::Tab(id, tab) => app.open_project(&id, tab),
        Go::Service(id, svc) => {
            *app.field(&format!("logs.svc:{id}")) = svc;
            app.open_project(&id, 1);
        }
        Go::Env(id, env) => {
            *app.field(&format!("keys.env:{id}")) = env;
            app.open_project(&id, 2);
        }
        Go::Key(id, env, name) => {
            *app.field(&format!("keys.env:{id}")) = env;
            *app.field(&format!("keys.find:{id}")) = name;
            app.open_project(&id, 2);
        }
        Go::Page(p) => app.page = p,
        Go::Setting(title) => {
            app.page = Page::Settings;
            jump_to(&title);
        }
        Go::Logs { of, q, history } => {
            let (key, group) = match of.strip_prefix(super::GROUP_LOGS) {
                Some(g) => (format!("glogs:{g}"), Some(g.to_string())),
                None => (format!("logs:{of}"), None),
            };
            let mut query = super::logq::Query::load(app, &key);
            query.text = q;
            query.regex = false;
            query.history = history;
            query.store(app, &key);
            match group {
                Some(g) => app.open_group(&g),
                None => app.open_project(&of, 1),
            }
        }
    }
}

/// Search everywhere, when open: a field and the results; arrows pick, Enter goes, Esc closes.
pub fn show(app: &mut App, ctx: &egui::Context) {
    if app.palette.is_none() {
        return;
    }
    let t = tok();
    let time = ctx.input(|i| i.time);
    let q = app.palette.as_ref().map(|p| p.q.clone()).unwrap_or_default();
    let src = sources(app, &q, time);
    let list = hits(&app.st(), &src, &q);
    let (down, up, enter) = ctx.input_mut(|i| {
        (i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown), i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp), i.consume_key(egui::Modifiers::NONE, egui::Key::Enter))
    });
    let Some(pal) = app.palette.as_mut() else { return };
    if down {
        pal.sel = (pal.sel + 1).min(list.len().saturating_sub(1));
    }
    if up {
        pal.sel = pal.sel.saturating_sub(1);
    }
    pal.sel = pal.sel.min(list.len().saturating_sub(1));
    let mut pick: Option<Go> = enter.then(|| list.get(pal.sel).map(|h| h.go.clone())).flatten();
    let id = Id::unique("palette");
    let a = modal_motion(ctx, id, motion::POP);
    let screen = ctx.content_rect();
    let m = egui::Modal::new(id).backdrop_color(egui::Color32::TRANSPARENT).frame(modal_frame().inner_margin(egui::Margin::same(14))).show(ctx, |ui| {
        ui.multiply_opacity(a);
        let w = (screen.width() - 120.0).clamp(360.0, 640.0);
        ui.set_width(w);
        let Some(pal) = app.palette.as_mut() else { return };
        let before = pal.q.clone();
        search_input(ui, &mut pal.q, "Search projects, apps, keys, packages, settings, logs…", w, &mut pal.focus);
        if pal.q != before {
            pal.sel = 0;
        }
        ui.add_space(8.0);
        if list.is_empty() {
            ui.add_space(18.0);
            ui.vertical_centered(|ui| ui.label(rt(if q.trim().is_empty() { "Type to search." } else { "Nothing matches." }, Type::Body, t.text3)));
            ui.add_space(18.0);
            return;
        }
        let sel = pal.sel;
        let max_h = (screen.height() * 0.6).clamp(200.0, 460.0);
        egui::ScrollArea::vertical().max_height(max_h).auto_shrink([false, true]).show(ui, |ui| {
            for (i, h) in list.iter().enumerate() {
                let row = list_row(ui, Id::unique(("palette-row", i)), if h.sub.is_empty() { 34.0 } else { 46.0 }, i == sel, None);
                if i == sel && (up || down) {
                    ui.scroll_to_rect(row.rect, None);
                }
                let p = ui.painter();
                let x = row.rect.left() + 14.0;
                let room = row.rect.width() - 120.0;
                let mono = h.kind == "Log" || h.kind == "Key";
                let f = if mono { egui::FontId::monospace(12.5) } else { font(Type::Name) };
                if h.sub.is_empty() {
                    super::text::put(p, pos2(x, row.rect.center().y), egui::Align2::LEFT_CENTER, &h.title, f, t.text1, room);
                } else {
                    super::text::put(p, pos2(x, row.rect.top() + 14.0), egui::Align2::LEFT_CENTER, &h.title, f, t.text1, room);
                    super::text::put(p, pos2(x, row.rect.bottom() - 13.0), egui::Align2::LEFT_CENTER, &h.sub, regular(12.0), t.text2, room);
                }
                let g = p.layout_no_wrap(h.kind.to_string(), regular(11.5), t.text3);
                p.galley(pos2(row.rect.right() - 12.0 - g.size().x, row.rect.center().y - g.size().y / 2.0), g, t.text3);
                if row.resp.clicked() {
                    pick = Some(h.go.clone());
                }
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(rt("↑ ↓ to pick · Enter to open · Esc to close · key values are never searched", Type::Caption, t.text3));
        });
    });
    if let Some(to) = pick {
        app.palette = None;
        go(app, to);
    } else if m.should_close() {
        app.palette = None;
    }
}

/// Key names the palette has already: `env:<project>:<env>` answers (for tests and callers with a data map).
pub fn keys_in(data: &HashMap<String, Value>) -> Vec<(String, String, Vec<String>)> {
    let mut out: Vec<(String, String, Vec<String>)> = data
        .iter()
        .filter_map(|(k, v)| {
            let rest = k.strip_prefix("env:")?;
            let (pid, env) = rest.rsplit_once(':')?;
            let names = names_of(v);
            (!names.is_empty()).then(|| (pid.to_string(), env.to_string(), names))
        })
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::{Grp, Proj, Svc};

    fn st() -> St {
        let svc = |n: &str| Svc { name: n.into(), state: "running".into(), command: format!("npm run {n}"), ..Default::default() };
        St {
            projects: vec![
                Proj { id: "shop".into(), name: "shop".into(), path: "/p/shop".into(), stack: "node".into(), last: 5, envs: vec![("dev".into(), "Development".into()), ("qa".into(), "QA".into())], services: vec![svc("web"), svc("api")], ..Default::default() },
                Proj { id: "netify".into(), name: "netify".into(), last: 9, ..Default::default() },
            ],
            groups: vec![Grp { id: "storefront".into(), name: "storefront".into(), members: vec!["shop".into(), "netify".into()], ..Default::default() }],
            ..Default::default()
        }
    }

    #[test]
    fn names_score_by_how_well_they_match() {
        assert_eq!(score("shop", "shop"), Some(100));
        assert!(score("sh", "shop").unwrap() > score("op", "shop").unwrap());
        assert!(score("api", "shop › api").unwrap() > score("hop", "shop").unwrap(), "a word's start beats the middle of one");
        assert!(score("nfy", "netify").is_some());
        assert!(score("xyz", "netify").is_none());
        assert!(hit("shop node", &["shop", "node · ~/p"]) && !hit("shop rust", &["shop", "node"]) && hit("", &[]));
    }

    #[test]
    fn search_everywhere_finds_every_kind_and_jumps_to_it() {
        let st = st();
        let mut data = HashMap::new();
        data.insert("env:shop:dev".to_string(), serde_json::json!({"names": [{"name": "STRIPE_KEY", "length": 32}, {"name": "DATABASE_URL", "length": 60}]}));
        data.insert("shares".to_string(), serde_json::json!({}));
        let src = Sources {
            keys: keys_in(&data),
            packages: vec![("Databases".into(), "Postgres and friends".into(), Some(Page::Package("databases")))],
            pages: vec![("Projects".into(), String::new(), Page::Projects)],
            tabs: vec![("Sharing".into(), 3)],
            live: vec![LogLine { ts: 1, project: "shop".into(), service: "api".into(), level: "error".into(), text: "Error: payment timeout".into() }],
            live_of: Some("shop".into()),
            found: vec![LogLine { ts: 0, project: "netify".into(), service: "web".into(), level: "info".into(), text: "payment page served".into() }],
        };
        let first = |q: &str| hits(&st, &src, q).into_iter().next().map(|h| (h.kind, h.go)).unwrap();
        assert_eq!(first("shop"), ("Project", Go::Project("shop".into())));
        assert_eq!(first("storefront"), ("Group", Go::Group("storefront".into())));
        assert_eq!(first("stripe"), ("Key", Go::Key("shop".into(), "dev".into(), "STRIPE_KEY".into())));
        assert_eq!(first("qa"), ("Environment", Go::Env("shop".into(), "qa".into())));
        assert_eq!(first("shop api"), ("App", Go::Service("shop".into(), "api".into())));
        assert_eq!(first("databases"), ("Package", Go::Page(Page::Package("databases"))));
        assert_eq!(first("theme"), ("Setting", Go::Setting("Look".into())));
        assert_eq!(first("timezone"), ("Setting", Go::Setting("General".into())));
        assert_eq!(first("shop sharing"), ("Tab", Go::Tab("shop".into(), 3)));
        assert!(hits(&st, &src, "shop").iter().all(|h| h.kind != "Tab"), "a project's name alone lists no tabs");
        assert_eq!(first("payment timeout"), ("Log", Go::Logs { of: "shop".into(), q: "payment timeout".into(), history: false }));
        let pay = hits(&st, &src, "payment");
        let logs: Vec<&Hit> = pay.iter().filter(|h| h.kind == "Log").collect();
        assert_eq!(logs.len(), 2, "the live line and the engine's");
        assert!(logs.iter().any(|h| h.go == Go::Logs { of: "netify".into(), q: "payment".into(), history: true }));
        // Nothing typed: projects (most recent first), groups and pages; no keys or logs.
        let none = hits(&st, &src, "");
        assert!(none.iter().all(|h| matches!(h.kind, "Project" | "Group" | "Page")));
        assert_eq!(none[0].go, Go::Project("netify".into()));
        // A key's VALUE is never in the sources, only its name.
        assert!(hits(&st, &src, "32").iter().all(|h| h.kind != "Key"));
    }
}
