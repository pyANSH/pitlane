//! Settings > Packages > Browse: the package registry (packages found on GitHub, `packages::registry`). Each package
//! with its source, version and the permissions it uses, shown before it is installed; Install, Update available and
//! Installed states; Refresh; the Sources editor. A "mock registry" chip while the registry is mocked.

use super::theme::*;
use super::{App, Lead, hairline, item};
use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;

const KEY: &str = "registry";

fn data(app: &mut App) -> Option<Value> {
    app.fetch(KEY, "/api/packages/registry", Duration::from_secs(60)).filter(|v| v["packages"].is_array())
}

/// The Browse tab (inside the Packages card).
pub fn browse(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let Some(v) = data(app) else {
        note(ui, "Reading the package registry...", t.text3);
        return;
    };
    ui.horizontal(|ui| {
        ui.label(rt("Found on GitHub", Type::Heading, t.text1));
        if v["mock"] == true {
            badge(ui, "mock registry", Tone::Warn).on_hover_text("For now the registry is mocked: it lists the packages built into this Forge as if published on GitHub. FORGE_REGISTRY=github reads the real one.");
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let busy = app.busy("registry-refresh");
            if btn(ui, Some(icon_restart as Icon), "Refresh", Kind::Ghost, Size::Sm, !busy, busy).clicked() {
                app.act("registry-refresh", "POST", "/api/packages/registry/refresh".into(), json!({}), "", &[KEY, "packages"]);
            }
        });
    });
    for x in v["errors"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        note(ui, x, t.warn);
    }
    let all = v["packages"].as_array().cloned().unwrap_or_default();
    if all.is_empty() {
        note(ui, "No packages in these sources.", t.text3);
    }
    let q = if all.len() > 4 { super::find::filter_row(app, ui, "find.registry", "Filter packages") } else { String::new() };
    let all: Vec<&Value> = all.iter().filter(|p| super::find::hit(&q, &[&super::find::strings(p)])).collect();
    for (i, p) in all.iter().copied().enumerate() {
        if i > 0 {
            hairline(ui);
        }
        let name = p["name"].as_str().unwrap_or("").to_string();
        let title = p["title"].as_str().unwrap_or("");
        let state = p["state"].as_str().unwrap_or("available");
        let key = format!("registry-install:{name}");
        let busy = app.busy(&key);
        let mut sub = format!("{} · version {} · github.com/{}", p["summary"].as_str().unwrap_or(""), p["version"], p["source"].as_str().unwrap_or(""));
        if let Some(n) = p["needs"].as_array().filter(|a| !a.is_empty()) {
            sub.push_str(&format!(" · needs {}", n.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(", ")));
        }
        sub.push_str(&format!("\nUses: {}", p["permissionWords"].as_str().unwrap_or("")));
        let here = if state == "installed" { super::packages::view_of(app, &name) } else { None };
        let setting = here.as_ref().is_some_and(|h| h["status"] == "setting-up" || super::agents::ACTIVE.contains(&h["setup"]["job"]["status"].as_str().unwrap_or("")));
        if let Some(h) = here.as_ref().filter(|_| setting) {
            sub = format!("{} · {sub}", super::packages::setting_up_line(h));
        }
        let (tag, tone, lead) = match state {
            _ if busy => ("Installing…", Tone::Accent, "installing"),
            "installed" if setting => ("Setting up…", Tone::Accent, "starting"),
            "installed" => ("Installed", Tone::Ok, "running"),
            "update" => ("Update available", Tone::Accent, "starting"),
            "unsupported" => ("Not supported yet", Tone::Neutral, "stopped"),
            _ => ("Available", Tone::Neutral, "stopped"),
        };
        let mut go = false;
        item(ui, Lead::Dot(lead), title, Some((tag, tone)), &sub, |ui| match state {
            "available" => go = btn(ui, Some(icon_plus as Icon), if busy { "Installing…" } else { "Install" }, Kind::Secondary, Size::Sm, !busy, busy).clicked(),
            "update" => go = btn(ui, None, "Update", Kind::Secondary, Size::Sm, !busy, busy).clicked(),
            _ => {}
        });
        if let Some(c) = p["changelog"].as_str().filter(|c| !c.is_empty()) {
            ui.label(rt(c, Type::Caption, t.text3));
        }
        if go {
            let done = if state == "update" { format!("{title} updated.") } else { format!("{title} installed.") };
            app.act(&key, "POST", "/api/packages/registry/install".into(), json!({"name": name}), &done, &[KEY, "packages"]);
        }
    }
    ui.add_space(12.0);
    sources(app, ui, &v);
}

/// The GitHub repos searched, in order: remove one, add one (`owner/repo`).
fn sources(app: &mut App, ui: &mut egui::Ui, v: &Value) {
    let t = tok();
    section(ui, "Sources", Some("GitHub repos Forge looks in for packages, in order (a name found in an earlier one wins)."));
    let list: Vec<String> = v["sources"].as_array().into_iter().flatten().filter_map(|s| s["repo"].as_str().map(String::from)).collect();
    let save = |app: &mut App, l: Vec<String>, done: &str| app.act("registry-sources", "PUT", "/api/packages/registry/sources".into(), json!({"sources": l}), done, &[KEY]);
    let busy = app.busy("registry-sources");
    let mut remove = None;
    for (i, r) in list.iter().enumerate() {
        let url = v["sources"][i]["url"].as_str().unwrap_or("").to_string();
        item(ui, Lead::Dot("running"), &format!("github.com/{r}"), None, &url, |ui| {
            if btn(ui, None, "Remove", Kind::Ghost, Size::Sm, !busy, false).clicked() {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        let mut l = list.clone();
        l.remove(i);
        save(app, l, "Source removed.");
    }
    if list.is_empty() {
        note(ui, "No sources: nothing can be found. Add pyANSH/pitlane to get Forge's own packages.", t.warn);
    }
    ui.horizontal(|ui| {
        text_input(ui, app.field("registry.add"), "owner/repo", 220.0);
        if btn(ui, Some(icon_plus as Icon), "Add source", Kind::Secondary, Size::Sm, !busy, busy).clicked() {
            let typed = app.field("registry.add").trim().to_string();
            if crate::packages::registry::normalize_repo(&typed).is_some() {
                let mut l = list.clone();
                l.push(typed);
                app.field("registry.add").clear();
                save(app, l, "Source added.");
            } else {
                app.toast("Type a GitHub repo as owner/repo.", false);
            }
        }
    });
}
