//! The `checkpoints` package in the window: the project tab (the switch, advanced options, the list with working /
//! broken badges, go back with its preview, try again), the banner on a red project's page ("Go back to last working
//! version") and its Settings section.

use super::theme::*;
use super::{App, Lead, Proj, ago, enc, hairline, item};
use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;

fn key(p: &Proj) -> String {
    format!("cp:{}", p.id)
}

fn overview(app: &mut App, p: &Proj, every: Duration) -> Option<Value> {
    app.fetch(&key(p), &format!("/api/projects/{}/checkpoints", enc(&p.id)), every).filter(|v| v["checkpoints"].is_array())
}

fn installed(app: &mut App) -> bool {
    super::packages::installed(app).iter().any(|x| x.name() == "checkpoints")
}

pub fn status_word(s: &str) -> (&'static str, Tone) {
    match s {
        "working" => ("Working", Tone::Ok),
        "broken" => ("Broken", Tone::Bad),
        "unverified" => ("Not checked", Tone::Neutral),
        _ => ("Checking", Tone::Accent),
    }
}

fn phase_word(s: &str) -> &'static str {
    match s {
        "saving" => "Keeping how it is now",
        "stopping" => "Stopping the project",
        "files" => "Putting the files back",
        "databases" => "Putting the databases back",
        "starting" => "Starting it again",
        "checking" => "Checking that it works",
        _ => "Going back",
    }
}

/// What going back to `cid` changes, with Go back and Cancel. True when it closes.
fn preview_box(app: &mut App, ui: &mut egui::Ui, p: &Proj, cid: &str) -> bool {
    let t = tok();
    let pv = app.fetch(&format!("cp-pv:{}:{cid}", p.id), &format!("/api/projects/{}/checkpoints/{}/preview", enc(&p.id), enc(cid)), Duration::from_secs(30));
    let mut close = false;
    callout(Tone::Accent).show(ui, |ui| {
        ui.set_width(ui.available_width());
        match &pv {
            None => {
                ui.label(rt("Looking at what changes…", Type::Body, t.text2));
            }
            Some(v) if v["error"].is_string() => {
                ui.label(rt(v["error"].as_str().unwrap_or(""), Type::Body, t.bad));
            }
            Some(v) => {
                ui.label(rt("Going back changes this:", Type::Body, t.text1));
                for l in v["lines"].as_array().into_iter().flatten().filter_map(|x| x.as_str()) {
                    ui.label(rt(format!("•  {l}"), Type::Body, t.text1));
                }
                let files: Vec<&Value> = v["files"].as_array().map(|a| a.iter().take(8).collect()).unwrap_or_default();
                for f in &files {
                    ui.label(rt(format!("    {}  {}", f["status"].as_str().unwrap_or(""), f["path"].as_str().unwrap_or("")), Type::Caption, t.text2));
                }
                let more = v["fileCount"].as_u64().unwrap_or(0).saturating_sub(files.len() as u64);
                if more > 0 {
                    ui.label(rt(format!("    and {more} more"), Type::Caption, t.text3));
                }
                ui.label(rt("How it is now is kept as a checkpoint first, so nothing is lost.", Type::Caption, t.text2));
            }
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let busy = app.busy(&format!("cp-go:{}", p.id));
            let ready = pv.as_ref().is_some_and(|v| !v["error"].is_string());
            if btn(ui, None, "Go back", Kind::Primary, Size::Sm, ready && !busy, busy).clicked() {
                app.act(&format!("cp-go:{}", p.id), "POST", format!("/api/projects/{}/checkpoints/{}/go-back", enc(&p.id), enc(cid)), json!({}), "Going back…", &[&key(p)]);
                close = true;
            }
            if button(ui, "Cancel", Kind::Ghost, Size::Sm).clicked() {
                close = true;
            }
        });
    });
    close
}

/// The last go back and try again: progress, the outcome, Try again, the one before.
fn runs(app: &mut App, ui: &mut egui::Ui, p: &Proj, data: &Value) {
    let t = tok();
    if let Some(v) = app.answer(&format!("cp-try:{}", p.id)) {
        *app.field(&format!("cp.brief:{}", p.id)) = v["brief"].as_str().unwrap_or("").to_string();
    }
    let g = &data["goBack"];
    if g.is_object() {
        let done = g["done"] == true;
        let ok = g["ok"] == true;
        let tone = if !done { Tone::Warn } else if ok { Tone::Ok } else { Tone::Bad };
        callout(tone).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let r = &g["result"];
            if !done {
                ui.label(rt(format!("{}…", phase_word(g["phase"].as_str().unwrap_or(""))), Type::Body, t.text1));
                ui.ctx().request_repaint_after(Duration::from_secs(1));
                return;
            }
            if let Some(err) = r["error"].as_str() {
                ui.label(rt(format!("Going back stopped: {err}"), Type::Body, t.text1));
            } else if ok {
                ui.label(rt(format!("Back to the working version of {}.", ago(g["startedAt"].as_i64().unwrap_or(0))), Type::Body, t.text1));
            } else {
                ui.label(rt("Forge went back, but the project is still not healthy.", Type::Body, t.text1));
            }
            ui.horizontal(|ui| {
                if r["saved"].is_string() && r["error"].is_null() {
                    let busy = app.busy(&format!("cp-try:{}", p.id));
                    if btn(ui, None, "Try again", Kind::Primary, Size::Sm, !busy, busy).on_hover_text("Hands the change that broke it and the crash report to an agent, to redo in its own worktree").clicked() {
                        app.act(&format!("cp-try:{}", p.id), "POST", format!("/api/projects/{}/checkpoints/try-again", enc(&p.id)), json!({"working": r["target"], "broken": r["saved"]}), "Handed to an agent.", &[&key(p)]);
                    }
                }
                if let Some(id) = r["offer"]["id"].as_str() {
                    let label = format!("Try the one before ({})", ago(r["offer"]["at"].as_i64().unwrap_or(0)));
                    if button(ui, &label, Kind::Secondary, Size::Sm).clicked() {
                        *app.field(&format!("cp.preview:{}", p.id)) = id.to_string();
                    }
                }
            });
        });
        ui.add_space(8.0);
    }
    let brief = app.field(&format!("cp.brief:{}", p.id)).clone();
    let tr = &data["tryAgain"];
    if tr.is_object() && tr["result"].is_object() {
        callout(Tone::Accent).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(rt("Try again: the broken change and its crash report are ready for an agent, to redo in its own worktree.", Type::Body, t.text1));
            let brief = if brief.is_empty() { tr["result"]["brief"].as_str().unwrap_or("").to_string() } else { brief };
            super::agents::handoff(app, ui, &tr["result"]["job"], &brief);
        });
        ui.add_space(8.0);
    }
}

/// The banner on a red project's page: go back to the last working version.
pub fn red_banner(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    if !matches!(p.state(), "crashed" | "down") || !installed(app) {
        return;
    }
    let t = tok();
    let Some(data) = overview(app, p, Duration::from_secs(10)) else { return };
    let Some(last) = data["lastWorking"].as_object().cloned() else { return };
    let id = last.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
    let field = format!("cp.preview:{}", p.id);
    let open = !app.field(&field).is_empty();
    callout(Tone::Bad).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(rt(format!("{} isn't working. The last working version is from {}.", p.name, ago(last.get("at").and_then(|x| x.as_i64()).unwrap_or(0))), Type::Body, t.text1));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if !open && button(ui, "Go back to last working version", Kind::Primary, Size::Sm).clicked() {
                    *app.field(&field) = id.clone();
                }
            });
        });
    });
    ui.add_space(8.0);
    runs(app, ui, p, &data);
    let cid = app.field(&field).clone();
    if !cid.is_empty() && preview_box(app, ui, p, &cid) {
        app.field(&field).clear();
    }
    ui.add_space(8.0);
}

/// The project tab.
pub fn tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    page_scroll(ui, |ui| tab_body(app, ui, p));
}

fn tab_body(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let Some(data) = overview(app, p, Duration::from_secs(4)) else {
        skeleton_rows(ui, 3, 52.0);
        return;
    };
    let mut m = Masonry::begin(ui, "checkpoints");
    m.wide(ui, |ui| runs(app, ui, p, &data));
    let st = &data["settings"];
    let path = format!("/api/projects/{}/checkpoints/settings", enc(&p.id));
    m.card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(rt("Checkpoints", Type::Heading, t.text1));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let busy = app.busy(&format!("cp-take:{}", p.id));
                if btn(ui, None, "Take one now", Kind::Secondary, Size::Sm, !busy, busy).clicked() {
                    app.act(&format!("cp-take:{}", p.id), "POST", format!("/api/projects/{}/checkpoints", enc(&p.id)), json!({}), "Checkpoint taken.", &[&key(p)]);
                }
            });
        });
        let mut on = st["enabled"] == true;
        if toggle(ui, &mut on, "Keep checkpoints").changed() {
            app.act(&format!("cp-set:{}", p.id), "PUT", path.clone(), json!({"enabled": on}), if on { "Checkpoints on." } else { "Checkpoints off." }, &[&key(p)]);
        }
        ui.label(rt(
            format!(
                "Every {} minutes while files change, and before risky steps. Kept {} days. A checkpoint counts as working once the app stayed healthy {} minutes after it.",
                st["everyMinutes"], st["keepDays"], st["workingAfterMinutes"]
            ),
            Type::Caption,
            t.text2,
        ));
        let adv = format!("cp.adv:{}", p.id);
        let shown = app.field(&adv) == "1";
        if button(ui, if shown { "Hide advanced options" } else { "Advanced options" }, Kind::Ghost, Size::Sm).clicked() {
            *app.field(&adv) = if shown { String::new() } else { "1".into() };
            for (k, v) in [("every", &st["everyMinutes"]), ("keep", &st["keepDays"])] {
                *app.field(&format!("cp.{k}:{}", p.id)) = v.to_string();
            }
        }
        if shown {
            ui.horizontal(|ui| {
                ui.label(rt("Every (minutes)", Type::Body, t.text2));
                text_input(ui, app.field(&format!("cp.every:{}", p.id)), "30", 60.0);
                ui.label(rt("Keep (days)", Type::Body, t.text2));
                text_input(ui, app.field(&format!("cp.keep:{}", p.id)), "7", 60.0);
            });
            let mut dbs = st["includeDatabases"] == true;
            if toggle(ui, &mut dbs, "Include databases").changed() {
                app.act(&format!("cp-set:{}", p.id), "PUT", path.clone(), json!({"includeDatabases": dbs}), "", &[&key(p)]);
            }
            if button(ui, "Save", Kind::Secondary, Size::Sm).clicked() {
                let every = app.field(&format!("cp.every:{}", p.id)).trim().parse::<i64>().ok();
                let keep = app.field(&format!("cp.keep:{}", p.id)).trim().parse::<i64>().ok();
                app.act(&format!("cp-set:{}", p.id), "PUT", path.clone(), json!({"everyMinutes": every, "keepDays": keep}), "Saved.", &[&key(p)]);
            }
        }
    });
    let field = format!("cp.preview:{}", p.id);
    let list: Vec<Value> = data["checkpoints"].as_array().cloned().unwrap_or_default();
    m.card(ui, |ui| {
        section(ui, "Kept versions", Some("Newest first. Going back keeps how it is now as a checkpoint first."));
        if list.is_empty() {
            ui.label(rt("None yet. The first one comes within a minute, or press Take one now.", Type::Body, t.text2));
        }
        for (i, c) in list.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let id = c["id"].as_str().unwrap_or("").to_string();
            let (word, tone) = status_word(c["status"].as_str().unwrap_or(""));
            let title = format!("{} · {}", ago(c["at"].as_i64().unwrap_or(0)), c["reason"].as_str().unwrap_or(""));
            let mut sub = c["summary"].as_str().unwrap_or("").to_string();
            if let Some(b) = c["repos"][0]["branch"].as_str() {
                sub = format!("{b} · {sub}");
            }
            let mut back = false;
            item(ui, Lead::Icon(icon_branch, t.text3), &title, Some((word, tone)), &sub, |ui| {
                back = button(ui, "Go back", Kind::Secondary, Size::Sm).clicked();
            });
            if back {
                *app.field(&field) = id.clone();
            }
            if *app.field(&field) == id && preview_box(app, ui, p, &id) {
                app.field(&field).clear();
            }
        }
    });
    m.end(ui);
}

/// Settings > Checkpoints: the defaults.
pub fn settings(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let Some(d) = app.fetch("cp-defaults", "/api/checkpoints/settings", Duration::from_secs(60)).filter(|v| v["everyMinutes"].is_number()) else { return };
    card_fit(ui, |ui| {
        ui.label(rt("Checkpoints", Type::Heading, t.text1));
        ui.label(rt("Forge keeps working versions of your projects, so one button takes a broken one back.", Type::Caption, t.text2));
        let mut on = d["newProjects"] == true;
        if toggle(ui, &mut on, "Keep checkpoints of every project (each project's own switch wins)").changed() {
            app.act("cp-defaults-set", "PUT", "/api/checkpoints/settings".into(), json!({"newProjects": on}), "", &["cp-defaults"]);
        }
        let mut dbs = d["includeDatabases"] == true;
        if toggle(ui, &mut dbs, "Include databases").changed() {
            app.act("cp-defaults-set", "PUT", "/api/checkpoints/settings".into(), json!({"includeDatabases": dbs}), "", &["cp-defaults"]);
        }
        let shown = app.field("cp.defaults.adv") == "1";
        if button(ui, if shown { "Hide advanced options" } else { "Advanced options" }, Kind::Ghost, Size::Sm).clicked() {
            *app.field("cp.defaults.adv") = if shown { String::new() } else { "1".into() };
            *app.field("cp.defaults.every") = d["everyMinutes"].to_string();
            *app.field("cp.defaults.keep") = d["keepDays"].to_string();
            *app.field("cp.defaults.after") = d["workingAfterMinutes"].to_string();
        }
        if shown {
            ui.horizontal(|ui| {
                ui.label(rt("Every (minutes)", Type::Body, t.text2));
                text_input(ui, app.field("cp.defaults.every"), "30", 60.0);
                ui.label(rt("Keep (days)", Type::Body, t.text2));
                text_input(ui, app.field("cp.defaults.keep"), "7", 60.0);
                ui.label(rt("Working after (minutes)", Type::Body, t.text2));
                text_input(ui, app.field("cp.defaults.after"), "3", 60.0);
            });
            if button(ui, "Save", Kind::Secondary, Size::Sm).clicked() {
                let n = |app: &mut App, k: &str| app.field(k).trim().parse::<i64>().ok();
                let body = json!({"everyMinutes": n(app, "cp.defaults.every"), "keepDays": n(app, "cp.defaults.keep"), "workingAfterMinutes": n(app, "cp.defaults.after")});
                app.act("cp-defaults-set", "PUT", "/api/checkpoints/settings".into(), body, "Saved.", &["cp-defaults"]);
            }
        }
    });
}
