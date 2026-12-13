//! The `local-domains` package in the window: a service's name instead of its port on the project page, and the
//! names in Settings, and HTTPS: the local certificate authority and how to trust it (a Trust button that runs the
//! per-user command on Windows / macOS, only on the person's click).

use super::theme::*;
use super::{App, Lead, hairline, item};
use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;

fn names(app: &mut App) -> Option<Value> {
    if !super::packages::installed(app).iter().any(|p| p.name() == crate::packages::local_domains::NAME) {
        return None;
    }
    app.fetch("local-domains", "/api/local-domains", Duration::from_secs(10))
}

/// `web.shop.localhost` (with `:port` when the proxy isn't on 80) for a service, while the proxy serves it.
pub fn name_for(app: &mut App, project: &str, service: &str) -> Option<String> {
    let v = names(app)?;
    v["names"].as_array()?.iter().find(|n| n["project"] == project && n["service"] == service).and_then(|n| n["url"].as_str()).map(|u| u.trim_start_matches("http://").trim_start_matches("https://").to_string())
}

/// Settings > Local domains.
pub fn settings(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let Some(v) = names(app) else { return };
    card_fit(ui, |ui| {
        let sub = match v["listening"].as_u64() {
            Some(80) => "Every app has a name; your browser sends *.localhost to this computer by itself.".to_string(),
            Some(p) => format!("Names are served on port {p} (this computer doesn't let Forge listen on 80)."),
            None => "The name proxy isn't listening.".to_string(),
        };
        section(ui, "Local domains", Some(&sub));
        let list = v["names"].as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            ui.label(rt("No app with a port yet.", Type::Body, t.text2));
        }
        let q = if list.len() > 5 { super::find::filter_row(app, ui, "find.domains", "Filter names") } else { String::new() };
        let list: Vec<&Value> = list.iter().filter(|n| super::find::hit(&q, &[&super::find::strings(n)])).collect();
        for (i, n) in list.iter().copied().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let url = n["url"].as_str().map(String::from);
            let mut open = false;
            item(ui, Lead::Icon(icon_globe, t.text3), n["host"].as_str().unwrap_or(""), None, &format!("{} / {} · port {}", n["project"].as_str().unwrap_or(""), n["service"].as_str().unwrap_or(""), n["port"]), |ui| {
                if url.is_some() {
                    open = button_icon(ui, icon_external, "Open", Kind::Secondary, Size::Sm).clicked();
                }
            });
            if open && let Some(u) = &url {
                app.open_web(u);
            }
        }
    });
    if v["https"] == true {
        ui.add_space(12.0);
        https(app, ui, &v);
    }
}

fn mono(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).font(egui::FontId::monospace(12.5)).color(tok().text1)).wrap());
}

/// HTTPS: the listener, the CA and how to trust it.
fn https(app: &mut App, ui: &mut egui::Ui, v: &Value) {
    let t = tok();
    let ca = &v["ca"];
    let trusted = v["trusted"] == true;
    card_fit(ui, |ui| {
        let sub = match (v["httpsListening"].as_u64(), v["httpsProblem"].as_str()) {
            (Some(443), _) => "Every name answers https:// too, with a certificate from Forge's own certificate authority.".to_string(),
            (Some(p), _) => format!("Every name answers https:// on port {p} too (this computer doesn't let Forge listen on 443)."),
            (None, Some(x)) => x.to_string(),
            (None, None) => "The HTTPS listener starts with Forge.".to_string(),
        };
        section(ui, "HTTPS", Some(&sub));
        if let Some(x) = ca["error"].as_str() {
            note(ui, x, t.bad);
            return;
        }
        let path = ca["windowsPath"].as_str().or(ca["path"].as_str()).unwrap_or("").to_string();
        item(ui, Lead::Icon(icon_globe, t.text3), "Forge's certificate authority", None, &path, |ui| {
            if button(ui, "Copy path", Kind::Ghost, Size::Sm).clicked() {
                ui.ctx().copy_text(path.clone());
            }
        });
        ui.label(rt(format!("SHA-256 {}", ca["fingerprint"].as_str().unwrap_or("")), Type::Caption, t.text3));
        ui.add_space(6.0);
        if trusted {
            note(ui, "You trusted it: addresses use https://.", t.ok);
            if btn(ui, None, "It isn't trusted any more", Kind::Ghost, Size::Sm, true, false).clicked() {
                app.act("ld-trusted", "POST", "/api/local-domains/trusted".into(), json!({"trusted": false}), "Addresses use http:// again.", &["local-domains"]);
            }
            return;
        }
        note(
            ui,
            "Browsers warn about these names until this computer trusts Forge's certificate authority. That is your step, once: it can only vouch for .localhost and .local names and private addresses, never a real website. Until then addresses stay http://.",
            t.text2,
        );
        let busy = app.busy("ld-trust");
        ui.horizontal(|ui| {
            if ca["canTrust"] == true {
                let label = format!("Trust it in {}", ca["trustsIn"].as_str().unwrap_or("this computer"));
                if btn(ui, None, &label, Kind::Primary, Size::Sm, !busy, busy).clicked() {
                    app.act("ld-trust", "POST", "/api/local-domains/trust".into(), json!({}), "Forge's certificate authority is trusted: restart the browser.", &["local-domains"]);
                }
            }
            if btn(ui, None, "I trusted it", Kind::Secondary, Size::Sm, !busy, false).clicked() {
                app.act("ld-trusted", "POST", "/api/local-domains/trusted".into(), json!({"trusted": true}), "Addresses use https:// now.", &["local-domains"]);
            }
        });
        if ca["canTrust"] == true {
            note(ui, &format!("{} asks you to confirm. Nothing runs until you click.", ca["trustsIn"].as_str().unwrap_or("Your computer")), t.text3);
        }
        for i in ca["instructions"].as_array().into_iter().flatten() {
            hairline(ui);
            let cmd = i["command"].as_str().unwrap_or("").to_string();
            item(ui, Lead::None, i["os"].as_str().unwrap_or(""), None, "", |ui| {
                if button(ui, "Copy command", Kind::Ghost, Size::Sm).clicked() {
                    ui.ctx().copy_text(cmd.clone());
                }
            });
            mono(ui, &cmd);
            for st in i["steps"].as_array().into_iter().flatten().filter_map(|s| s.as_str()) {
                ui.label(rt(st, Type::Caption, t.text3));
            }
        }
    });
}
