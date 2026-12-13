//! The `team` package in the window: the Team page (this Forge's key, join a project, import shared keys, keys that
//! expire soon) and a project's Team tab (project file, join link, share an environment's keys, expiry dates).
//! Values never show here: sharing seals them in the engine, importing puts them straight into the vault.

use super::theme::*;
use super::{App, Lead, Proj, enc, hairline, item};
use eframe::egui::{self, vec2};
use serde_json::{Value, json};
use std::time::Duration;

/// The answer of a call, kept in a field until replaced (answers come once).
fn kept(app: &mut App, key: &str) -> Value {
    let slot = format!("answer.{key}");
    if let Some(v) = app.answer(key) {
        app.fields.insert(slot.clone(), v.to_string());
    }
    app.fields.get(&slot).and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null)
}

fn forget(app: &mut App, key: &str) {
    app.fields.remove(&format!("answer.{key}"));
}

fn mono(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).font(egui::FontId::monospace(12.5)).color(tok().text1)).wrap());
}

fn expiry_rows(app: &mut App, ui: &mut egui::Ui, list: &[Value], project: Option<&str>) {
    let t = tok();
    if list.is_empty() {
        ui.label(rt("No key has an expiry date that is close.", Type::Body, t.text3));
        return;
    }
    for (i, x) in list.iter().enumerate() {
        if i > 0 {
            hairline(ui);
        }
        let days = x["days"].as_i64().unwrap_or(0);
        let (tag, tone) = if x["expired"] == true { ("Expired".to_string(), Tone::Bad) } else if days <= 14 { (format!("In {days} days"), Tone::Warn) } else { (format!("In {days} days"), Tone::Neutral) };
        let name = x["name"].as_str().unwrap_or("").to_string();
        let env = x["env"].as_str().unwrap_or("").to_string();
        let mut sub = format!("{} · {env} · {}", x["projectName"].as_str().unwrap_or(""), x["expires"].as_str().unwrap_or(""));
        if let Some(n) = x["note"].as_str() {
            sub.push_str(&format!(" · {n}"));
        }
        let mut clear = false;
        item(ui, Lead::Icon(icon_key, if x["expired"] == true { t.bad } else { t.warn }), &name, Some((&tag, tone)), &sub, |ui| {
            if project.is_some() {
                clear = button(ui, "Clear", Kind::Ghost, Size::Sm).clicked();
            }
        });
        if clear && let Some(p) = project {
            app.act("team-expiry", "PUT", "/api/team/expiry".into(), json!({"projectId": p, "env": env, "name": name, "expires": null}), "Expiry date cleared.", &[&format!("team:{p}"), "team"]);
        }
    }
}

/// The Team page.
pub fn page(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    page_title(ui, "Team", Some("Join a teammate's project with one link and share keys without sending them over chat."));
    let Some(data) = app.fetch("team", "/api/team", Duration::from_secs(30)) else {
        skeleton_rows(ui, 4, 48.0);
        return;
    };
    page_scroll(ui, |ui| {
        let mut m = Masonry::begin(ui, "team");
        m.card(ui, |ui| {
            section(ui, "This Forge's key", Some("Teammates seal keys to it. Only this Forge can open what is sealed to it. Compare the fingerprint out loud."));
            let id = &data["identity"];
            if let Some(e) = id["error"].as_str() {
                note(ui, e, t.bad);
            } else {
                let key = id["publicKey"].as_str().unwrap_or("").to_string();
                mono(ui, &key);
                ui.horizontal(|ui| {
                    ui.label(rt(format!("Fingerprint {}", id["fingerprint"].as_str().unwrap_or("")), Type::Caption, t.text2));
                    if button(ui, "Copy key", Kind::Ghost, Size::Sm).clicked() {
                        ui.ctx().copy_text(key.clone());
                        app.toast("Key copied: send it to the teammate who shares keys with you.", true);
                    }
                });
            }
        });
        m.card(ui, |ui| {
            section(ui, "Join a project", Some("Paste the forge://join/ link a teammate sent. Forge clones the repo with the right git profile, sets it up from its project file and asks only for the keys you don't have."));
            let busy = app.busy("team-join");
            ui.horizontal(|ui| {
                text_input(ui, app.field("team.join.link"), "forge://join/...", (ui.available_width() - 110.0).max(120.0));
                if btn(ui, None, "Join", Kind::Primary, Size::Md, !busy && !app.field("team.join.link").trim().is_empty(), busy).clicked() {
                    let link = app.field("team.join.link").trim().to_string();
                    forget(app, "team-join");
                    app.act("team-join", "POST", "/api/team/join".into(), json!({"link": link}), "Joined.", &["team"]);
                }
            });
            let r = kept(app, "team-join");
            if let Some(id) = r["project"].as_str() {
                let id = id.to_string();
                ui.add_space(6.0);
                ui.label(rt(format!("{} is in Forge{}.", r["name"].as_str().unwrap_or(""), r["from"].as_str().map(|f| format!(", from {f}")).unwrap_or_default()), Type::Body, t.text1));
                for w in r["warnings"].as_array().into_iter().flatten().filter_map(|w| w.as_str()) {
                    note(ui, w, t.warn);
                }
                let asked = r["applied"]["asked"].as_array().map(|a| a.len()).unwrap_or(0);
                if asked > 0 {
                    ui.label(rt(format!("Forge needs {asked} key(s) from you or a teammate: open the project to add them."), Type::Caption, t.text2));
                }
                if button(ui, "Open the project", Kind::Secondary, Size::Sm).clicked() {
                    app.open_project(&id, 0);
                }
            }
        });
        m.item(ui, |ui| import_card(app, ui));
        m.card(ui, |ui| {
            section(ui, "Keys that expire soon", Some(&format!("Forge warns {} days before a key's expiry date. Set dates on a project's Team tab.", data["warnDays"].as_i64().unwrap_or(14))));
            let list = data["expiring"].as_array().cloned().unwrap_or_default();
            expiry_rows(app, ui, &list, None);
        });
        m.end(ui);
        ui.add_space(24.0);
    });
}

fn import_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    card_fit(ui, |ui| {
        section(ui, "Import shared keys", Some("Paste the forge-keys: text a teammate sent. Forge opens it with this Forge's key and puts the values in the vault; you see only the names."));
        ui.add(egui::TextEdit::multiline(app.field("team.import.blob")).font(egui::FontId::monospace(12.0)).hint_text("forge-keys:...").desired_width(f32::INFINITY).desired_rows(3).margin(vec2(10.0, 8.0)));
        let busy = app.busy("team-open");
        if btn(ui, None, "Open", Kind::Secondary, Size::Sm, !busy && !app.field("team.import.blob").trim().is_empty(), busy).clicked() {
            let blob = app.field("team.import.blob").trim().to_string();
            forget(app, "team-open");
            app.act("team-open", "POST", "/api/team/keys/open".into(), json!({"blob": blob}), "", &[]);
        }
        let r = kept(app, "team-open");
        if r["names"].is_array() {
            let h = &r["header"];
            ui.add_space(6.0);
            let names: Vec<&str> = r["names"].as_array().into_iter().flatten().filter_map(|n| n.as_str()).collect();
            ui.label(rt(format!("From {} · {} · {}: {}", h["from"].as_str().unwrap_or("?"), h["project"].as_str().unwrap_or("?"), h["env"].as_str().unwrap_or("?"), names.join(", ")), Type::Body, t.text1));
            let st = app.st();
            if app.field("team.import.project").is_empty()
                && let Some(g) = r["project"].as_str()
            {
                *app.field("team.import.project") = g.to_string();
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(rt("Into", Type::Label, t.text2));
                for p in &st.projects {
                    let on = app.field("team.import.project") == &p.id;
                    if btn(ui, None, &p.name, if on { Kind::Primary } else { Kind::Secondary }, Size::Sm, true, false).clicked() {
                        *app.field("team.import.project") = p.id.clone();
                    }
                }
            });
            let pid = app.field("team.import.project").clone();
            let busy = app.busy("team-import");
            if btn(ui, None, &format!("Import {} key(s)", names.len()), Kind::Primary, Size::Sm, !pid.is_empty() && !busy, busy).clicked() {
                let blob = app.field("team.import.blob").trim().to_string();
                app.act("team-import", "POST", "/api/team/keys/import".into(), json!({"blob": blob, "projectId": pid}), "Keys imported into the vault.", &["team", &format!("team:{pid}")]);
                app.fields.remove("team.import.blob");
                forget(app, "team-open");
            }
        }
    });
}

/// A project's Team tab.
pub fn project_tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    page_scroll(ui, |ui| tab(app, ui, p));
}

fn tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let key = format!("team:{}", p.id);
    let Some(data) = app.fetch(&key, &format!("/api/projects/{}/team", enc(&p.id)), Duration::from_secs(15)) else {
        skeleton_rows(ui, 4, 48.0);
        return;
    };
    if let Some(e) = data["error"].as_str() {
        note(ui, e, t.bad);
        return;
    }
    let f = &data["file"];
    let mut m = Masonry::begin(ui, "team-tab");
    m.card(ui, |ui| {
        section(ui, "Project file", Some("Services, databases, key names and base branches in the repo, so a teammate's Forge runs it in one click. Names only, never values. Commit it."));
        let (tag, tone) = match (f["exists"] == true, f["upToDate"] == true, f["problem"].is_string()) {
            (false, ..) => ("Not written", Tone::Neutral),
            (_, _, true) => ("Has a problem", Tone::Bad),
            (_, true, _) => ("Up to date", Tone::Ok),
            _ => ("Differs from Forge", Tone::Warn),
        };
        let path = f["path"].as_str().unwrap_or("").to_string();
        let (mut write, mut apply) = (false, false);
        let busy = app.busy("team-file");
        item(ui, Lead::Icon(icon_folder, t.text2), ".forge/project.yml", Some((tag, tone)), &super::tilde(&path), |ui| {
            write = btn(ui, None, if f["exists"] == true { "Write again" } else { "Write it" }, Kind::Secondary, Size::Sm, !busy, busy).clicked();
            if f["exists"] == true {
                apply = btn(ui, None, "Read it", Kind::Ghost, Size::Sm, !busy, false).on_hover_text("Add the services it lists and ask for the keys you don't have").clicked();
            }
        });
        if let Some(x) = f["problem"].as_str() {
            note(ui, x, t.bad);
        }
        if let Some(m) = f["missing"].as_object().filter(|m| !m.is_empty()) {
            let parts: Vec<String> = m.iter().map(|(env, names)| format!("{env}: {}", names.as_array().into_iter().flatten().filter_map(|n| n.as_str()).collect::<Vec<_>>().join(", "))).collect();
            note(ui, &format!("Keys the file lists that this Forge doesn't have: {}", parts.join("; ")), t.warn);
        }
        if write {
            app.act("team-file", "POST", format!("/api/projects/{}/team/project-file", enc(&p.id)), json!({}), "Project file written: commit it.", &[&key]);
        }
        if apply {
            app.act("team-file", "POST", format!("/api/projects/{}/team/apply", enc(&p.id)), json!({}), "Project file read.", &[&key]);
        }
    });
    m.card(ui, |ui| {
        section(ui, "Join link", Some("Send it to a teammate: their Forge clones the repo and sets the project up."));
        match data["link"].as_str() {
            Some(l) => {
                mono(ui, l);
                if button(ui, "Copy link", Kind::Ghost, Size::Sm).clicked() {
                    ui.ctx().copy_text(l.to_string());
                    app.toast("Join link copied.", true);
                }
            }
            None => note(ui, data["linkProblem"].as_str().unwrap_or("No link yet."), t.text3),
        }
    });
    m.item(ui, |ui| share_card(app, ui, p, &data));
    m.card(ui, |ui| {
        section(ui, "Expiry dates", Some("Give a key the date it runs out: Forge warns before it does."));
        let list = data["expiries"].as_array().cloned().unwrap_or_default();
        expiry_rows(app, ui, &list, Some(&p.id));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            text_input(ui, app.field("team.exp.name"), "KEY_NAME", 180.0);
            text_input(ui, app.field("team.exp.env"), data["runsIn"].as_str().unwrap_or("dev"), 90.0);
            text_input(ui, app.field("team.exp.date"), "YYYY-MM-DD", 120.0);
            let busy = app.busy("team-expiry");
            if btn(ui, None, "Set", Kind::Secondary, Size::Sm, !busy, busy).clicked() {
                let env = Some(app.field("team.exp.env").trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| data["runsIn"].as_str().unwrap_or("dev").to_string());
                let body = json!({"projectId": p.id, "env": env, "name": app.field("team.exp.name").trim(), "expires": app.field("team.exp.date").trim()});
                app.act("team-expiry", "PUT", "/api/team/expiry".into(), body, "Expiry date set.", &[&key, "team"]);
            }
        });
    });
    m.end(ui);
}

fn share_card(app: &mut App, ui: &mut egui::Ui, p: &Proj, data: &Value) {
    let t = tok();
    card_fit(ui, |ui| {
        section(ui, "Share keys with a teammate", Some("Seal an environment's keys to your teammate's Forge key (from their Team page). Only their Forge can open it, so it is safe to send over chat or email."));
        let envs: Vec<(String, usize)> = data["envs"].as_array().into_iter().flatten().map(|e| (e["slug"].as_str().unwrap_or("").to_string(), e["names"].as_array().map(|a| a.len()).unwrap_or(0))).filter(|(_, n)| *n > 0).collect();
        if envs.is_empty() {
            ui.label(rt("This project has no keys in the vault yet.", Type::Body, t.text3));
            return;
        }
        let fk = format!("team.share.env:{}", p.id);
        if app.field(&fk).is_empty() {
            *app.field(&fk) = envs.iter().find(|(s, _)| *s == p.run_env).unwrap_or(&envs[0]).0.clone();
        }
        ui.horizontal_wrapped(|ui| {
            for (slug, n) in &envs {
                let on = app.field(&fk) == slug;
                if btn(ui, None, &format!("{} ({n})", p.env_name(slug)), if on { Kind::Primary } else { Kind::Secondary }, Size::Sm, true, false).clicked() {
                    *app.field(&fk) = slug.clone();
                }
            }
        });
        ui.add_space(6.0);
        let busy = app.busy("team-share");
        ui.horizontal(|ui| {
            text_input(ui, app.field("team.share.to"), "Teammate's Forge key", (ui.available_width() - 110.0).max(120.0));
            if btn(ui, None, "Seal", Kind::Primary, Size::Md, !busy && !app.field("team.share.to").trim().is_empty(), busy).clicked() {
                let body = json!({"env": app.field(&fk).clone(), "to": app.field("team.share.to").trim()});
                forget(app, "team-share");
                app.act("team-share", "POST", format!("/api/projects/{}/team/share", enc(&p.id)), body, "", &[]);
            }
        });
        let r = kept(app, "team-share");
        if let Some(blob) = r["blob"].as_str() {
            ui.add_space(6.0);
            let names: Vec<&str> = r["names"].as_array().into_iter().flatten().filter_map(|n| n.as_str()).collect();
            ui.label(rt(format!("Sealed for {}: {}", r["to"].as_str().unwrap_or(""), names.join(", ")), Type::Caption, t.text2));
            let mut shown = blob.to_string();
            ui.add(egui::TextEdit::multiline(&mut shown).font(egui::FontId::monospace(11.5)).desired_width(f32::INFINITY).desired_rows(3).interactive(false));
            if button(ui, "Copy", Kind::Secondary, Size::Sm).clicked() {
                ui.ctx().copy_text(blob.to_string());
                app.toast("Copied: send it to your teammate.", true);
            }
        }
    });
}
