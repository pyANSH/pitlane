//! The `cleanup` package in the window: the Cleanup page (what could go on this computer, picked and removed after
//! one yes) and a project's Disk tab (what it takes, its own cleanup, Archive / Restore).

use super::theme::*;
use super::{App, Call, Dialog, Lead, Proj, enc, hairline, item};
use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;

fn risk_tag(r: &str) -> (&'static str, Tone) {
    match r {
        "data" => ("May hold data", Tone::Bad),
        "rebuild" => ("Made again", Tone::Warn),
        _ => ("Safe", Tone::Ok),
    }
}

fn kind_word(k: &str) -> &'static str {
    match k {
        "container" => "Stopped container",
        "image" => "Image",
        "volume" => "Volume",
        "build-cache" => "Build cache",
        "deps" => "Dependencies folder",
        "logs" => "Logs",
        _ => "Item",
    }
}

fn size(v: &Value) -> String {
    v.as_u64().map(crate::disk::gb).unwrap_or_else(|| "size unknown".into())
}

/// Which items are picked (kept per list in egui's memory): every one but `data` ones to begin with.
fn picked(ui: &egui::Ui, list: &str, it: &Value) -> bool {
    let id = egui::Id::unique(("cleanup-pick", list, it["id"].as_str().unwrap_or("")));
    ui.data_mut(|d| *d.get_temp_mut_or(id, it["risk"] != "data"))
}

fn set_picked(ui: &egui::Ui, list: &str, it: &Value, on: bool) {
    ui.data_mut(|d| d.insert_temp(egui::Id::unique(("cleanup-pick", list, it["id"].as_str().unwrap_or(""))), on));
}

/// The item list with a check box each, and one button that asks once and removes what is picked.
fn items_card(app: &mut App, ui: &mut egui::Ui, list: &str, items: &[Value], project: Option<&str>, refresh: &[&str]) {
    let t = tok();
    if items.is_empty() {
        empty_state(ui, icon_check, "Nothing to clean up", "No stopped containers, unused images or volumes, build cache or leftover dependency folders.", None);
        return;
    }
    card_fit(ui, |ui| {
        section(ui, "Could go", Some("Safe: nothing is lost. Made again: rebuilt or reinstalled on the next start. May hold data: only after a checkpoint."));
        let q = if items.len() > 5 { super::find::filter_row(app, ui, &format!("find.cleanup:{list}"), "Filter") } else { String::new() };
        let items: Vec<&Value> = items.iter().filter(|it| super::find::hit(&q, &[&super::find::strings(it)])).collect();
        for (i, it) in items.iter().copied().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let mut on = picked(ui, list, it);
            let (tag, tone) = risk_tag(it["risk"].as_str().unwrap_or(""));
            let title = format!("{} · {}", kind_word(it["kind"].as_str().unwrap_or("")), it["name"].as_str().unwrap_or(""));
            let sub = format!("{} · {}{}", size(&it["bytes"]), it["why"].as_str().unwrap_or(""), it["project"].as_str().filter(|_| project.is_none()).map(|p| format!(" · {p}")).unwrap_or_default());
            let before = on;
            item(ui, Lead::None, &title, Some((tag, tone)), &sub, |ui| {
                ui.checkbox(&mut on, "");
            });
            if on != before {
                set_picked(ui, list, it, on);
            }
        }
    });
    let chosen: Vec<&Value> = items.iter().filter(|it| picked(ui, list, it)).collect();
    let bytes: u64 = chosen.iter().filter_map(|it| it["bytes"].as_u64()).sum();
    let data = chosen.iter().filter(|it| it["risk"] == "data").count();
    ui.add_space(10.0);
    let key = format!("cleanup-run:{list}");
    ui.horizontal(|ui| {
        let label = format!("Clean up {} ({})", chosen.len(), crate::disk::gb(bytes));
        if btn(ui, None, &label, Kind::Primary, Size::Md, !chosen.is_empty() && !app.busy(&key), app.busy(&key)).clicked() {
            let ids: Vec<&str> = chosen.iter().filter_map(|it| it["id"].as_str()).collect();
            let mut text = format!("{} items, {} in all, go now.", chosen.len(), crate::disk::gb(bytes));
            if data > 0 {
                text.push_str(&format!(" {data} may hold data: each goes only after a checkpoint of it, and is kept when none can be taken."));
            }
            app.dialog = Some(Dialog::Confirm {
                title: "Clean up?".into(),
                text,
                yes: "Clean up".into(),
                danger: data > 0,
                call: Call { key: key.clone(), method: "POST", path: "/api/cleanup/run".into(), body: json!({"project": project, "items": ids}), done: "Cleaned up.".into(), refresh: refresh.iter().map(|s| s.to_string()).collect() },
            });
        }
        ui.label(rt("Asks once, then removes exactly these.", Type::Caption, t.text3));
    });
    if let Some(r) = app.answer(&key) {
        let freed = r["freed"].as_u64().unwrap_or(0);
        let skipped = r["skipped"].as_array().map(|a| a.len()).unwrap_or(0);
        let failed = r["failed"].as_array().map(|a| a.len()).unwrap_or(0);
        app.toast(format!("Freed {}{}{}", crate::disk::gb(freed), if skipped > 0 { format!(" · {skipped} kept (no checkpoint)") } else { String::new() }, if failed > 0 { format!(" · {failed} refused by Docker") } else { String::new() }), failed == 0);
    }
}

/// The Cleanup page: the whole computer.
pub fn page(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    page_title(ui, "Cleanup", Some("What takes disk and could go: Docker leftovers, dependency folders left on this computer, logs of removed projects."));
    let Some(v) = app.fetch("cleanup", "/api/cleanup", Duration::from_secs(60)) else {
        skeleton_rows(ui, 4, 48.0);
        return;
    };
    if let Some(e) = v["error"].as_str() {
        note(ui, e, t.bad);
        return;
    }
    page_scroll(ui, |ui| {
        for e in v["errors"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
            note(ui, e, t.warn);
        }
        let tot = &v["totals"];
        note(ui, &format!("{} could go · {} safe · {} made again · {} may hold data", size(&tot["bytes"]), size(&tot["none"]), size(&tot["rebuild"]), size(&tot["data"])), t.text2);
        ui.add_space(8.0);
        let items = v["items"].as_array().cloned().unwrap_or_default();
        items_card(app, ui, "all", &items, None, &["cleanup"]);
        ui.add_space(24.0);
    });
}

/// A project's Disk tab.
pub fn disk_tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    page_scroll(ui, |ui| disk_body(app, ui, p));
}

fn row_word(w: &str) -> &'static str {
    match w {
        "image" => "Dev container image",
        "container" => "Container",
        "volume" => "Volume",
        "database" => "Database",
        "worktree" => "Worktree",
        "logs" => "Logs",
        "deps" => "Dependencies on this computer",
        _ => "Other",
    }
}

fn disk_body(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let key = format!("disk:{}", p.id);
    let Some(v) = app.fetch(&key, &format!("/api/projects/{}/disk", enc(&p.id)), Duration::from_secs(30)) else {
        skeleton_rows(ui, 4, 48.0);
        return;
    };
    if let Some(e) = v["error"].as_str() {
        note(ui, e, t.bad);
        return;
    }
    for e in v["errors"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
        note(ui, e, t.warn);
    }
    let arch_key = format!("archive:{}", p.id);
    let mut m = Masonry::begin(ui, "disk");
    if !v["archived"].is_null() {
        m.wide(ui, |ui| callout(Tone::Accent).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(rt(format!("Archived {}: its containers and dependencies were removed ({} freed). Code, keys and databases are kept.", super::ago(v["archived"]["at"].as_i64().unwrap_or(0)), size(&v["archived"]["freed"])), Type::Body, t.text1));
                if btn(ui, Some(icon_play), "Restore", Kind::Primary, Size::Sm, !app.busy(&arch_key), app.busy(&arch_key)).clicked() {
                    app.act(&arch_key, "POST", format!("/api/projects/{}/restore", enc(&p.id)), json!({"start": true}), "Restoring: Forge builds what it needs and starts it.", &[&key]);
                }
            });
        }));
    }
    m.card(ui, |ui| {
        section(ui, &format!("Disk · {}", size(&v["total"])), Some("What this project takes, in Docker and on this computer."));
        let rows = v["rows"].as_array().cloned().unwrap_or_default();
        if rows.is_empty() {
            ui.label(rt("Nothing measured yet.", Type::Body, t.text2));
        }
        for (i, r) in rows.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let sub = format!("{} · {}", size(&r["bytes"]), r["note"].as_str().unwrap_or(""));
            item(ui, Lead::None, &format!("{} · {}", row_word(r["what"].as_str().unwrap_or("")), r["name"].as_str().unwrap_or("")), None, &sub, |_| {});
        }
    });
    if v["archived"].is_null() {
        m.card(ui, |ui| {
            section(ui, "Archive", Some("Not using it for a while? Forge takes a checkpoint, then removes its containers, images, dependency volumes and folders. Code, keys and databases stay; Restore builds it again."));
            if btn(ui, None, "Archive project", Kind::DangerSoft, Size::Sm, !app.busy(&arch_key), app.busy(&arch_key)).clicked() {
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Archive {}?", p.name),
                    text: "It stops, then its containers, dev container images, dependency volumes and dependency folders go. Volumes that may hold a database stay unless a checkpoint was taken. Restore brings it back with one click.".into(),
                    yes: "Archive".into(),
                    danger: true,
                    call: Call { key: arch_key.clone(), method: "POST", path: format!("/api/projects/{}/archive", enc(&p.id)), body: json!({}), done: format!("{} archived.", p.name), refresh: vec![key.clone(), "cleanup".into()] },
                });
            }
        });
    }
    let items = v["items"].as_array().cloned().unwrap_or_default();
    m.wide(ui, |ui| items_card(app, ui, &format!("p:{}", p.id), &items, Some(&p.id), &[&key, "cleanup"]));
    m.end(ui);
    ui.add_space(24.0);
}
