//! A group's page (storefront and its sub-projects): every project of the family with its state, Start all / Stop all for
//! the whole family (the engine's `/api/groups/:id/start|stop`, the same checks as starting each one), and the logs
//! of every app of every project in one live view, each line tagged with its project and app.

use super::project::{plain, state_tone, state_word};
use super::theme::*;
use super::{App, Call, Dialog, GROUP_LOGS, Grp, Lead, LogLine, Page, Proj, enc, hairline, item};
use eframe::egui::{self, Id, vec2};
use serde_json::{Value, json};

/// The family's one state: the worst of its projects', running when any runs.
pub fn group_state(ms: &[&Proj]) -> &'static str {
    let states: Vec<&str> = ms.iter().map(|p| p.state()).collect();
    ["crashed", "down", "starting", "stopping", "degraded", "running"].into_iter().find(|s| states.contains(s)).unwrap_or("stopped")
}

/// A line of the combined view: one project (or all), one app of it (or all).
pub fn in_view(l: &LogLine, project: Option<&str>, service: Option<&str>) -> bool {
    project.is_none_or(|p| l.project == p) && service.is_none_or(|s| l.service == s)
}

/// What Start all / Stop all answered, per project: the sentences of those that didn't go (by name).
pub fn refusals(answer: &Value, name_of: impl Fn(&str) -> String) -> Vec<String> {
    answer
        .as_object()
        .map(|m| m.iter().filter_map(|(pid, v)| v["error"].as_str().map(|e| format!("{}: {e}", name_of(pid)))).collect())
        .unwrap_or_default()
}

pub fn page(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let st = app.st();
    if ghost(ui, "‹  Projects").clicked() {
        app.page = Page::Projects;
        return;
    }
    ui.add_space(6.0);
    let Some(g) = app.group.as_ref().and_then(|id| st.group(id)).cloned() else {
        if st.version == 0 {
            skeleton_rows(ui, 4, 52.0);
        } else if empty_state(ui, icon_folder, "This group isn't in Forge any more", "It was removed.", Some("Back to projects")) {
            app.page = Page::Projects;
        }
        return;
    };
    let ms: Vec<Proj> = st.members(&g).into_iter().cloned().collect();
    let refs: Vec<&Proj> = ms.iter().collect();
    let key = format!("group-run:{}", g.id);
    if let Some(v) = app.answer(&key) {
        let names = |pid: &str| ms.iter().find(|p| p.id == pid).map_or(pid.to_string(), |p| p.name.clone());
        for line in refusals(&v, names) {
            app.toast(line, false);
        }
    }
    let busy = app.busy(&key);
    let state = group_state(&refs);
    let running = refs.iter().filter(|p| p.state() != "stopped").count();
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label(job(&g.name, Type::Title, t.text1));
                ui.add_space(4.0);
                badge(ui, state_word(state), state_tone(state));
                if !matches!(g.place.as_str(), "" | "dev") {
                    let name = if g.place == "mixed" { "Mixed environments".to_string() } else { ms.first().map_or(g.place.clone(), |p| p.env_name(&g.place)) };
                    badge(ui, &name, Tone::Warn);
                }
            });
            ui.label(rt(format!("Group · {} project{} · {running} running", ms.len(), if ms.len() == 1 { "" } else { "s" }), Type::Caption, t.text2));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if busy {
                btn(ui, None, "Working…", Kind::Secondary, Size::Md, true, true);
                return;
            }
            if running > 0 && button_icon(ui, icon_stop, "Stop all", Kind::Secondary, Size::Md).on_hover_text("Stop every app of every project in this group").clicked() {
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Stop everything in {}?", g.name),
                    text: format!("Every app of its {} projects stops. Databases keep running.", ms.len()),
                    yes: "Stop all".into(),
                    danger: false,
                    call: Call { key: key.clone(), method: "POST", path: format!("/api/groups/{}/stop", enc(&g.id)), body: json!({}), done: format!("{} stopped.", g.name), refresh: vec![] },
                });
            }
            if running < ms.len() && button_icon(ui, icon_play, "Start all", Kind::Primary, Size::Md).on_hover_text("Start every project in this group, with the same checks as starting each one").clicked() {
                app.act(&key, "POST", format!("/api/groups/{}/start", enc(&g.id)), json!({}), "", &[]);
            }
        });
    });
    ui.add_space(12.0);
    members(app, ui, &g, &ms);
    ui.add_space(12.0);
    logs(app, ui, &g, &ms);
}

/// The family's projects, parent first: state, apps, and one click to open or start / stop each.
fn members(app: &mut App, ui: &mut egui::Ui, g: &Grp, ms: &[Proj]) {
    let t = tok();
    card_fit(ui, |ui| {
        if ms.is_empty() {
            ui.label(rt("No projects in this group.", Type::Body, t.text3));
        }
        for (i, p) in ms.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let s = p.state();
            let apps = p.services.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ");
            let sub = if apps.is_empty() { "Nothing to run yet".to_string() } else { apps };
            let parent = g.parent.as_deref() == Some(p.id.as_str());
            let busy = app.busy(&format!("run:{}", p.id));
            let (mut open, mut toggle) = (false, false);
            item(ui, Lead::Dot(s), &p.name, Some(if parent { ("parent", Tone::Accent) } else { (state_word(s), state_tone(s)) }), &sub, |ui| {
                open = button(ui, "Open", Kind::Ghost, Size::Sm).clicked();
                if !p.services.is_empty() {
                    toggle = if s == "stopped" { btn(ui, Some(icon_play), "Start", Kind::Secondary, Size::Sm, !busy, busy) } else { btn(ui, None, "Stop", Kind::Secondary, Size::Sm, !busy, busy) }.clicked();
                }
            });
            if open {
                app.open_project(&p.id, 0);
            }
            if toggle {
                if s == "stopped" { app.start(p, None) } else { app.stop(p, None) }
            }
        }
    });
}

/// Every line of every app of the family, oldest first, tagged `project/app`; filters by project and app, and the
/// shared query bar (text or regex, level, time range, live or history).
fn logs(app: &mut App, ui: &mut egui::Ui, g: &Grp, ms: &[Proj]) {
    use super::logq;
    let t = tok();
    let (pk, sk) = (format!("glogs.p:{}", g.id), format!("glogs.s:{}", g.id));
    let mut pcur = ms.iter().position(|p| &p.id == app.field(&pk)).map_or(0, |i| i + 1);
    let mut copy = false;
    let mut scur = 0;
    tall_row(ui, |ui| {
        if ms.len() > 1 {
            let mut items: Vec<(&str, Option<usize>)> = vec![("All projects", None)];
            items.extend(ms.iter().map(|p| (p.name.as_str(), None)));
            if segmented(ui, Id::unique(("glogs-p", &g.id)), &items, &mut pcur) {
                *app.field(&pk) = if pcur == 0 { String::new() } else { ms[pcur - 1].id.clone() };
                app.field(&sk).clear();
            }
        }
        if let Some(p) = (pcur > 0).then(|| &ms[pcur - 1]).filter(|p| p.services.len() > 1) {
            ui.add_space(8.0);
            scur = p.services.iter().position(|s| &s.name == app.field(&sk)).map_or(0, |i| i + 1);
            let mut items: Vec<(&str, Option<usize>)> = vec![("All apps", None)];
            items.extend(p.services.iter().map(|s| (s.name.as_str(), None)));
            if segmented(ui, Id::unique(("glogs-s", &g.id)), &items, &mut scur) {
                *app.field(&sk) = if scur == 0 { String::new() } else { p.services[scur - 1].name.clone() };
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            copy = button(ui, "Copy", Kind::Ghost, Size::Sm).on_hover_text("Copy what is shown").clicked();
            toggle(ui, &mut app.follow_logs, "Follow");
        });
    });
    let project = (pcur > 0).then(|| ms[pcur - 1].clone());
    ui.add_space(6.0);
    let qkey = format!("glogs:{}", g.id);
    let (q, m) = logq::bar(app, ui, &qkey, true);
    let m = m.ok();
    ui.add_space(8.0);
    let service = project.as_ref().filter(|_| scur > 0).map(|p| p.services[scur - 1].name.clone());
    let live = {
        let mut sh = app.sh.lock().unwrap();
        let want = Some((format!("{GROUP_LOGS}{}", g.id), None));
        if sh.log_of != want {
            sh.log_of = want;
            sh.logs.clear();
        }
        sh.logs.clone()
    };
    let (all, waiting, failed) = if q.history {
        let mut scope = match &project {
            Some(p) => format!("project={}", enc(&p.id)),
            None => format!("projects={}", ms.iter().map(|p| enc(&p.id)).collect::<Vec<_>>().join(",")),
        };
        if let Some(s) = &service {
            scope.push_str(&format!("&service={}", enc(s)));
        }
        match m.as_ref().map(|_| logq::history(app, ui, &qkey, &scope, &q)) {
            Some(Some(Ok(v))) => (v, false, None),
            Some(Some(Err(e))) => (vec![], false, Some(e)),
            Some(None) => (vec![], true, None),
            None => (vec![], false, None),
        }
    } else {
        (live, false, None)
    };
    let (pid, svc) = (project.as_ref().map(|p| p.id.clone()), service.clone());
    let scope = format!("{}|{}|{}", q.history, pid.as_deref().unwrap_or(""), svc.as_deref().unwrap_or(""));
    let shown = logq::filter_cached(ui, &qkey, &all, &q, m.as_ref(), &scope, |l| in_view(l, pid.as_deref(), svc.as_deref()));
    let tag = |l: &LogLine| {
        let p = ms.iter().find(|p| p.id == l.project).map_or(l.project.as_str(), |p| p.name.as_str());
        format!("{p}/{}", l.service)
    };
    if copy {
        ui.ctx().copy_text(shown.iter().map(|i| format!("{}  {}", tag(&all[*i]), plain(&all[*i].text))).collect::<Vec<_>>().join("\n"));
        app.toast("Logs copied.", true);
    }
    let room = ui.available_rect_before_wrap();
    let frame = egui::Frame::new().fill(t.code_bg).corner_radius(10).inner_margin(egui::Margin::same(12));
    frame.show(ui, |ui| {
        ui.set_min_size(vec2(room.width() - 24.0, (room.height() - 32.0).max(160.0)));
        if shown.is_empty() {
            ui.centered_and_justified(|ui| {
                let quiet = ms.iter().all(|p| p.state() == "stopped");
                let words = if let Some(e) = &failed {
                    e.as_str()
                } else if waiting {
                    "Searching…"
                } else if !all.is_empty() || q.history {
                    logq::none_match(&q)
                } else if quiet {
                    "Nothing yet. Start the group to see what its apps print."
                } else {
                    "Waiting for the first line…"
                };
                ui.label(rt(words, Type::Body, if failed.is_some() { t.bad } else { t.text3 }));
            });
            return;
        }
        let mono = egui::FontId::monospace(12.5);
        let row_h = ui.fonts_mut(|f| f.row_height(&mono)) + 2.0;
        let width = shown.iter().take(400).map(|i| tag(&all[*i]).chars().count()).max().unwrap_or(8).clamp(8, 28);
        egui::ScrollArea::both().auto_shrink([false, false]).stick_to_bottom(app.follow_logs).show_rows(ui, row_h, shown.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.spacing_mut().interact_size.y = row_h - 2.0;
            for l in shown[range].iter().map(|i| &all[*i]) {
                let color = match logq::level_rank(&l.level) {
                    2 => t.bad,
                    1 => t.warn,
                    _ => t.text1,
                };
                let k = ms.iter().position(|p| p.id == l.project).unwrap_or(0) % t.series.len();
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    if l.ts > 0 {
                        ui.add(egui::Label::new(egui::RichText::new(super::clock::hms(l.ts as i64)).font(mono.clone()).color(t.text3))).on_hover_text(super::clock::date_time(l.ts as i64));
                    }
                    let mut name = tag(l);
                    if name.chars().count() > width {
                        name = name.chars().take(width - 1).chain(['…']).collect();
                    }
                    ui.add(egui::Label::new(egui::RichText::new(format!("{name:<width$}")).font(mono.clone()).color(t.series[k])).extend());
                    ui.add(egui::Label::new(logq::line_job(&plain(&l.text), color, &mono, m.as_ref())).extend());
                });
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Svc;
    use crate::ui::logq::Query;

    fn proj(id: &str, state: &str) -> Proj {
        Proj { id: id.into(), name: id.to_uppercase(), services: vec![Svc { name: "app".into(), state: state.into(), ..Default::default() }], ..Default::default() }
    }

    fn line(project: &str, service: &str, level: &str, text: &str) -> LogLine {
        LogLine { ts: 0, project: project.into(), service: service.into(), level: level.into(), text: text.into() }
    }

    #[test]
    fn the_family_state_is_the_worst_of_its_projects() {
        let (a, b, c) = (proj("a", "stopped"), proj("b", "running"), proj("c", "crashed"));
        assert_eq!(group_state(&[&a]), "stopped");
        assert_eq!(group_state(&[&a, &b]), "running");
        assert_eq!(group_state(&[&a, &b, &c]), "crashed");
        assert_eq!(group_state(&[]), "stopped");
    }

    #[test]
    fn combined_logs_filter_by_project_app_and_level() {
        let all = vec![line("web", "ui", "info", "a"), line("api", "server", "warn", "b"), line("api", "worker", "error", "c"), line("web", "ui", "error", "d")];
        let run = |project: Option<&str>, service: Option<&str>, q: Query| {
            let m = q.matcher().ok();
            super::super::logq::filter(&all, &q, m.as_ref(), None, |l| in_view(l, project, service)).into_iter().map(|i| all[i].text.clone()).collect::<Vec<_>>()
        };
        let lv = |level| Query { level, ..Default::default() };
        assert_eq!(run(None, None, lv(0)), ["a", "b", "c", "d"]);
        assert_eq!(run(Some("api"), None, lv(0)), ["b", "c"]);
        assert_eq!(run(Some("api"), Some("worker"), lv(0)), ["c"]);
        assert_eq!(run(None, None, lv(1)), ["b", "c", "d"]);
        assert_eq!(run(None, None, lv(2)), ["c", "d"]);
        assert_eq!(run(Some("web"), None, Query { text: "/^[ad]$/".into(), ..Default::default() }), ["a", "d"]);
    }

    #[test]
    fn start_all_says_which_projects_did_not_start() {
        let answer = json!({"web": {"started": true}, "api": {"error": "prod is a production environment: confirm to start api there."}, "mcp": "stopped"});
        let r = refusals(&answer, |pid| pid.to_uppercase());
        assert_eq!(r, ["API: prod is a production environment: confirm to start api there."]);
        assert!(refusals(&json!("nope"), |p| p.to_string()).is_empty());
    }
}
