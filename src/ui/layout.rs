//! Layout options (PLAN-v5 §8): density, text size, which package pages the sidebar shows and in what order, and the
//! tab a project opens on. The theme stays in Settings > Look. Kept in `<data dir>/layout.json`, this window's own file
//! (read once, cached; written atomically), next to `client.json`. The welcome tour's "seen" mark lives here too.

use super::theme::*;
use super::{App, Lead, hairline, item};
use eframe::egui::{self, Id};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// The saved layout. Empty strings mean the default (comfortable, normal text, Overview).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Layout {
    /// "comfortable" | "compact".
    pub density: String,
    /// "small" | "normal" | "large" | "larger".
    pub font_size: String,
    /// Package page ids in the order the sidebar shows them (pages not named here follow, in the registry's order).
    pub sidebar_order: Vec<String>,
    /// Package page ids the sidebar leaves out.
    pub sidebar_hidden: Vec<String>,
    /// The label of the tab a project opens on ("Overview", "Logs", "Keys" or a package's tab).
    pub default_tab: String,
    /// The welcome tour was finished or skipped.
    pub tour_done: bool,
}

pub const DENSITIES: [(&str, &str); 2] = [("comfortable", "Comfortable"), ("compact", "Compact")];
pub const FONT_SIZES: [(&str, &str, f32); 4] = [("small", "Small", 0.9), ("normal", "Normal", 1.0), ("large", "Large", 1.12), ("larger", "Larger", 1.25)];

impl Layout {
    pub fn compact(&self) -> bool {
        self.density == "compact"
    }

    /// The window's zoom for the text size (everything scales with it, so nothing is cut).
    pub fn zoom(&self) -> f32 {
        FONT_SIZES.iter().find(|f| f.0 == self.font_size).map(|f| f.2).unwrap_or(1.0)
    }
}

pub fn path() -> PathBuf {
    crate::platform::data_dir().join("layout.json")
}

/// The layout in a file; a missing or broken file is the default.
pub fn load_from(p: &Path) -> Layout {
    std::fs::read(p).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

pub fn save_to(p: &Path, l: &Layout) -> Result<(), String> {
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    let tmp = p.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(l).unwrap_or_default()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, p).map_err(|e| e.to_string())
}

static CUR: Mutex<Option<Layout>> = Mutex::new(None);
static COMPACT: AtomicBool = AtomicBool::new(false);
/// The zoom last given to the window (None: not yet), so Ctrl +/- stays the person's until the setting changes.
static APPLIED: Mutex<Option<f32>> = Mutex::new(None);

/// The current layout (read from disk once; tests and screenshots always get the default).
pub fn get() -> Layout {
    let mut g = CUR.lock().unwrap();
    if g.is_none() {
        let l = if cfg!(test) { Layout::default() } else { load_from(&path()) };
        COMPACT.store(l.compact(), Ordering::Relaxed);
        *g = Some(l);
    }
    g.clone().unwrap_or_default()
}

/// Changes the layout and saves it (tests keep it in memory only).
pub fn set(f: impl FnOnce(&mut Layout)) {
    let mut l = get();
    f(&mut l);
    COMPACT.store(l.compact(), Ordering::Relaxed);
    if !cfg!(test) {
        let _ = save_to(&path(), &l);
    }
    *CUR.lock().unwrap() = Some(l);
}

/// Compact density: smaller rows and card margins (`item`, `theme::card`). A cheap read for every frame.
pub fn compact() -> bool {
    COMPACT.load(Ordering::Relaxed)
}

/// At the start of a frame: the text size as the window's zoom, given once and again only when the setting changes.
pub fn apply(ctx: &egui::Context) {
    if cfg!(test) {
        return;
    }
    let want = get().zoom();
    let mut g = APPLIED.lock().unwrap();
    if *g != Some(want) {
        ctx.set_zoom_factor(want);
        *g = Some(want);
    }
}

/// The sidebar's package pages in the saved order, without the hidden ones. Pages the order doesn't name (installed
/// later) come after, in the order given, shown.
pub fn arrange<T: Copy>(pages: &[(T, &'static str)], order: &[String], hidden: &[String]) -> Vec<(T, &'static str)> {
    ordered(pages, order).into_iter().filter(|(_, id)| !hidden.iter().any(|h| h == id)).collect()
}

/// Every page, in the saved order (hidden ones too: Settings lists them with their switch).
pub fn ordered<T: Copy>(pages: &[(T, &'static str)], order: &[String]) -> Vec<(T, &'static str)> {
    let mut v: Vec<(usize, (T, &'static str))> = pages.iter().enumerate().map(|(i, p)| (order.iter().position(|o| o == p.1).unwrap_or(order.len() + i), *p)).collect();
    v.sort_by_key(|x| x.0);
    v.into_iter().map(|x| x.1).collect()
}

/// The sidebar's package pages as the person arranged them.
pub fn sidebar(pages: Vec<(&'static str, &'static str)>) -> Vec<(&'static str, &'static str)> {
    let l = get();
    arrange(&pages, &l.sidebar_order, &l.sidebar_hidden)
}

/// The tab to open: an explicit one stays; 0 (a plain open) is the person's default tab, when it is there.
pub fn open_tab(requested: usize, default: &str, labels: &[&str]) -> usize {
    if requested != 0 {
        return requested;
    }
    labels.iter().position(|l| *l == default).unwrap_or(0)
}

/// The tab labels of a project: the core ones, then installed packages' tabs.
fn tab_labels(app: &mut App) -> Vec<&'static str> {
    let mut v: Vec<&'static str> = super::project::TABS.to_vec();
    v.extend(super::packages::project_tabs(app).into_iter().map(|(l, _)| l));
    v
}

/// `App::open_project`'s tab.
pub fn default_tab(app: &mut App, requested: usize) -> usize {
    if requested != 0 {
        return requested;
    }
    let def = get().default_tab;
    if def.is_empty() {
        return 0;
    }
    let labels = tab_labels(app);
    open_tab(0, &def, &labels)
}

/// Moves a page one place up (`up`) or down in the saved order (the order is completed with every page first).
pub fn moved(all: &[&'static str], order: &[String], id: &str, up: bool) -> Vec<String> {
    let pairs: Vec<((), &'static str)> = all.iter().map(|x| ((), *x)).collect();
    let mut v: Vec<String> = ordered(&pairs, order).into_iter().map(|(_, id)| id.to_string()).collect();
    if let Some(i) = v.iter().position(|x| x == id) {
        let j = if up { i.checked_sub(1) } else { (i + 1 < v.len()).then_some(i + 1) };
        if let Some(j) = j {
            v.swap(i, j);
        }
    }
    v
}

/// Settings > Layout.
pub fn card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let l = get();
    let pages = super::packages::sidebar_pages(app);
    let labels = tab_labels(app);
    card_fit(ui, |ui| {
        section(ui, "Layout", Some("How roomy the window is, how big its text is, which pages the sidebar shows and which tab a project opens on."));
        let row = |ui: &mut egui::Ui, label: &str, add: &mut dyn FnMut(&mut egui::Ui)| {
            ui.horizontal(|ui| {
                ui.add_sized([150.0, 32.0], egui::Label::new(rt(label, Type::Label, t.text1)));
                add(ui);
            });
            ui.add_space(8.0);
        };
        row(ui, "Density", &mut |ui| {
            let mut cur = DENSITIES.iter().position(|d| d.0 == l.density).unwrap_or(0);
            let items: Vec<(&str, Option<usize>)> = DENSITIES.iter().map(|d| (d.1, None)).collect();
            if segmented(ui, Id::unique("layout-density"), &items, &mut cur) {
                set(|x| x.density = DENSITIES[cur].0.to_string());
            }
        });
        row(ui, "Text size", &mut |ui| {
            let mut cur = FONT_SIZES.iter().position(|d| d.0 == l.font_size).unwrap_or(1);
            let items: Vec<(&str, Option<usize>)> = FONT_SIZES.iter().map(|d| (d.1, None)).collect();
            if segmented(ui, Id::unique("layout-font"), &items, &mut cur) {
                set(|x| x.font_size = FONT_SIZES[cur].0.to_string());
            }
        });
        row(ui, "Projects open on", &mut |ui| {
            let mut cur = labels.iter().position(|x| *x == l.default_tab).unwrap_or(0);
            let before = cur;
            // Every tab side by side while they fit; with many packages' tabs, a list (a row too wide for the card
            // would push every right-aligned button after it out of sight).
            let need: f32 = labels.iter().map(|x| ui.fonts_mut(|f| f.layout_no_wrap(x.to_string(), medium(13.0), t.text1).size().x) + 24.0).sum::<f32>() + 6.0;
            if need <= ui.available_width() {
                let items: Vec<(&str, Option<usize>)> = labels.iter().map(|x| (*x, None)).collect();
                segmented(ui, Id::unique("layout-tab"), &items, &mut cur);
            } else {
                egui::ComboBox::from_id_salt("layout-tab-list").selected_text(labels.get(cur).copied().unwrap_or("")).show_ui(ui, |ui| {
                    for (i, x) in labels.iter().enumerate() {
                        ui.selectable_value(&mut cur, i, *x);
                    }
                });
            }
            if cur != before {
                let pick = labels[cur];
                set(|x| x.default_tab = if cur == 0 { String::new() } else { pick.to_string() });
            }
        });
        hairline(ui);
        ui.add_space(6.0);
        ui.label(rt("Sidebar pages", Type::Label, t.text1));
        ui.add_space(4.0);
        if pages.is_empty() {
            note(ui, "Installed packages add pages here (Databases, Sharing...). Projects and Settings always stay.", t.text3);
        }
        let ids: Vec<&'static str> = pages.iter().map(|p| p.1).collect();
        let list = ordered(&pages, &l.sidebar_order);
        let n = list.len();
        for (i, (title, id)) in list.into_iter().enumerate() {
            let mut shown = !l.sidebar_hidden.iter().any(|h| h == id);
            let (mut up, mut down, mut flip) = (false, false, false);
            item(ui, Lead::None, title, (!shown).then_some(("Hidden", Tone::Neutral)), "", |ui| {
                down = btn(ui, None, "Down", Kind::Ghost, Size::Sm, i + 1 < n, false).clicked();
                up = btn(ui, None, "Up", Kind::Ghost, Size::Sm, i > 0, false).clicked();
                flip = toggle(ui, &mut shown, "").changed();
            });
            if up || down {
                let order = moved(&ids, &l.sidebar_order, id, up);
                set(|x| x.sidebar_order = order);
            }
            if flip {
                set(|x| {
                    x.sidebar_hidden.retain(|h| h != id);
                    if !shown {
                        x.sidebar_hidden.push(id.to_string());
                    }
                });
            }
        }
        ui.add_space(6.0);
        hairline(ui);
        let mut replay = false;
        item(ui, Lead::None, "Welcome tour", None, "The first-run walk through Forge: install, git, a first project, the vault, agents, packages.", |ui| {
            replay = btn(ui, None, "Replay", Kind::Secondary, Size::Sm, true, false).clicked();
        });
        if replay {
            super::tour::replay();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_file_round_trips_and_defaults() {
        let dir = std::env::temp_dir().join(format!("forge-layout-{}", crate::vault::random_hex(4)));
        let p = dir.join("layout.json");
        assert_eq!(load_from(&p), Layout::default(), "no file: the default");
        let l = Layout { density: "compact".into(), font_size: "large".into(), sidebar_order: vec!["sharing".into()], sidebar_hidden: vec!["databases".into()], default_tab: "Logs".into(), tour_done: true };
        save_to(&p, &l).unwrap();
        assert_eq!(load_from(&p), l);
        assert!(std::fs::read_to_string(&p).unwrap().contains("\"fontSize\": \"large\""));
        std::fs::write(&p, "{not json").unwrap();
        assert_eq!(load_from(&p), Layout::default(), "a broken file: the default");
        std::fs::write(&p, "{\"density\":\"compact\",\"newerKey\":1}").unwrap();
        assert!(load_from(&p).compact(), "unknown keys from a newer Forge are ignored");
        let d = Layout::default();
        assert!(!d.compact());
        assert_eq!(d.zoom(), 1.0);
        assert_eq!(Layout { font_size: "larger".into(), ..d.clone() }.zoom(), 1.25);
        assert_eq!(Layout { font_size: "weird".into(), ..d }.zoom(), 1.0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sidebar_order_and_hidden_pages_merge() {
        let pages = [("Databases", "databases"), ("Sharing", "sharing"), ("Team", "team"), ("Git", "git")];
        let ids = |v: Vec<(&str, &'static str)>| v.into_iter().map(|x| x.1).collect::<Vec<_>>();
        assert_eq!(ids(arrange(&pages, &[], &[])), ["databases", "sharing", "team", "git"], "nothing saved: registry order");
        let order = vec!["team".to_string(), "databases".to_string(), "gone".to_string()];
        assert_eq!(ids(arrange(&pages, &order, &[])), ["team", "databases", "sharing", "git"], "saved first, new ones after, unknown ignored");
        assert_eq!(ids(arrange(&pages, &order, &["databases".to_string()])), ["team", "sharing", "git"]);
        assert_eq!(ids(ordered(&pages, &order)).len(), 4, "Settings lists hidden ones too");
        let all = ["databases", "sharing", "team"];
        assert_eq!(moved(&all, &[], "sharing", true), ["sharing", "databases", "team"]);
        assert_eq!(moved(&all, &[], "team", false), ["databases", "sharing", "team"], "last stays last");
        assert_eq!(moved(&all, &["team".into()], "databases", true), ["databases", "team", "sharing"]);
    }

    #[test]
    fn default_tab_maps_plain_opens_only() {
        let labels = ["Overview", "Logs", "Keys", "Pipeline"];
        assert_eq!(open_tab(0, "", &labels), 0);
        assert_eq!(open_tab(0, "Logs", &labels), 1);
        assert_eq!(open_tab(0, "Pipeline", &labels), 3);
        assert_eq!(open_tab(0, "Team", &labels), 0, "a tab of a package that is gone: Overview");
        assert_eq!(open_tab(2, "Logs", &labels), 2, "an explicit tab stays");
    }
}
