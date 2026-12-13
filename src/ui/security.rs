//! The `security` package in the window: the Security page (every project's last scan) and a project's Security tab
//! (its findings by severity, Ignore / Show again, Move to vault for env files, Scan now).

use super::theme::*;
use super::{App, Lead, Proj, enc, hairline, item};
use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;

fn sev_tone(s: &str) -> Tone {
    match s {
        "critical" | "high" => Tone::Bad,
        "medium" => Tone::Warn,
        _ => Tone::Neutral,
    }
}

fn sev_word(s: &str) -> &'static str {
    match s {
        "critical" => "Critical",
        "high" => "High",
        "medium" => "Medium",
        _ => "Low",
    }
}

fn check_word(c: &str) -> &'static str {
    match c {
        "secrets" => "Secret in the code",
        "history" => "Secret in git history",
        "dotenv" => "Env file",
        "config" => "Secret in a .forge config",
        "dependencies" => "Vulnerable dependency",
        "ports" => "Open port",
        "images" => "Container",
        _ => "Finding",
    }
}

/// `3 critical · 1 high` from counts; empty when none.
pub fn counts_line(c: &Value) -> String {
    ["critical", "high", "medium", "low"].iter().filter_map(|k| c[*k].as_u64().filter(|n| *n > 0).map(|n| format!("{n} {k}"))).collect::<Vec<_>>().join(" · ")
}

fn worst(c: &Value) -> Option<&'static str> {
    ["critical", "high", "medium", "low"].into_iter().find(|k| c[*k].as_u64().unwrap_or(0) > 0)
}

/// The Security page: every project, its last scan.
pub fn page(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    page_title(ui, "Security", Some("Secrets in code and history, env files outside the vault, vulnerable dependencies, open ports and containers running as root. Forge checks each project when it is added and once a day."));
    let Some(data) = app.fetch("security", "/api/security", Duration::from_secs(10)) else {
        skeleton_rows(ui, 3, 48.0);
        return;
    };
    if let Some(e) = data["error"].as_str() {
        note(ui, e, t.bad);
        return;
    }
    page_scroll(ui, |ui| {
        let projects = data["projects"].as_array().cloned().unwrap_or_default();
        if projects.is_empty() {
            empty_state(ui, icon_key, "No projects yet", "Add a project: Forge checks it right away.", None);
            return;
        }
        let total = counts_line(&data["counts"]);
        note(ui, if total.is_empty() { "Nothing open across your projects." } else { &total }, if total.is_empty() { t.ok } else { t.text2 });
        ui.add_space(8.0);
        let q = if projects.len() > 4 { super::find::filter_row(app, ui, "find.security", "Filter projects") } else { String::new() };
        let projects: Vec<Value> = projects.into_iter().filter(|p| super::find::hit(&q, &[&super::find::strings(p)])).collect();
        if projects.is_empty() {
            ui.label(rt("No project matches.", Type::Body, t.text3));
            return;
        }
        // The projects in as many cards as there are columns, top to bottom then the next column.
        let mut m = Masonry::begin(ui, "security");
        let per = projects.len().div_ceil(m.columns());
        for part in projects.chunks(per.max(1)) {
            m.card(ui, |ui| {
                for (i, p) in part.iter().enumerate() {
                    if i > 0 {
                        hairline(ui);
                    }
                    let id = p["id"].as_str().unwrap_or("").to_string();
                    let line = counts_line(&p["counts"]);
                    let sub = if p["running"] == true {
                        "Scanning…".to_string()
                    } else if p["at"].is_null() {
                        "Not checked yet".to_string()
                    } else {
                        let top = p["top"]["title"].as_str().map(|x| format!(" · {x} in {}", p["top"]["path"].as_str().unwrap_or(""))).unwrap_or_default();
                        format!("Checked {}{top}", super::ago(p["at"].as_i64().unwrap_or(0)))
                    };
                    let tag = match worst(&p["counts"]) {
                        Some(w) => Some((line.as_str(), sev_tone(w))),
                        None if !p["at"].is_null() => Some(("Clear", Tone::Ok)),
                        None => None,
                    };
                    let mut open = false;
                    item(ui, Lead::Icon(icon_key, t.text3), p["name"].as_str().unwrap_or(&id), tag, &sub, |ui| {
                        open = btn(ui, None, "Open", Kind::Secondary, Size::Sm, true, false).clicked();
                    });
                    if open {
                        let tab = super::packages::project_tabs(app).iter().position(|(l, _)| *l == "Security").map(|k| k + 3).unwrap_or(0);
                        app.open_project(&id, tab);
                    }
                }
            });
        }
        m.end(ui);
        ui.add_space(24.0);
    });
}

/// A project's Security tab.
pub fn tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    page_scroll(ui, |ui| tab_body(app, ui, p));
}

fn tab_body(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let key = format!("security:{}", p.id);
    let Some(v) = app.fetch(&key, &format!("/api/projects/{}/security", enc(&p.id)), Duration::from_secs(5)) else {
        skeleton_rows(ui, 3, 48.0);
        return;
    };
    if let Some(e) = v["error"].as_str() {
        note(ui, e, t.bad);
        return;
    }
    let running = v["running"] == true;
    let scan_key = format!("security-scan:{}", p.id);
    ui.horizontal(|ui| {
        let line = counts_line(&v["counts"]);
        let head = if running {
            "Scanning…".to_string()
        } else if v["at"].is_null() {
            "Not checked yet.".to_string()
        } else if line.is_empty() {
            format!("Nothing open · checked {}", super::ago(v["at"].as_i64().unwrap_or(0)))
        } else {
            format!("{line} · checked {}", super::ago(v["at"].as_i64().unwrap_or(0)))
        };
        ui.label(rt(head, Type::Body, t.text2));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if btn(ui, None, "Scan now", Kind::Secondary, Size::Sm, !running && !app.busy(&scan_key), running).clicked() {
                app.act(&scan_key, "POST", format!("/api/projects/{}/security/scan", enc(&p.id)), json!({}), "Scan started.", &[&key]);
            }
        });
    });
    for e in v["errors"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        note(ui, e, t.warn);
    }
    ui.add_space(8.0);
    let all = v["findings"].as_array().cloned().unwrap_or_default();
    let open: Vec<&Value> = all.iter().filter(|f| f["ignored"] != true).collect();
    let ignored: Vec<&Value> = all.iter().filter(|f| f["ignored"] == true).collect();
    if open.is_empty() && !v["at"].is_null() {
        empty_state(ui, icon_check, "Nothing open", "No secret, env file, advisory, open port or root container was found in the last scan.", None);
    }
    if !open.is_empty() {
        card_fit(ui, |ui| {
            section(ui, "Findings", Some("Most severe first. Values are never shown: only where they are."));
            let q = if open.len() > 5 { super::find::filter_row(app, ui, &format!("find.findings:{}", p.id), "Filter findings") } else { String::new() };
            let open: Vec<&&Value> = open.iter().filter(|f| super::find::hit(&q, &[&super::find::strings(f)])).collect();
            if open.is_empty() {
                ui.label(rt("No finding matches.", Type::Body, t.text3));
            }
            for (i, f) in open.iter().copied().enumerate() {
                if i > 0 {
                    hairline(ui);
                }
                finding_row(app, ui, p, f, &key, false);
            }
        });
    }
    if !ignored.is_empty() {
        ui.add_space(12.0);
        let show = ui.data_mut(|d| *d.get_temp_mut_or(egui::Id::unique(("sec-ignored", &p.id)), false));
        let mut show2 = show;
        if show_all_toggle(ui, show).clicked() {
            show2 = !show;
            ui.data_mut(|d| d.insert_temp(egui::Id::unique(("sec-ignored", &p.id)), show2));
        }
        ui.label(rt(format!("{} ignored", ignored.len()), Type::Caption, t.text3));
        if show2 {
            card_fit(ui, |ui| {
                for (i, f) in ignored.iter().enumerate() {
                    if i > 0 {
                        hairline(ui);
                    }
                    finding_row(app, ui, p, f, &key, true);
                }
            });
        }
    }
    ui.add_space(24.0);
}

fn finding_row(app: &mut App, ui: &mut egui::Ui, p: &Proj, f: &Value, key: &str, ignored: bool) {
    let sev = f["severity"].as_str().unwrap_or("low");
    let path = f["path"].as_str().unwrap_or("");
    let line = f["line"].as_u64().filter(|n| *n > 0).map(|n| format!(":{n}")).unwrap_or_default();
    let title = format!("{} · {}", check_word(f["check"].as_str().unwrap_or("")), f["title"].as_str().unwrap_or(""));
    let sub = format!("{path}{line} · {}", f["detail"].as_str().unwrap_or(""));
    let fp = f["fingerprint"].as_str().unwrap_or("").to_string();
    let (mut toggle, mut vault) = (false, false);
    item(ui, Lead::None, &title, Some((sev_word(sev), sev_tone(sev))), &sub, |ui| {
        toggle = btn(ui, None, if ignored { "Show again" } else { "Ignore" }, Kind::Ghost, Size::Sm, !app.busy(&format!("sec-ign:{fp}")), false).clicked();
        if !ignored && f["fix"] == "move-to-vault" {
            vault = btn(ui, Some(icon_key), "Move to vault", Kind::Secondary, Size::Sm, !app.busy(&format!("sec-vault:{}", p.id)), false).clicked();
        }
    });
    if toggle {
        app.act(&format!("sec-ign:{fp}"), "POST", format!("/api/projects/{}/security/ignore", enc(&p.id)), json!({"fingerprint": fp, "ignore": !ignored}), "", &[key, "security"]);
    }
    if vault {
        app.act(&format!("sec-vault:{}", p.id), "POST", format!("/api/projects/{}/security/move-to-vault", enc(&p.id)), json!({"files": [path]}), &format!("{path} is in the vault now."), &[key, "security"]);
    }
}
