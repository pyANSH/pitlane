//! The `phone` package in Settings: the phone listener's address (or why it has none), where to get the Forge
//! Android app, pairing by QR code (drawn here from `qrcodegen`; the app scans it), the paired phones with Revoke,
//! the alerts the app shows, and a test alert.

use super::theme::*;
use super::{App, Call, Dialog, Lead, ago, hairline, item};
use eframe::egui::{self, pos2, vec2};
use serde_json::{Value, json};
use std::time::Duration;

fn save(app: &mut App, values: Value, done: &str) {
    app.act("phone-config", "PUT", "/api/packages/phone/config".into(), json!({"values": values}), done, &["phone", "packages"]);
}

/// The QR code's modules (row-major, `size` x `size`), None when the text does not fit.
pub fn qr_modules(text: &str) -> Option<(usize, Vec<bool>)> {
    let q = qrcodegen::QrCode::encode_text(text, qrcodegen::QrCodeEcc::Medium).ok()?;
    let n = q.size() as usize;
    Some((n, (0..n * n).map(|i| q.get_module((i % n) as i32, (i / n) as i32)).collect()))
}

/// Draws a QR code, dark on white with its quiet zone (phones read it in either theme).
fn qr(ui: &mut egui::Ui, text: &str, side: f32) {
    let Some((n, mods)) = qr_modules(text) else { return };
    let (r, _) = ui.allocate_exact_size(vec2(side, side), egui::Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 8.0, QR_LIGHT);
    let cell = (side - 16.0) / n as f32;
    let o = r.min + vec2(8.0, 8.0);
    for (i, on) in mods.iter().enumerate() {
        if *on {
            let at = pos2(o.x + (i % n) as f32 * cell, o.y + (i / n) as f32 * cell);
            p.rect_filled(egui::Rect::from_min_size(at, vec2(cell + 0.3, cell + 0.3)), 0.0, QR_DARK);
        }
    }
}

pub fn settings(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let Some(data) = app.fetch("phone", "/api/phone", Duration::from_secs(10)) else { return };
    if let Some(v) = app.answer("phone-pair") {
        *app.field("phone.pair.url") = v["url"].as_str().unwrap_or("").to_string();
        *app.field("phone.pair.exp") = v["expiresAt"].as_i64().unwrap_or(0).to_string();
    }
    card_fit(ui, |ui| {
        section(ui, "Phone", Some("The Forge Android app: health, approvals and alerts on your phone. It only reaches Forge over Tailscale or your home network."));
        if let Some(e) = data["error"].as_str() {
            note(ui, e, t.bad);
            return;
        }
        // The listener.
        let url = data["url"].as_str().unwrap_or("").to_string();
        let net = data["network"].as_str().unwrap_or("lan");
        let mut cur = match net {
            "tailscale" => 1,
            "off" => 2,
            _ => 0,
        };
        item(ui, Lead::Dot(if url.is_empty() { "stopped" } else { "running" }), if url.is_empty() { "Not reachable" } else { "Phones reach Forge at" }, None, if url.is_empty() { data["problem"].as_str().unwrap_or("") } else { &url }, |_| {});
        tall_row(ui, |ui| {
            ui.label(rt("Network", Type::Label, t.text1));
            ui.add_space(8.0);
            if segmented(ui, egui::Id::unique("phone-net"), &[("Home network", None), ("Tailscale", None), ("Off", None)], &mut cur) {
                let v = ["lan", "tailscale", "off"][cur];
                save(app, json!({"network": v}), "");
            }
        });
        // The app.
        let apk = &data["apk"];
        let apk_name = apk["name"].as_str().unwrap_or("forge-android.apk");
        let get = match apk["url"].as_str() {
            Some(u) => format!("Install the Forge Android app first: open {u} on the phone, or install {apk_name} from Forge's release page."),
            None => format!("Install the Forge Android app first: {apk_name} from Forge's release page (dist/{apk_name} in a source build)."),
        };
        note(ui, &get, t.text2);
        hairline(ui);
        // Pairing.
        let pair_url = app.field("phone.pair.url").clone();
        let exp: i64 = app.field("phone.pair.exp").parse().unwrap_or(0);
        let live = !pair_url.is_empty() && exp > crate::store::now();
        if live {
            ui.horizontal(|ui| {
                qr(ui, &pair_url, 200.0);
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    ui.label(rt("Scan it in the Forge app", Type::Heading, t.text1));
                    ui.label(rt("Open the Forge Android app and tap Scan the QR code, then allow notifications. The code works once, for 10 minutes. Don't share it: it lets a phone see your projects and answer approvals.", Type::Body, t.text2));
                    ui.add_space(8.0);
                    if btn(ui, None, "Done", Kind::Secondary, Size::Sm, true, false).clicked() {
                        app.fields.remove("phone.pair.url");
                        app.fields.remove("phone.pair.exp");
                    }
                });
            });
            ui.ctx().request_repaint_after(Duration::from_secs(5));
        } else {
            let busy = app.busy("phone-pair");
            ui.horizontal(|ui| {
                if btn(ui, Some(icon_plus as Icon), "Pair a phone", Kind::Primary, Size::Sm, !url.is_empty() && !busy, busy).clicked() {
                    app.act("phone-pair", "POST", "/api/phone/pair".into(), json!({}), "", &[]);
                }
            });
        }
        // Paired phones.
        let devices = data["devices"].as_array().cloned().unwrap_or_default();
        if !devices.is_empty() {
            ui.add_space(6.0);
        }
        for d in &devices {
            hairline(ui);
            let id = d["id"].as_str().unwrap_or("").to_string();
            let name = d["name"].as_str().unwrap_or("Phone").to_string();
            let pin = if d["unlock"] == "pin" { "PIN set" } else { "no PIN" };
            let link = if d["watching"] == true { "connected now".to_string() } else { d["lastSeen"].as_i64().map(|t| format!("seen {}", ago(t))).unwrap_or_default() };
            let sub = format!("{link} · {pin}");
            let mut revoke = false;
            item(ui, Lead::None, &name, None, &sub, |ui| {
                revoke = btn(ui, None, "Revoke", Kind::DangerSoft, Size::Sm, true, false).clicked();
            });
            if revoke {
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Revoke {name}?"),
                    text: "It stops reaching Forge at once and gets no more alerts. Pair it again to use it.".into(),
                    yes: "Revoke".into(),
                    danger: true,
                    call: Call { key: format!("phone-revoke:{id}"), method: "DELETE", path: format!("/api/phone/devices/{}", super::enc(&id)), body: json!({}), done: format!("{name} revoked."), refresh: vec!["phone".into()] },
                });
            }
        }
        hairline(ui);
        // Alerts.
        ui.label(rt("Alerts the app shows", Type::Label, t.text1));
        let on: Vec<String> = data["alerts"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            for k in data["kinds"].as_array().into_iter().flatten().filter_map(|k| k.as_str()) {
                let mut v = on.iter().any(|x| x == k);
                let label = match k {
                    "crash" => "Crash",
                    "crash-loop" => "Crash loop",
                    "health" => "Health check failing",
                    "deploy-failed" => "Deploy failed",
                    "disk-low" => "Disk nearly full",
                    "secret-found" => "Secret found",
                    other => other,
                };
                if toggle(ui, &mut v, label).changed() {
                    let mut next: Vec<String> = on.iter().filter(|x| x.as_str() != k).cloned().collect();
                    if v {
                        next.push(k.to_string());
                    }
                    save(app, json!({"alerts": next}), "");
                }
                ui.add_space(8.0);
            }
        });
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let busy = app.busy("phone-test");
            if btn(ui, None, "Send a test alert", Kind::Secondary, Size::Sm, !devices.is_empty() && !busy, busy).clicked() {
                app.act("phone-test", "POST", "/api/phone/test".into(), json!({}), "", &["phone", "packages"]);
            }
            if let Some(r) = data["lastTest"].as_object() {
                let n = r.get("delivered").and_then(|v| v.as_u64()).unwrap_or(0);
                let text = if n > 0 { format!("Last test reached {n} phone(s).") } else { "Last test reached no phone: open the Forge app on the phone (Tailscale on).".into() };
                ui.label(rt(text, Type::Caption, if n > 0 { t.text2 } else { t.warn }));
            }
        });
        if let Some(r) = app.answer("phone-test") {
            let n = r["delivered"].as_u64().unwrap_or(0);
            app.toast(if n > 0 { format!("Test alert sent to {n} phone(s).") } else { r["problem"].as_str().unwrap_or("No phone got it.").to_string() }, n > 0);
        }
    });
}
