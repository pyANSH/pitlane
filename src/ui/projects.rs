//! The Projects page: what needs the person (a few lines, never a wall), then every project with its state and one
//! button to start, stop or open it.

use super::theme::*;
use super::{App, Call, Dialog, Proj, St, Want, ago, enc, text, tilde};
use eframe::egui::{self, Align2, Id, Rect, Sense, pos2, vec2};
use serde_json::json;

/// Recent shows this many (the rest are in All).
const RECENT_CAP: usize = 12;
const ACTIONS_W: f32 = 196.0;
/// The lines under "Needs you" before "Show all".
const NEEDS_SHOWN: usize = 3;

/// The rows of a view (0 Recent, 1 All, 2 Running) that match the search, in the order they show.
pub fn order(projects: &[Proj], view: usize, search: &str) -> Vec<Proj> {
    let q = search.trim().to_lowercase();
    let mut list: Vec<Proj> = projects
        .iter()
        .filter(|p| q.is_empty() || p.name.to_lowercase().contains(&q) || p.path.to_lowercase().contains(&q) || p.stack.to_lowercase().contains(&q) || p.services.iter().any(|s| s.name.to_lowercase().contains(&q)))
        .cloned()
        .collect();
    let live = |p: &Proj| p.state() != "stopped";
    match view {
        2 => list.retain(live),
        1 => {}
        _ => {
            list.sort_by(|a, b| live(b).cmp(&live(a)).then(b.last.cmp(&a.last)).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
            if q.is_empty() {
                let keep = list.iter().filter(|p| live(p)).count().max(RECENT_CAP);
                list.truncate(keep);
            }
            return list;
        }
    }
    list.sort_by_key(|a| a.name.to_lowercase());
    list
}

/// "A, B and 3 more".
pub fn names_line(names: &[&str], shown: usize) -> String {
    let head = names.iter().take(shown).copied().collect::<Vec<_>>().join(", ");
    match names.len().saturating_sub(shown) {
        0 => head,
        n => format!("{head} and {n} more"),
    }
}

pub fn page(app: &mut App, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    let t = tok();
    let st = app.st();
    let running = st.projects.iter().filter(|p| p.state() != "stopped").count();
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(job("Projects", Type::Title, t.text1));
            let n = st.projects.len();
            let sub = match (n, running) {
                (0, _) if st.version == 0 => "Loading…".to_string(),
                (0, _) => "Nothing here yet".to_string(),
                (n, 0) => format!("{n} project{}, none running", if n == 1 { "" } else { "s" }),
                (n, r) => format!("{n} project{} · {r} running", if n == 1 { "" } else { "s" }),
            };
            ui.label(rt(sub, Type::Caption, t.text2));
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if button_icon(ui, icon_plus, "Add project", Kind::Primary, Size::Md).clicked() {
                app.field("add.path").clear();
                app.dialog = Some(Dialog::AddProject);
            }
            if running > 0 && button(ui, "Stop all", Kind::Secondary, Size::Md).on_hover_text("Stop every running project. Databases keep running.").clicked() {
                let n = format!("{running} running project{}", if running == 1 { "" } else { "s" });
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Stop {n}?"),
                    text: "Databases keep running.".into(),
                    yes: "Stop all".into(),
                    danger: false,
                    call: Call { key: "stop-all".into(), method: "POST", path: "/api/projects/stop-all".into(), body: json!({}), done: format!("Stopped {n}."), refresh: vec![] },
                });
            }
        });
    });
    ui.add_space(16.0);
    if st.projects.is_empty() {
        if st.version == 0 {
            skeleton_rows(ui, 6, 52.0);
        } else if empty_state(ui, icon_folder, "No projects yet", "Add the folder your code is in. Forge works out how to run it, and your coding agent can take it from there.", Some("Add project")) {
            app.field("add.path").clear();
            app.dialog = Some(Dialog::AddProject);
        }
        return;
    }
    needs(app, ui, &st);
    // view + search
    tall_row(ui, |ui| {
        let mut v = app.filter;
        if segmented(ui, Id::unique("projects-view"), &[("Recent", None), ("All", Some(st.projects.len())), ("Running", Some(running))], &mut v) {
            app.filter = v;
            let mut c = crate::runtime::load();
            if c.projects_view != Some(v as u8) {
                c.projects_view = Some(v as u8);
                let _ = crate::runtime::save(&c);
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut focus = app.focus_search;
            let w = 240.0f32.min(ui.available_width() - 8.0).max(120.0);
            search_input(ui, &mut app.search, "Search", w, &mut focus);
            app.focus_search = focus;
            app.filter_drawn = true;
        });
    });
    ui.add_space(10.0);
    let list = order(&st.projects, app.filter, &app.search);
    if list.is_empty() {
        ui.add_space(40.0);
        ui.vertical_centered(|ui| {
            let (title, body) = if app.filter == 2 && app.search.trim().is_empty() { ("Nothing is running.", "Pick a project in Recent and press Start.") } else { ("No project matches.", "Search looks at names, folders, stacks and apps.") };
            ui.label(rt(title, Type::Heading, t.text1));
            ui.add_space(4.0);
            ui.label(rt(body, Type::Body, t.text2));
        });
        return;
    }
    let wants = st.wants_by_project();
    page_scroll(ui, |ui| {
        if app.filter != 2 {
            let q = app.search.trim().to_lowercase();
            groups(app, ui, &st, &q);
        }
        for p in &list {
            let waiting = wants.iter().find(|w| w.0 == p.id).map_or(0, |w| w.1);
            row(app, ui, &ctx, p, waiting);
        }
        let hidden = if app.filter == 0 && app.search.trim().is_empty() { st.projects.len().saturating_sub(list.len()) } else { 0 };
        if hidden > 0 {
            ui.add_space(6.0);
            if button(ui, &format!("Show all {} projects", st.projects.len()), Kind::Ghost, Size::Sm).clicked() {
                app.filter = 1;
            }
        }
        ui.add_space(24.0);
    });
}

/// What waits for the person, in one card: each permission an agent asked for, and one line per project that needs
/// keys (however many keys that is).
fn needs(app: &mut App, ui: &mut egui::Ui, st: &St) {
    let wants = st.wants_by_project();
    let total = st.asks.len() + wants.len();
    if total == 0 {
        return;
    }
    let t = tok();
    let all = app.field("needs.all") == "1";
    let shown = if all { total } else { total.min(NEEDS_SHOWN) };
    card_fit(ui, |ui| {
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(18.0, 20.0), Sense::hover());
            icon_alert(ui.painter(), r.shrink2(vec2(1.0, 2.0)), t.warn);
            ui.label(rt("Needs you", Type::Heading, t.text1));
            ui.label(rt(total.to_string(), Type::Caption, t.text3));
            if total > NEEDS_SHOWN {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if button(ui, if all { "Show fewer" } else { "Show all" }, Kind::Ghost, Size::Sm).clicked() {
                        *app.field("needs.all") = if all { String::new() } else { "1".into() };
                    }
                });
            }
        });
        ui.add_space(6.0);
        let mut k = 0;
        for a in st.asks.iter() {
            if k >= shown {
                break;
            }
            k += 1;
            let sub = a.lines.first().cloned().unwrap_or_default();
            let key = format!("ask:{}", a.id);
            let busy = app.busy(&key);
            let mut answer: Option<bool> = None;
            super::item(ui, super::Lead::Icon(icon_sparkle, t.violet), &a.title, None, &sub, |ui| {
                if btn(ui, None, if a.action.is_empty() { "Allow" } else { &a.action }, Kind::Primary, Size::Sm, !busy, busy).clicked() {
                    answer = Some(true);
                }
                if button(ui, "Deny", Kind::Ghost, Size::Sm).clicked() {
                    answer = Some(false);
                }
            });
            if let Some(allow) = answer {
                app.act(&key, "POST", format!("/api/approvals/{}", enc(&a.id)), json!({"allow": allow, "digest": a.digest}), if allow { "Allowed." } else { "Denied." }, &[]);
            }
        }
        for (pid, n) in &wants {
            if k >= shown {
                break;
            }
            k += 1;
            let name = st.project(pid).map(|p| p.name.clone()).unwrap_or_else(|| pid.clone());
            let names: Vec<&str> = st.wants.iter().filter(|w: &&Want| &w.project == pid).map(|w| w.name.as_str()).collect();
            let title = format!("{name} needs {n} key{}", if *n == 1 { "" } else { "s" });
            let (mut open, mut later) = (false, false);
            super::item(ui, super::Lead::Icon(icon_key, t.warn), &title, None, &names_line(&names, 3), |ui| {
                open = button(ui, "Add keys", Kind::Secondary, Size::Sm).clicked();
                later = button(ui, "Not now", Kind::Ghost, Size::Sm).on_hover_text("Hide these. Your agent can ask again.").clicked();
            });
            if open {
                app.open_project(pid, 2);
            }
            if later {
                app.act(&format!("asks:{pid}"), "DELETE", format!("/api/projects/{}/asks", enc(pid)), json!({}), "", &[]);
            }
        }
    });
    ui.add_space(14.0);
}

/// The groups (a parent project and its sub-projects), one row each: the family's state, Start all / Stop all, and
/// its page (every project of it and their logs in one view).
fn groups(app: &mut App, ui: &mut egui::Ui, st: &St, q: &str) {
    // A search shows the groups it names (by their name or a project of theirs).
    let shown: Vec<&super::Grp> = st.groups.iter().filter(|g| super::find::hit(q, &[g.name.as_str(), &st.members(g).iter().map(|p| p.name.as_str()).collect::<Vec<_>>().join(" ")])).collect();
    if shown.is_empty() {
        return;
    }
    let t = tok();
    card_fit(ui, |ui| {
        ui.label(rt("Groups", Type::Heading, t.text1));
        ui.add_space(4.0);
        for (i, g) in shown.iter().copied().enumerate() {
            if i > 0 {
                super::hairline(ui);
            }
            let ms = st.members(g);
            let state = super::group::group_state(&ms);
            let running = ms.iter().filter(|p| p.state() != "stopped").count();
            let names: Vec<&str> = ms.iter().map(|p| p.name.as_str()).collect();
            let key = format!("group-run:{}", g.id);
            if let Some(v) = app.answer(&key) {
                for line in super::group::refusals(&v, |pid| st.project(pid).map_or(pid.to_string(), |p| p.name.clone())) {
                    app.toast(line, false);
                }
            }
            let busy = app.busy(&key);
            let (mut open, mut start, mut stop) = (false, false, false);
            let tag = format!("{running}/{} running", ms.len());
            super::item(ui, super::Lead::Dot(state), &g.name, Some((&tag, if running > 0 { Tone::Ok } else { Tone::Neutral })), &names_line(&names, 4), |ui| {
                open = button(ui, "Open", Kind::Ghost, Size::Sm).on_hover_text("Its projects and all their logs in one view").clicked();
                if busy {
                    btn(ui, None, "Working…", Kind::Secondary, Size::Sm, true, true);
                } else {
                    if running > 0 {
                        stop = button(ui, "Stop all", Kind::Secondary, Size::Sm).clicked();
                    }
                    if running < ms.len() {
                        start = btn(ui, Some(icon_play), "Start all", Kind::Secondary, Size::Sm, true, false).clicked();
                    }
                }
            });
            if open {
                app.open_group(&g.id);
            }
            if start {
                app.act(&key, "POST", format!("/api/groups/{}/start", enc(&g.id)), json!({}), "", &[]);
            }
            if stop {
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Stop everything in {}?", g.name),
                    text: format!("Every app of its {} projects stops. Databases keep running.", ms.len()),
                    yes: "Stop all".into(),
                    danger: false,
                    call: Call { key, method: "POST", path: format!("/api/groups/{}/stop", enc(&g.id)), body: json!({}), done: format!("{} stopped.", g.name), refresh: vec![] },
                });
            }
        }
    });
    ui.add_space(12.0);
}

fn row(app: &mut App, ui: &mut egui::Ui, ctx: &egui::Context, p: &Proj, waiting: usize) {
    let t = tok();
    let busy = app.busy(&format!("run:{}", p.id));
    let state = match (p.state(), busy) {
        ("stopped", true) => "starting",
        (s, _) => s,
    };
    let crashed = matches!(state, "crashed" | "down");
    let moving = matches!(state, "starting" | "stopping") || busy;
    let r = list_row(ui, Id::unique(("proj-row", &p.id)), 52.0, false, crashed.then_some(t.bad_soft));
    let rect = r.rect;
    let narrow = rect.width() < 720.0;
    let time = ui.input(|x| x.time) as f32;
    let pt = ui.painter().clone();
    status_dot(&pt, pos2(rect.left() + 20.0, rect.center().y), state, None, time);
    let mut x = rect.left() + 38.0;
    let chips_x = if narrow { rect.right() - ACTIONS_W } else { (rect.left() + (rect.width() * 0.44).max(300.0)).min(rect.right() - ACTIONS_W - 220.0) };
    let name = text::clipped(&pt, &p.name, font(Type::Name), t.text1, (chips_x - x - 12.0).max(60.0));
    let name_w = name.size().x;
    pt.galley(pos2(x, rect.center().y - name.size().y / 2.0), name, t.text1);
    x += name_w + 10.0;
    // What it needs first (a badge), then what it is.
    let mut tags: Vec<(String, Tone)> = vec![];
    if !matches!(p.run_env.as_str(), "" | "dev") || matches!(p.safety.as_str(), "shared" | "production") {
        tags.push((p.env_name(&p.run_env), if p.safety == "production" { Tone::Bad } else { Tone::Warn }));
    }
    if waiting > 0 {
        tags.push((format!("{waiting} key{} needed", if waiting == 1 { "" } else { "s" }), Tone::Warn));
    }
    for (label, tone) in tags {
        let w = pt.layout_no_wrap(label.clone(), medium(11.5), t.text1).size().x + 16.0;
        if x + w < chips_x - 8.0 {
            badge_at(&pt, pos2(x, rect.center().y - 10.0), &label, tone);
            x += w + 6.0;
        }
    }
    let meta = [p.stack.clone(), tilde(&p.path)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
    let room = chips_x - x - 12.0;
    if room > 40.0 {
        let g = text::clipped(&pt, &meta, regular(12.5), t.text3, room);
        pt.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, t.text3);
    }
    // its apps, and when it last ran
    let last_x = rect.right() - ACTIONS_W - 16.0;
    let mut open_row = r.resp.clicked();
    if !narrow {
        let mut cx = chips_x;
        if p.services.is_empty() {
            pt.text(pos2(cx, rect.center().y), Align2::LEFT_CENTER, "Nothing to run yet", regular(12.5), t.text3);
        }
        for (shown, s) in p.services.iter().enumerate() {
            let lg = pt.layout_no_wrap(s.name.clone(), regular(12.5), t.text2);
            let live = matches!(s.state.as_str(), "running" | "starting");
            let pg = s.port.filter(|_| live).map(|port| pt.layout_no_wrap(format!(":{port}"), egui::FontId::monospace(11.5), t.text3));
            let w = 12.0 + lg.size().x + pg.as_ref().map_or(0.0, |g| g.size().x + 4.0) + 14.0;
            if cx + w > last_x - 80.0 || shown >= 3 {
                pt.text(pos2(cx, rect.center().y), Align2::LEFT_CENTER, format!("+{}", p.services.len() - shown), regular(12.5), t.text3);
                break;
            }
            let chip_r = Rect::from_min_size(pos2(cx - 4.0, rect.center().y - 12.0), vec2(w - 6.0, 24.0));
            let url = s.url.clone().filter(|_| live);
            let chip = ui.interact(chip_r, Id::unique(("svc-chip", &p.id, &s.name)), if url.is_some() { Sense::click() } else { Sense::hover() });
            let ch = motion::anim(ctx, chip.id, chip.hovered() && url.is_some(), motion::FAST);
            if ch > 0.0 {
                pt.rect_filled(chip_r, 6.0, t.surface3.gamma_multiply(ch));
            }
            pt.circle_filled(pos2(cx + 3.0, rect.center().y), 3.0, tone_of(&s.state));
            let lw = lg.size().x;
            pt.galley(pos2(cx + 12.0, rect.center().y - lg.size().y / 2.0), lg, mix(t.text2, t.text1, ch));
            if let Some(g) = pg {
                pt.galley(pos2(cx + 12.0 + lw + 4.0, rect.center().y - g.size().y / 2.0 + 0.5), g, t.text3);
            }
            let tip = format!("{} · {}{}", s.name, s.state, url.as_ref().map(|u| format!("\nClick to open {u}")).unwrap_or_default());
            if chip.on_hover_text(tip).clicked()
                && let Some(u) = &url
            {
                app.open_web(u);
                open_row = false;
            }
            cx += w;
        }
        if p.last > 0 && state == "stopped" {
            pt.text(pos2(last_x, rect.center().y), Align2::RIGHT_CENTER, ago(p.last), regular(12.5), t.text3);
        }
    }
    // One button per row: what you'd do next. Stopped rows show it on hover, live rows always.
    let live = state != "stopped";
    let reveal = if live { 1.0 } else { r.hover };
    if reveal > 0.01 {
        let area = Rect::from_min_max(pos2(rect.right() - ACTIONS_W, rect.top()), pos2(rect.right() - 8.0, rect.bottom()));
        ui.scope_builder(egui::UiBuilder::new().max_rect(area).layout(egui::Layout::right_to_left(egui::Align::Center)), |ui| {
            ui.multiply_opacity(reveal);
            ui.spacing_mut().item_spacing.x = 4.0;
            if moving {
                btn(ui, None, if state == "stopping" { "Stopping…" } else { "Starting…" }, Kind::Secondary, Size::Md, true, true);
            } else if crashed {
                if button(ui, "See why", Kind::DangerSoft, Size::Md).clicked() {
                    app.open_project(&p.id, 1);
                    open_row = false;
                }
            } else if live {
                if button(ui, "Stop", Kind::Secondary, Size::Md).clicked() {
                    app.stop(p, None);
                    open_row = false;
                }
                if let Some(u) = p.url()
                    && button_icon(ui, icon_external, "Open", Kind::Secondary, Size::Md).on_hover_text(&u).clicked()
                {
                    app.open_web(&u);
                    open_row = false;
                }
            } else if !p.services.is_empty() && button_icon(ui, icon_play, "Start", Kind::Primary, Size::Md).clicked() {
                app.start(p, None);
                open_row = false;
            }
        });
    }
    if open_row {
        app.open_project(&p.id, 0);
    }
    ui.add_space(2.0);
}

/// "Add project": the folder, then the engine reads it. True when the dialog closes.
pub fn add_dialog(app: &mut App, ui: &mut egui::Ui) -> bool {
    let t = tok();
    let mut close = false;
    ui.set_width(460.0);
    ui.label(rt("Add a project", Type::Heading, t.text1));
    ui.add_space(4.0);
    let place = super::place_label(&super::engine_wsl());
    ui.label(rt(format!("The folder your code is in, on {place}. Forge reads it and works out how to run it."), Type::Body, t.text2));
    ui.add_space(12.0);
    let hint = if super::engine_wsl().is_some() || !cfg!(windows) { "~/projects/my-app" } else { r"C:\Users\me\projects\my-app" };
    let w = ui.available_width();
    let r = text_input(ui, app.field("add.path"), hint, w);
    if !r.has_focus() && app.field("add.path").is_empty() {
        r.request_focus();
    }
    let path = app.field("add.path").trim().to_string();
    let busy = app.busy("add");
    // The engine answered: the project is in the list.
    if let Some(v) = app.answer("add") {
        let id = v["id"].as_str().or(v["project"]["id"].as_str()).unwrap_or("").to_string();
        if !id.is_empty() {
            app.open_project(&id, 0);
        }
        return true;
    }
    ui.add_space(18.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let go = btn(ui, None, "Add project", Kind::Primary, Size::Md, !path.is_empty() && !busy, busy).clicked() || (!path.is_empty() && !busy && ui.input(|i| i.key_pressed(egui::Key::Enter)));
        if go {
            app.act("add", "POST", "/api/projects".into(), json!({"path": path}), "Project added.", &[]);
        }
        if ghost(ui, "Cancel").clicked() {
            close = true;
        }
    });
    close
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Svc;

    fn proj(id: &str, state: Option<&str>, last: i64) -> Proj {
        Proj { id: id.into(), name: id.into(), last, running: state == Some("running"), services: state.map(|s| vec![Svc { name: "web".into(), state: s.into(), ..Default::default() }]).unwrap_or_default(), ..Default::default() }
    }

    #[test]
    fn views_order_and_filter_the_rows() {
        let ps = vec![proj("zeta", None, 50), proj("alpha", Some("stopped"), 10), proj("mid", Some("running"), 1), proj("old", None, 0)];
        let ids = |v: Vec<Proj>| v.into_iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(ids(order(&ps, 0, "")), ["mid", "zeta", "alpha", "old"], "Recent: what runs, then the newest");
        assert_eq!(ids(order(&ps, 1, "")), ["alpha", "mid", "old", "zeta"], "All: by name");
        assert_eq!(ids(order(&ps, 2, "")), ["mid"], "Running: only what runs");
        assert_eq!(ids(order(&ps, 1, "ET")), ["zeta"], "search ignores case");
        assert_eq!(ids(order(&ps, 0, "web")), ["mid", "alpha"], "search looks at app names too");
    }

    #[test]
    fn recent_stops_at_its_cap_but_never_hides_what_runs() {
        let mut ps: Vec<Proj> = (0..30).map(|i| proj(&format!("p{i:02}"), None, i)).collect();
        assert_eq!(order(&ps, 0, "").len(), RECENT_CAP);
        for p in ps.iter_mut().take(20) {
            *p = proj(&p.id.clone(), Some("running"), 0);
        }
        assert_eq!(order(&ps, 0, "").len(), 20);
        assert_eq!(order(&ps, 0, "p").len(), 30, "a search looks at all of them");
    }

    #[test]
    fn many_names_read_as_one_line() {
        assert_eq!(names_line(&["A", "B"], 3), "A, B");
        assert_eq!(names_line(&["A", "B", "C", "D", "E"], 3), "A, B, C and 2 more");
    }
}
