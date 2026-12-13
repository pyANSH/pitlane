//! The project's Pipeline tab (package `pipelines`): an agent's proposal as a diff to accept or reject, the step list
//! editor (pipelines, triggers, steps), Run, and the run history with each run's log.

use super::theme::*;
use super::{App, Lead, Proj, enc, hairline, item};
use crate::packages::pipelines::file::{self, Pipeline, PipelineFile, Step};
use eframe::egui;
use serde_json::{Value, json};
use std::time::Duration;

fn key(p: &Proj) -> String {
    format!("pipeline:{}", p.id)
}

pub fn tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let k = key(p);
    let Some(data) = app.fetch(&k, &format!("/api/projects/{}/pipeline", enc(&p.id)), Duration::from_secs(5)) else {
        skeleton_rows(ui, 4, 48.0);
        return;
    };
    if let Some(e) = data["error"].as_str() {
        note(ui, e, tok().bad);
        return;
    }
    page_scroll(ui, |ui| {
        for prop in data["proposals"].as_array().cloned().unwrap_or_default() {
            proposal(app, ui, p, &data, &prop);
            ui.add_space(12.0);
        }
        editor(app, ui, p, &data);
        ui.add_space(12.0);
        runs(app, ui, p);
        ui.add_space(24.0);
    });
}

// proposals -------------------------------------------------------------------------------------------------------------

/// One line of a diff: ' ' same, '-' only in the old text, '+' only in the new.
pub fn diff(old: &str, new: &str) -> Vec<(char, String)> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let (n, m) = (a.len(), b.len());
    // Longest common subsequence table, from the ends.
    let mut l = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            l[i][j] = if a[i] == b[j] { l[i + 1][j + 1] + 1 } else { l[i + 1][j].max(l[i][j + 1]) };
        }
    }
    let (mut i, mut j, mut out) = (0, 0, vec![]);
    while i < n && j < m {
        if a[i] == b[j] {
            out.push((' ', a[i].to_string()));
            i += 1;
            j += 1;
        } else if l[i + 1][j] >= l[i][j + 1] {
            out.push(('-', a[i].to_string()));
            i += 1;
        } else {
            out.push(('+', b[j].to_string()));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|s| ('-', s.to_string())));
    out.extend(b[j..].iter().map(|s| ('+', s.to_string())));
    out
}

fn proposal(app: &mut App, ui: &mut egui::Ui, p: &Proj, data: &Value, prop: &Value) {
    let t = tok();
    let id = prop["id"].as_str().unwrap_or("").to_string();
    let busy = app.busy(&format!("pipeline-prop:{id}"));
    let (mut yes, mut no) = (false, false);
    callout(Tone::Accent).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(rt("An agent proposes new pipelines", Type::Heading, t.text1));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                yes = btn(ui, Some(icon_check as Icon), "Accept", Kind::Primary, Size::Sm, !busy, busy).clicked();
                no = btn(ui, None, "Reject", Kind::Ghost, Size::Sm, !busy, false).clicked();
            });
        });
        if let Some(why) = prop["why"].as_str().filter(|w| !w.is_empty()) {
            ui.label(rt(why, Type::Body, t.text2));
        }
        ui.add_space(8.0);
        let lines = diff(data["text"].as_str().unwrap_or(""), prop["yaml"].as_str().unwrap_or(""));
        let changed = lines.iter().filter(|l| l.0 != ' ').count();
        ui.label(rt(format!("{changed} lines change in {}", file::PATH), Type::Caption, t.text3));
        egui::ScrollArea::vertical().id_salt(("pipeline-diff", &id)).max_height(260.0).show(ui, |ui| {
            for (mark, text) in lines {
                let color = match mark {
                    '+' => t.ok,
                    '-' => t.bad,
                    _ => t.text3,
                };
                ui.label(egui::RichText::new(format!("{mark} {text}")).monospace().size(12.5).color(color));
            }
        });
    });
    if yes {
        app.act(&format!("pipeline-prop:{id}"), "POST", format!("/api/projects/{}/pipeline/proposals/{}/accept", enc(&p.id), enc(&id)), json!({}), "Pipelines saved.", &[&key(p)]);
        app.fields.remove(&draft_key(p));
    }
    if no {
        app.act(&format!("pipeline-prop:{id}"), "POST", format!("/api/projects/{}/pipeline/proposals/{}/reject", enc(&p.id), enc(&id)), json!({}), "Proposal rejected.", &[&key(p)]);
    }
}

// the editor ------------------------------------------------------------------------------------------------------------

fn draft_key(p: &Proj) -> String {
    format!("pipeline-draft:{}", p.id)
}

fn saved_file(data: &Value) -> Option<PipelineFile> {
    serde_json::from_value(data["file"].clone()).ok()
}

fn editor(app: &mut App, ui: &mut egui::Ui, p: &Proj, data: &Value) {
    let t = tok();
    let saved = saved_file(data);
    let dk = draft_key(p);
    let mut draft: Option<PipelineFile> = app.fields.get(&dk).and_then(|s| serde_json::from_str(s).ok()).or_else(|| saved.clone());
    let problems: Vec<String> = data["problems"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
    if !problems.is_empty() && !app.fields.contains_key(&dk) {
        callout(Tone::Warn).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(rt(format!("{} does not read", file::PATH), Type::Heading, t.text1));
            for x in &problems {
                ui.label(rt(format!("• {x}"), Type::Body, t.text2));
            }
            ui.add_space(6.0);
            if btn(ui, None, "Start over from a starter pipeline", Kind::Secondary, Size::Sm, true, false).clicked() {
                app.fields.insert(dk.clone(), serde_json::to_string(&file::starter()).unwrap_or_default());
            }
        });
        ui.add_space(12.0);
        return;
    }
    let Some(mut f) = draft.take() else {
        if empty_state(ui, icon_play, "No pipelines yet", "A pipeline runs steps like install, test, security and deploy, by hand or on a push. Your agent can propose one, or start from a simple one here.", Some("Create a pipeline")) {
            app.fields.insert(dk, serde_json::to_string(&file::starter()).unwrap_or_default());
        }
        return;
    };
    let before = f.clone();
    let kinds: Vec<&str> = data["kinds"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_else(|| file::KINDS.to_vec());
    let defaults = data["defaults"].clone();
    let mut run: Option<String> = None;
    let mut remove_pipeline: Option<usize> = None;
    for (pi, pl) in f.pipelines.iter_mut().enumerate() {
        card_fit(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(rt("Pipeline", Type::Label, t.text2));
                text_input(ui, &mut pl.name, "name", 160.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, icon_x, "Remove this pipeline").clicked() {
                        remove_pipeline = Some(pi);
                    }
                    let busy = app.busy(&format!("pipeline-run:{}", p.id));
                    if btn(ui, Some(icon_play as Icon), "Run", Kind::Secondary, Size::Sm, !busy && saved.as_ref().is_some_and(|s| s.get(&pl.name).is_some()), busy).on_hover_text("Runs the saved version").clicked() {
                        run = Some(pl.name.clone());
                    }
                });
            });
            ui.add_space(6.0);
            triggers(ui, pl);
            ui.add_space(8.0);
            steps(ui, pl, &kinds, &defaults, pi);
        });
        ui.add_space(10.0);
    }
    if let Some(i) = remove_pipeline {
        f.pipelines.remove(i);
    }
    let dirty = Some(&f) != saved.as_ref();
    let check = file::check(&f);
    ui.horizontal(|ui| {
        if btn(ui, Some(icon_plus as Icon), "Add a pipeline", Kind::Ghost, Size::Sm, true, false).clicked() {
            let mut n = file::starter().pipelines.remove(0);
            n.name = format!("pipeline-{}", f.pipelines.len() + 1);
            n.triggers = vec!["manual".into()];
            f.pipelines.push(n);
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let busy = app.busy("pipeline-save");
            if btn(ui, None, "Save", Kind::Primary, Size::Sm, dirty && check.is_ok() && !busy, busy).clicked() {
                app.act("pipeline-save", "PUT", format!("/api/projects/{}/pipeline", enc(&p.id)), json!({"file": f}), "Pipelines saved.", &[&key(p)]);
                app.fields.remove(&draft_key(p));
            }
            if dirty && btn(ui, None, "Discard changes", Kind::Ghost, Size::Sm, true, false).clicked() {
                app.fields.remove(&draft_key(p));
            }
        });
    });
    if dirty && let Err(x) = &check {
        ui.add_space(4.0);
        for line in x {
            note(ui, line, t.warn);
        }
    }
    if f != before {
        app.fields.insert(draft_key(p), serde_json::to_string(&f).unwrap_or_default());
    }
    if let Some(name) = run {
        app.act(&format!("pipeline-run:{}", p.id), "POST", format!("/api/projects/{}/pipeline/run", enc(&p.id)), json!({"pipeline": name}), "Pipeline started.", &[&key(p), &format!("pipeline-runs:{}", p.id)]);
    }
}

fn triggers(ui: &mut egui::Ui, pl: &mut Pipeline) {
    let t = tok();
    ui.horizontal_wrapped(|ui| {
        ui.label(rt("Runs", Type::Label, t.text2));
        for (tr, label) in [("manual", "By hand"), ("push", "On push"), ("worktree", "New worktree"), ("schedule", "Every day")] {
            let mut on = pl.triggers.iter().any(|x| x == tr);
            if toggle(ui, &mut on, label).changed() {
                if on {
                    pl.triggers.push(tr.into());
                    if tr == "schedule" && pl.schedule.is_none() {
                        pl.schedule = Some("02:00".into());
                    }
                } else {
                    pl.triggers.retain(|x| x != tr);
                }
            }
        }
        if pl.triggers.iter().any(|x| x == "schedule") {
            ui.label(rt("at", Type::Caption, t.text3));
            let mut s = pl.schedule.clone().unwrap_or_default();
            if text_input(ui, &mut s, "HH:MM", 64.0).changed() {
                pl.schedule = Some(s);
            }
        } else {
            pl.schedule = None;
        }
    });
}

fn steps(ui: &mut egui::Ui, pl: &mut Pipeline, kinds: &[&str], defaults: &Value, pi: usize) {
    let t = tok();
    let (mut up, mut down, mut del): (Option<usize>, Option<usize>, Option<usize>) = (None, None, None);
    let n = pl.steps.len();
    for (i, s) in pl.steps.iter_mut().enumerate() {
        if i > 0 {
            hairline(ui);
        }
        ui.horizontal(|ui| {
            ui.label(rt(format!("{}.", i + 1), Type::Caption, t.text3));
            egui::ComboBox::from_id_salt(("pipeline-kind", pi, i)).width(110.0).selected_text(s.kind.clone()).show_ui(ui, |ui| {
                for k in kinds {
                    ui.selectable_value(&mut s.kind, k.to_string(), *k);
                }
            });
            if matches!(s.kind.as_str(), "install" | "test" | "build" | "scan" | "security") {
                let hint = defaults[s.kind.as_str()].as_str().map(|d| format!("default: {d}")).unwrap_or_else(|| "command (optional)".into());
                let mut c = s.command.clone().unwrap_or_default();
                if text_input(ui, &mut c, &hint, (ui.available_width() - 210.0).max(120.0)).changed() {
                    s.command = Some(c).filter(|x| !x.trim().is_empty());
                }
            } else {
                s.command = None;
            }
            if s.kind == "deploy" {
                let mut tg = s.target.clone().unwrap_or_default();
                if text_input(ui, &mut tg, "target (default)", 120.0).changed() {
                    s.target = Some(tg).filter(|x| !x.trim().is_empty());
                }
            } else {
                s.target = None;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if icon_button(ui, icon_x, "Remove step").clicked() {
                    del = Some(i);
                }
                if i + 1 < n && ui.small_button("↓").on_hover_text("Move down").clicked() {
                    down = Some(i);
                }
                if i > 0 && ui.small_button("↑").on_hover_text("Move up").clicked() {
                    up = Some(i);
                }
                toggle(ui, &mut s.continue_on_error, "Keep going if it fails");
            });
        });
    }
    if let Some(i) = up {
        pl.steps.swap(i, i - 1);
    }
    if let Some(i) = down {
        pl.steps.swap(i, i + 1);
    }
    if let Some(i) = del {
        pl.steps.remove(i);
    }
    ui.add_space(6.0);
    if btn(ui, Some(icon_plus as Icon), "Add step", Kind::Ghost, Size::Sm, true, false).clicked() {
        let next = file::KINDS.iter().find(|k| !pl.steps.iter().any(|s| s.kind == **k)).unwrap_or(&"test");
        pl.steps.push(Step::new(next));
    }
}

// runs ------------------------------------------------------------------------------------------------------------------

fn run_state(status: &str) -> (&'static str, Tone, &'static str) {
    match status {
        "ok" => ("running", Tone::Ok, "Passed"),
        "failed" => ("crashed", Tone::Bad, "Failed"),
        "running" | "queued" => ("starting", Tone::Accent, "Running"),
        "cancelled" => ("stopped", Tone::Neutral, "Cancelled"),
        _ => ("stopped", Tone::Neutral, "Unknown"),
    }
}

fn runs(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let rk = format!("pipeline-runs:{}", p.id);
    let data = app.fetch(&rk, &format!("/api/projects/{}/pipeline/runs", enc(&p.id)), Duration::from_secs(3));
    let list = data.as_ref().and_then(|d| d["runs"].as_array().cloned()).unwrap_or_default();
    let open_key = format!("pipeline-open:{}", p.id);
    let open = app.fields.get(&open_key).cloned().unwrap_or_default();
    let mut toggle_open: Option<String> = None;
    card_fit(ui, |ui| {
        section(ui, "Runs", None);
        if list.is_empty() {
            ui.label(rt("No runs yet.", Type::Body, t.text3));
        }
        for (i, r) in list.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let id = r["id"].as_str().unwrap_or("").to_string();
            let (dot, tone, word) = run_state(r["status"].as_str().unwrap_or(""));
            let title = format!("{} · {}", r["pipeline"].as_str().unwrap_or(""), r["trigger"].as_str().unwrap_or(""));
            let steps: Vec<String> = r["steps"].as_array().into_iter().flatten().map(|s| format!("{} {}", s["kind"].as_str().unwrap_or(""), s["status"].as_str().unwrap_or(""))).collect();
            let sub = format!("{} · {}", super::ago(r["startedAt"].as_i64().unwrap_or(0)), r["error"].as_str().map(String::from).unwrap_or_else(|| steps.join(" · ")));
            item(ui, Lead::Dot(dot), &title, Some((word, tone)), &sub, |ui| {
                if btn(ui, None, if open == id { "Hide log" } else { "Log" }, Kind::Ghost, Size::Sm, true, false).clicked() {
                    toggle_open = Some(id.clone());
                }
            });
            if open == id {
                log_view(app, ui, p, &id);
            }
        }
    });
    if let Some(id) = toggle_open {
        if open == id {
            app.fields.remove(&open_key);
        } else {
            app.fields.insert(open_key, id);
        }
    }
}

fn log_view(app: &mut App, ui: &mut egui::Ui, p: &Proj, run: &str) {
    let t = tok();
    let Some(v) = app.fetch(&format!("pipeline-run:{run}"), &format!("/api/projects/{}/pipeline/runs/{}", enc(&p.id), enc(run)), Duration::from_secs(2)) else {
        skeleton_rows(ui, 2, 18.0);
        return;
    };
    for s in v["steps"].as_array().into_iter().flatten() {
        let (dot, _, _) = run_state(match s["status"].as_str().unwrap_or("") {
            "skipped" | "pending" => "cancelled",
            x => x,
        });
        item(ui, Lead::Dot(dot), s["kind"].as_str().unwrap_or(""), None, s["summary"].as_str().unwrap_or(""), |_| {});
    }
    let (q, m) = super::logq::bar(app, ui, &format!("plogs:{run}"), false);
    let m = m.ok().filter(|m| !m.is_any());
    ui.add_space(6.0);
    egui::Frame::new().fill(t.surface2).corner_radius(8).inner_margin(egui::Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::ScrollArea::vertical().id_salt(("pipeline-log", run)).max_height(280.0).stick_to_bottom(true).show(ui, |ui| {
            let mono = egui::FontId::monospace(12.0);
            let lines = v["log"].as_array().into_iter().flatten().filter_map(|l| l.as_str());
            for l in lines.filter(|l| q.highlight || m.as_ref().is_none_or(|m| m.is_match(l))) {
                ui.label(super::logq::line_job(l, t.text2, &mono, m.as_ref()));
            }
        });
    });
    ui.add_space(6.0);
}

#[cfg(test)]
mod tests {
    use super::diff;

    #[test]
    fn the_diff_keeps_common_lines_and_marks_the_rest() {
        let d = diff("a\nb\nc\n", "a\nx\nc\nd\n");
        assert_eq!(d, vec![(' ', "a".into()), ('-', "b".into()), ('+', "x".into()), (' ', "c".into()), ('+', "d".into())]);
        assert!(diff("", "").is_empty());
        assert_eq!(diff("", "z"), vec![('+', "z".into())]);
    }
}
