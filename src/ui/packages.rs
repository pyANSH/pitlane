//! Packages in the window: Settings > Packages (install, uninstall, status, config, setup checklist), the sidebar
//! pages and project tabs of installed packages, and their Settings sections. What is installed comes from the
//! engine (`GET /api/packages`); what each package draws is its own (`Package::page`, `settings_ui`, `project_tab`).

use super::theme::*;
use super::{App, Call, Dialog, Lead, hairline, item};
use crate::packages::{self, Package};
use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;

/// The engine's package list (None until the first answer). Asked again every 2 s while something is on its way (a
/// package setting up, an agent on a setup, an install waiting for the engine), so the window follows it.
fn list(app: &mut App) -> Option<Value> {
    let fast = {
        let g = app.sh.lock().unwrap();
        g.busy.iter().any(|k| k.starts_with("package:") || k.starts_with("package-setup:") || k.starts_with("registry-install:")) || g.data.get("packages").is_some_and(any_on_its_way)
    };
    let every = Duration::from_secs(if fast { 2 } else { 10 });
    if fast {
        app.ctx.request_repaint_after(every);
    }
    app.fetch("packages", "/api/packages", every).filter(|v| v["packages"].is_array())
}

/// A package is setting up, or an agent works on its setup.
fn on_its_way(p: &Value) -> bool {
    p["installed"] == true && (p["status"] == "setting-up" || super::agents::ACTIVE.contains(&p["setup"]["job"]["status"].as_str().unwrap_or("")))
}

fn any_on_its_way(v: &Value) -> bool {
    v["packages"].as_array().is_some_and(|a| a.iter().any(on_its_way))
}

/// A package as the engine last showed it (None before the first answer or when it is unknown).
pub fn view_of(app: &mut App, name: &str) -> Option<Value> {
    list(app)?["packages"].as_array()?.iter().find(|p| p["name"] == name).cloned()
}

/// Sidebar pages of packages still setting up (they get a spinner).
pub fn pages_setting_up(app: &mut App) -> Vec<&'static str> {
    let Some(v) = list(app) else { return vec![] };
    let busy: Vec<String> = v["packages"].as_array().into_iter().flatten().filter(|p| on_its_way(p)).filter_map(|p| p["name"].as_str().map(String::from)).collect();
    packages::ALL.iter().filter(|p| busy.iter().any(|n| n == p.name())).flat_map(|p| p.ui().pages.iter().map(|x| x.id)).collect()
}

/// Who sets a package up and for how long: "T3 Code is setting it up · 1 min 20 s", or since when it waits.
pub fn setting_up_line(p: &Value) -> String {
    let job = &p["setup"]["job"];
    let st = job["status"].as_str().unwrap_or("");
    if super::agents::ACTIVE.contains(&st) {
        let who = super::agents::tool_label(job["tool"].as_str().unwrap_or(""));
        let what = if st == "waiting" { "waits for your answer" } else { "is setting it up" };
        return format!("{who} {what} · {}", super::agents::elapsed(job["createdAt"].as_i64().unwrap_or(0)));
    }
    match p["setup"]["at"].as_i64() {
        Some(at) => format!("Waiting for an agent or you · {}", super::agents::elapsed(at)),
        None => "Setting up".into(),
    }
}

/// The installed packages, in the registry's order. Before the engine answered: none.
pub fn installed(app: &mut App) -> Vec<&'static dyn Package> {
    let Some(v) = list(app) else { return vec![] };
    let on: Vec<String> = v["packages"].as_array().into_iter().flatten().filter(|p| p["installed"] == true).filter_map(|p| p["name"].as_str().map(String::from)).collect();
    packages::ALL.iter().copied().filter(|p| on.iter().any(|n| n == p.name())).collect()
}

/// Sidebar entries of installed packages: (title, page id).
pub fn sidebar_pages(app: &mut App) -> Vec<(&'static str, &'static str)> {
    installed(app).iter().flat_map(|p| p.ui().pages.iter().map(|x| (x.title, x.id))).collect()
}

/// Project tabs of installed packages, after the core ones: (label, package).
pub fn project_tabs(app: &mut App) -> Vec<(&'static str, &'static dyn Package)> {
    installed(app).into_iter().filter_map(|p| p.ui().project_tab.map(|t| (t, p))).collect()
}

/// A package's sidebar page.
pub fn page(app: &mut App, ui: &mut egui::Ui, id: &str) {
    match installed(app).into_iter().find(|p| p.ui().pages.iter().any(|x| x.id == id)) {
        Some(p) => p.page(id, app, ui),
        None => {
            page_title(ui, "Not installed", None);
            note(ui, "This page belongs to a package that is not installed. Settings > Packages installs it.", tok().text3);
        }
    }
}

/// A package's page or tab that is not built yet.
pub fn not_built_yet(ui: &mut egui::Ui, title: &str) {
    page_title(ui, title, None);
    empty_state(ui, icon_grid, "Coming soon", "This package is installed, but its screens are not built yet.", None);
}

/// Settings sections of installed packages (Git profiles...).
pub fn settings_sections(app: &mut App, ui: &mut egui::Ui, m: &mut Masonry) {
    for p in installed(app) {
        if p.ui().settings.is_some() {
            m.item(ui, |ui| p.settings_ui(app, ui));
        }
    }
}

fn status_tone(s: &str) -> Tone {
    match s {
        "ready" => Tone::Ok,
        "setting-up" => Tone::Accent,
        "needs-attention" => Tone::Warn,
        _ => Tone::Neutral,
    }
}

pub fn status_label(s: &str) -> &'static str {
    match s {
        "ready" => "Ready",
        "setting-up" => "Setting up…",
        "needs-attention" => "Needs attention",
        "not-set-up" => "Not set up",
        _ => "Not installed",
    }
}

/// Settings > Packages.
pub fn card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let Some(data) = list(app) else { return };
    let all = data["packages"].as_array().cloned().unwrap_or_default();
    card_fit(ui, |ui| {
        section(ui, "Packages", Some("Everything beyond the core is a package. Install what you use; agents only see the tools of installed packages."));
        // Installed (this list) or Browse (the registry on GitHub: `ui::registry`).
        let tab_id = egui::Id::unique("packages-tab");
        let mut tab = ui.data_mut(|d| *d.get_temp_mut_or(tab_id, 0usize));
        if segmented(ui, tab_id.with("seg"), &[("Built in", None), ("Browse", None)], &mut tab) {
            ui.data_mut(|d| d.insert_temp(tab_id, tab));
        }
        ui.add_space(8.0);
        if tab == 1 {
            return super::registry::browse(app, ui);
        }
        let q = super::find::filter_row(app, ui, "find.packages", "Filter packages");
        let all: Vec<&Value> = all.iter().filter(|p| super::find::hit(&q, &[p["name"].as_str().unwrap_or(""), p["title"].as_str().unwrap_or(""), p["summary"].as_str().unwrap_or("")])).collect();
        if all.is_empty() {
            ui.label(rt("No package matches.", Type::Body, t.text3));
        }
        for (i, p) in all.iter().copied().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let name = p["name"].as_str().unwrap_or("").to_string();
            let title = p["title"].as_str().unwrap_or("");
            let on = p["installed"] == true;
            let status = p["status"].as_str().unwrap_or("not-installed");
            let key = format!("package:{name}");
            let busy = app.busy(&key);
            let mut sub = p["summary"].as_str().unwrap_or("").to_string();
            if let Some(n) = p["needs"].as_array().filter(|a| !a.is_empty()) {
                sub.push_str(&format!(" Needs: {}.", n.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")));
            }
            let (mut install, mut remove, mut open) = (false, false, false);
            // Between Install and the engine's answer: installing; then setting up while an agent (or the person)
            // follows the setup brief; then Ready / Needs attention.
            let installing = busy && !on;
            let setting = on_its_way(p);
            if setting {
                sub = format!("{} · {sub}", setting_up_line(p));
            }
            let lead = match (installing, setting, on, status) {
                (true, ..) => "installing",
                (_, true, ..) => "starting",
                (_, _, true, "ready") => "running",
                (_, _, true, "needs-attention") => "degraded",
                _ => "stopped",
            };
            let tag = if installing { ("Installing…", Tone::Accent) } else if setting { ("Setting up…", Tone::Accent) } else { (status_label(status), status_tone(status)) };
            item(ui, Lead::Dot(lead), title, Some(tag), &sub, |ui| {
                if on {
                    remove = btn(ui, None, "Uninstall", Kind::DangerSoft, Size::Sm, !busy, false).clicked();
                    open = btn(ui, None, "Open config", Kind::Ghost, Size::Sm, !busy, false).clicked();
                } else {
                    install = btn(ui, Some(icon_plus as Icon), if busy { "Installing…" } else { "Install" }, Kind::Secondary, Size::Sm, !busy, busy).clicked();
                }
            });
            if install {
                app.act(&key, "POST", format!("/api/packages/{name}/install"), json!({}), &format!("{title} installed."), &["packages"]);
            }
            if open
                && let Some(path) = p["configPath"].as_str()
                && let Err(e) = crate::platform::open(path)
            {
                app.toast(format!("Could not open {path}: {e}"), false);
            }
            if remove {
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Uninstall {title}?"),
                    text: "Its pages and agent tools go away. Its data and config file stay, so installing it again brings them back.".into(),
                    yes: "Uninstall".into(),
                    danger: true,
                    call: Call { key: key.clone(), method: "POST", path: format!("/api/packages/{name}/uninstall"), body: json!({}), done: format!("{title} uninstalled."), refresh: vec!["packages".into()] },
                });
            }
            for x in p["problems"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
                note(ui, x, t.warn);
            }
            if on && !p["setup"].is_null() {
                let mut setup = p["setup"].clone();
                setup["lastLog"] = p["lastLog"].clone();
                setup_box(app, ui, &name, &setup);
            }
        }
    });
}

/// An open setup request: the agent on it (spinner, "Opened in T3 Code: ...", open, stop), else "Set up with T3 Code" /
/// "Set up with Claude Code" (the tools Forge can start here), "Copy brief" (the fallback, with why when no agent can
/// be started), "Check again", and the brief's checklist.
fn setup_box(app: &mut App, ui: &mut egui::Ui, name: &str, setup: &Value) {
    let t = tok();
    let job = &setup["job"];
    let st = job["status"].as_str().unwrap_or("");
    let active = super::agents::ACTIVE.contains(&st);
    let (tools, why) = if active { (vec![], None) } else { super::agents::startable(app) };
    let skey = format!("package-setup:{name}");
    let starting = app.busy(&skey);
    ui.add_space(6.0);
    callout(Tone::Accent).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            if active || starting {
                spinner(ui, 18.0, t.accent);
            }
            let head = if active {
                format!("Setting up with {}…", super::agents::tool_label(job["tool"].as_str().unwrap_or("")))
            } else if starting {
                "Starting the agent…".to_string()
            } else {
                "Needs setting up".to_string()
            };
            ui.label(rt(head, Type::Heading, t.text1));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let key = format!("package-check:{name}");
                if btn(ui, None, "Check again", Kind::Secondary, Size::Sm, !app.busy(&key), app.busy(&key)).clicked() {
                    app.act(&key, "POST", format!("/api/packages/{name}/check"), json!({}), "", &["packages"]);
                }
                let fallback = !active && tools.is_empty();
                if btn(ui, None, "Copy brief", if fallback { Kind::Secondary } else { Kind::Ghost }, Size::Sm, true, false).on_hover_text("Paste it into an agent yourself, or follow it by hand").clicked() {
                    ui.ctx().copy_text(setup["brief"].as_str().unwrap_or("").to_string());
                    app.toast("Setup brief copied.", true);
                }
            });
        });
        if job.is_object() {
            ui.add_space(2.0);
            super::agents::job_line(app, ui, job, &["packages"]);
            // The thread ended but the package isn't ready: what the agent last wrote (often a question it's waiting
            // on), so the person knows what's left instead of a "Finished" that looks done.
            if !active && !starting {
                let last = setup["lastLog"].as_str().filter(|l| !l.is_empty());
                let text = match last {
                    Some(l) => format!("The agent stopped before setup was done. Its last note: {l}"),
                    None => "The agent stopped before setup was done. Check again, or start it again below.".to_string(),
                };
                ui.add_space(4.0);
                note(ui, &text, t.warn);
            }
        }
        if !active {
            ui.add_space(4.0);
            if tools.is_empty() {
                let w = why.unwrap_or_default();
                ui.label(rt(format!("{w} Copy the brief into an agent, or tick these off yourself."), Type::Caption, t.text2));
            } else {
                let mut pick = None;
                ui.horizontal(|ui| pick = super::agents::tool_buttons(ui, &tools, if st == "failed" { "Try again with" } else { "Set up with" }, starting));
                if let Some(tool) = pick {
                    app.act(&skey, "POST", format!("/api/packages/{name}/setup/agent"), json!({"tool": tool}), &format!("Started {}.", super::agents::tool_label(tool)), &["packages"]);
                }
                ui.label(rt("Forge starts the agent with this package's brief and your own config; it saves the result with package_config_set. Or copy the brief and follow it yourself.", Type::Caption, t.text3));
            }
        }
        ui.add_space(4.0);
        for step in setup["checklist"].as_array().into_iter().flatten() {
            let done = step["done"] == true;
            ui.label(rt(format!("{}  {}", if done { "✓" } else { "○" }, step["text"].as_str().unwrap_or("")), Type::Body, if done { t.text3 } else { t.text1 }));
        }
    });
}
