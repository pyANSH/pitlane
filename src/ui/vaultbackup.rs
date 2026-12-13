//! Settings > Vault backup: every value of the vault in one file locked with a passphrase, and reading one back
//! (`vaultbackup.rs`). The passphrase is typed here and goes only to this computer's engine.

use super::App;
use super::theme::*;
use eframe::egui;
use serde_json::json;

fn secret_input(ui: &mut egui::Ui, s: &mut String, hint: &str, width: f32) -> egui::Response {
    ui.add(egui::TextEdit::singleline(s).password(true).hint_text(hint).desired_width(width).margin(egui::vec2(10.0, 7.0)).font(regular(13.5)))
}

pub fn card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    if let Some(v) = app.answer("vault-backup") {
        app.field("vault.pass").clear();
        app.toast(format!("{} values saved to {}. Keep the passphrase: without it the file can't be opened.", v["values"], v["path"].as_str().unwrap_or("")), true);
    }
    if let Some(v) = app.answer("vault-restore") {
        app.field("vault.rpass").clear();
        let skipped: Vec<&str> = v["skipped"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        let mut m = format!("{} values read in, {} already set and kept.", v["imported"], v["kept"]);
        if !skipped.is_empty() {
            m.push_str(&format!(" No project here for: {}.", skipped.join(", ")));
        }
        app.toast(m, true);
    }
    card_fit(ui, |ui| {
        let r = ui.label(rt("Vault backup", Type::Heading, t.text1));
        jump_check(&r, "Vault backup");
        ui.label(rt("Every key in Forge's vault in one file, locked with a passphrase. Keep it somewhere safe, or carry your keys to another computer.", Type::Caption, t.text2));
        ui.add_space(6.0);
        // The fields share what the card has (the restore row also holds a switch and a button).
        let fw = ((ui.available_width() - 330.0) / 2.0).clamp(130.0, 250.0);
        ui.horizontal_wrapped(|ui| {
            text_input(ui, app.field("vault.path"), "~/forge-vault.forgevault", fw);
            secret_input(ui, app.field("vault.pass"), "passphrase (12+ characters)", fw);
            let busy = app.busy("vault-backup");
            let ready = app.field("vault.pass").chars().count() >= 12 && !app.field("vault.path").trim().is_empty();
            if btn(ui, None, "Back up", Kind::Secondary, Size::Sm, ready && !busy, busy).clicked() {
                let body = json!({"path": app.field("vault.path").trim(), "passphrase": app.field("vault.pass").clone()});
                app.act("vault-backup", "POST", "/api/vault/backup".into(), body, "", &[]);
            }
        });
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            text_input(ui, app.field("vault.rpath"), "a vault backup file", fw);
            secret_input(ui, app.field("vault.rpass"), "its passphrase", fw);
            let mut over = app.field("vault.over") == "1";
            if toggle(ui, &mut over, "Replace values already set").changed() {
                *app.field("vault.over") = if over { "1".into() } else { String::new() };
            }
            let busy = app.busy("vault-restore");
            let ready = !app.field("vault.rpass").is_empty() && !app.field("vault.rpath").trim().is_empty();
            if btn(ui, None, "Restore", Kind::Secondary, Size::Sm, ready && !busy, busy).clicked() {
                let body = json!({"path": app.field("vault.rpath").trim(), "passphrase": app.field("vault.rpass").clone(), "overwrite": over});
                app.act("vault-restore", "POST", "/api/vault/restore".into(), body, "", &[]);
            }
        });
    });
}
