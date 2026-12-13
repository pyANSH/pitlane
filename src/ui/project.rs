//! One project: its apps (Overview), what they print (Logs), its keys by name (Keys) and its links (Sharing).

use super::theme::*;
use super::{App, Call, Dialog, Lead, Page, Proj, enc, hairline, item, tilde};
use eframe::egui::{self, Id, vec2};
use serde_json::{Value, json};
use std::time::Duration;

/// The core tabs; installed packages add theirs after these (`Package::project_tab`).
pub(crate) const TABS: [&str; 3] = ["Overview", "Logs", "Keys"];
/// The keys an agent asked for that show before "Show all".
const ASKS_SHOWN: usize = 6;

/// A state in plain words.
pub fn state_word(s: &str) -> &'static str {
    match s {
        "running" => "Running",
        "starting" => "Starting",
        "stopping" => "Stopping",
        "crashed" => "Stopped with an error",
        "down" => "Not responding",
        "degraded" => "Having trouble",
        _ => "Stopped",
    }
}

pub(crate) fn state_tone(s: &str) -> Tone {
    match s {
        "running" => Tone::Ok,
        "starting" | "stopping" | "degraded" => Tone::Warn,
        "crashed" | "down" => Tone::Bad,
        _ => Tone::Neutral,
    }
}

/// Log text without the terminal's colour codes.
pub fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            if it.peek() == Some(&'[') {
                it.next();
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

pub fn page(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let st = app.st();
    if ghost(ui, "‹  Projects").clicked() {
        app.page = Page::Projects;
        return;
    }
    ui.add_space(6.0);
    let Some(p) = app.project.as_ref().and_then(|id| st.project(id)).cloned() else {
        if st.version == 0 {
            skeleton_rows(ui, 4, 52.0);
        } else if empty_state(ui, icon_folder, "This project isn't in Forge any more", "It was removed, or its folder is gone.", Some("Back to projects")) {
            app.page = Page::Projects;
        }
        return;
    };
    let busy = app.busy(&format!("run:{}", p.id));
    let state = match (p.state(), busy) {
        ("stopped", true) => "starting",
        (s, _) => s,
    };
    let live = state != "stopped";
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.horizontal(|ui| {
                ui.label(job(&p.name, Type::Title, t.text1));
                ui.add_space(4.0);
                badge(ui, state_word(state), state_tone(state));
                if !matches!(p.run_env.as_str(), "" | "dev") {
                    badge(ui, &p.env_name(&p.run_env), if p.safety == "production" { Tone::Bad } else { Tone::Warn });
                }
            });
            let meta = [p.stack.clone(), tilde(&p.path)].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
            ui.add(egui::Label::new(rt(meta, Type::Caption, t.text2)).truncate());
            // Part of a group: its page has every project of it, Start all / Stop all and their logs together.
            if let Some(g) = st.group_of(&p.id)
                && button(ui, &format!("Group: {}  ›", g.name), Kind::Ghost, Size::Sm).on_hover_text("Every project of this group and all their logs in one view").clicked()
            {
                app.open_group(&g.id);
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if p.services.is_empty() {
                return;
            }
            if busy || matches!(state, "starting" | "stopping") {
                btn(ui, None, if state == "stopping" { "Stopping…" } else { "Starting…" }, Kind::Secondary, Size::Md, true, true);
            } else if live {
                if button_icon(ui, icon_stop, "Stop", Kind::Secondary, Size::Md).clicked() {
                    app.stop(&p, None);
                }
                if button_icon(ui, icon_restart, "Restart", Kind::Secondary, Size::Md).clicked() {
                    app.restart(&p);
                }
                if let Some(u) = p.url()
                    && button_icon(ui, icon_external, "Open", Kind::Primary, Size::Md).on_hover_text(&u).clicked()
                {
                    app.open_web(&u);
                }
            } else if button_icon(ui, icon_play, "Start", Kind::Primary, Size::Md).clicked() {
                app.start(&p, None);
            }
        });
    });
    ui.add_space(10.0);
    // Core tabs, then installed packages' tabs (Sharing...).
    let extra = super::packages::project_tabs(app);
    let mut tabs: Vec<(&str, bool)> = TABS.iter().map(|l| (*l, false)).collect();
    tabs.extend(extra.iter().map(|(l, _)| (*l, false)));
    let (_, clicked) = tab_bar(ui, Id::unique("project-tabs"), &tabs, Some(app.tab.min(tabs.len() - 1)));
    if let Some(k) = clicked {
        app.tab = k;
    }
    ui.add_space(14.0);
    match app.tab {
        1 => logs(app, ui, &p),
        2 => page_scroll(ui, |ui| keys(app, ui, &p)),
        k if k >= TABS.len() && k - TABS.len() < extra.len() => extra[k - TABS.len()].1.project_tab(app, ui, &p),
        _ => page_scroll(ui, |ui| overview(app, ui, &p)),
    }
}

/// The Sharing tab (the `share` package's project tab).
pub(crate) fn sharing_tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    page_scroll(ui, |ui| sharing(app, ui, p));
}

fn overview(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    // Red: the checkpoints package offers the last working version.
    let mut m = Masonry::begin(ui, "overview");
    m.wide(ui, |ui| {
        super::checkpoints::red_banner(app, ui, p);
        for n in &p.needs {
            callout(Tone::Warn).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(rt(format!("Needs {n} before it can start."), Type::Body, t.text1));
            });
        }
    });
    m.card(ui, |ui| {
        section(ui, if p.services.len() == 1 { "App" } else { "Apps" }, None);
        if p.services.is_empty() {
            ui.label(rt("Forge found nothing to run here. Ask your coding agent to set this project up in Forge: it can add the command and port.", Type::Body, t.text2));
        }
        let busy = app.busy(&format!("run:{}", p.id));
        for (i, s) in p.services.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let live = matches!(s.state.as_str(), "running" | "starting");
            let mut sub = s.command.clone();
            if let Some(port) = s.port {
                // Its local name instead of the port when the local-domains package serves one.
                sub = match super::local_domains::name_for(app, &p.id, &s.name) {
                    Some(n) => format!("{n} · {sub}"),
                    None => format!("port {port} · {sub}"),
                };
            }
            let (mut open, mut toggle) = (false, false);
            item(ui, Lead::Dot(s.shown()), &s.name, Some((state_word(s.shown()), state_tone(s.shown()))), &sub, |ui| {
                if live {
                    toggle = btn(ui, None, "Stop", Kind::Secondary, Size::Sm, !busy, false).clicked();
                    if s.url.is_some() && s.state == "running" {
                        open = button_icon(ui, icon_external, "Open", Kind::Secondary, Size::Sm).clicked();
                    }
                } else {
                    toggle = btn(ui, Some(icon_play), "Start", Kind::Secondary, Size::Sm, !busy, false).clicked();
                }
            });
            if open && let Some(u) = &s.url {
                app.open_web(u);
            }
            if toggle {
                if live { app.stop(p, Some(&s.name)) } else { app.start(p, Some(&s.name)) }
            }
        }
    });
    if p.envs.len() > 1 {
        m.card(ui, |ui| {
            section(ui, "Environment", Some("Which set of keys and settings the next start uses."));
            let items: Vec<(&str, Option<usize>)> = p.envs.iter().map(|e| (e.1.as_str(), None)).collect();
            let mut cur = p.envs.iter().position(|e| e.0 == p.run_env).unwrap_or(0);
            if segmented(ui, Id::unique(("env-pick", &p.id)), &items, &mut cur) {
                let (slug, name) = p.envs[cur].clone();
                app.act(&format!("env:{}", p.id), "POST", format!("/api/projects/{}/environment", enc(&p.id)), json!({"environment": slug, "select": true}), &format!("Now using {name}."), &[]);
            }
        });
    }
    m.card(ui, |ui| {
        section(ui, "Folder", None);
        let mut what: Option<&str> = None;
        item(ui, Lead::Icon(icon_folder, t.text3), &tilde(&p.path), None, "", |ui| {
            if button(ui, "Open terminal", Kind::Secondary, Size::Sm).clicked() {
                what = Some("terminal");
            }
            if button(ui, "Show in files", Kind::Secondary, Size::Sm).clicked() {
                what = Some("folder");
            }
            if button(ui, "Open in editor", Kind::Secondary, Size::Sm).clicked() {
                what = Some("editor");
            }
        });
        if let Some(w) = what {
            app.act(&format!("open:{}", p.id), "POST", format!("/api/projects/{}/open", enc(&p.id)), json!({"what": w}), "", &[]);
        }
        hairline(ui);
        let mut remove = false;
        item(ui, Lead::None, "Remove from Forge", None, "Forge forgets this project. The folder and its code stay where they are.", |ui| {
            remove = button(ui, "Remove", Kind::DangerSoft, Size::Sm).clicked();
        });
        if remove {
            app.dialog = Some(Dialog::Confirm {
                title: format!("Remove {} from Forge?", p.name),
                text: "Its apps stop and Forge forgets the project. The folder, its code and its databases stay. Any .env files Forge keeps for it go back into the folder.".into(),
                yes: "Remove project".into(),
                danger: true,
                call: Call { key: format!("remove:{}", p.id), method: "DELETE", path: format!("/api/projects/{}?restoreEnvFiles=1", enc(&p.id)), body: json!({}), done: format!("{} removed.", p.name), refresh: vec![] },
            });
        }
    });
    m.end(ui);
    ui.add_space(24.0);
}

fn logs(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    use super::logq;
    let t = tok();
    let many = p.services.len() > 1;
    let pick_key = format!("logs.svc:{}", p.id);
    let mut cur = p.services.iter().position(|s| &s.name == app.field(&pick_key)).map_or(0, |i| i + 1);
    let mut copy = false;
    tall_row(ui, |ui| {
        if many {
            let mut items: Vec<(&str, Option<usize>)> = vec![("All", None)];
            items.extend(p.services.iter().map(|s| (s.name.as_str(), None)));
            if segmented(ui, Id::unique(("logs-svc", &p.id)), &items, &mut cur) {
                *app.field(&pick_key) = if cur == 0 { String::new() } else { p.services[cur - 1].name.clone() };
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            copy = button(ui, "Copy", Kind::Ghost, Size::Sm).on_hover_text("Copy what is shown").clicked();
            toggle(ui, &mut app.follow_logs, "Follow");
        });
    });
    ui.add_space(6.0);
    let qkey = format!("logs:{}", p.id);
    let (q, m) = logq::bar(app, ui, &qkey, true);
    let m = m.ok();
    ui.add_space(8.0);
    let service = (cur > 0).then(|| p.services[cur - 1].name.clone());
    let live = {
        let mut g = app.sh.lock().unwrap();
        let want = Some((p.id.clone(), service.clone()));
        if g.log_of != want {
            g.log_of = want;
            g.logs.clear();
        }
        g.logs.clone()
    };
    // History: the engine searches its files (the last 14 days) with the same query.
    let (all, waiting, failed) = if q.history {
        let mut scope = format!("project={}", enc(&p.id));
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
    let scope = format!("{}|{}", q.history, service.as_deref().unwrap_or(""));
    let shown = logq::filter_cached(ui, &qkey, &all, &q, m.as_ref(), &scope, |_| true);
    if copy {
        ui.ctx().copy_text(shown.iter().map(|i| plain(&all[*i].text)).collect::<Vec<_>>().join("\n"));
        app.toast("Logs copied.", true);
    }
    let room = ui.available_rect_before_wrap();
    let frame = egui::Frame::new().fill(t.code_bg).corner_radius(10).inner_margin(egui::Margin::same(12));
    frame.show(ui, |ui| {
        ui.set_min_size(vec2(room.width() - 24.0, (room.height() - 32.0).max(120.0)));
        if shown.is_empty() {
            ui.centered_and_justified(|ui| {
                let words = if let Some(e) = &failed {
                    e.as_str()
                } else if waiting {
                    "Searching…"
                } else if !all.is_empty() || q.history {
                    logq::none_match(&q)
                } else if p.state() == "stopped" {
                    "Nothing yet. Start the project to see what it prints."
                } else {
                    "Waiting for the first line…"
                };
                ui.label(rt(words, Type::Body, if failed.is_some() { t.bad } else { t.text3 }));
            });
            return;
        }
        let mono = egui::FontId::monospace(12.5);
        let row_h = ui.fonts_mut(|f| f.row_height(&mono)) + 2.0;
        let names: Vec<&str> = p.services.iter().map(|s| s.name.as_str()).collect();
        egui::ScrollArea::both().auto_shrink([false, false]).stick_to_bottom(app.follow_logs).show_rows(ui, row_h, shown.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 2.0;
            // One line of text per row, as a terminal shows it (not a button's height).
            ui.spacing_mut().interact_size.y = row_h - 2.0;
            for l in shown[range].iter().map(|i| &all[*i]) {
                let color = match logq::level_rank(&l.level) {
                    2 => t.bad,
                    1 => t.warn,
                    _ => t.text1,
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    if l.ts > 0 {
                        ui.add(egui::Label::new(egui::RichText::new(super::clock::hms(l.ts as i64)).font(mono.clone()).color(t.text3))).on_hover_text(super::clock::date_time(l.ts as i64));
                    }
                    if many && service.is_none() {
                        let k = names.iter().position(|n| *n == l.service).unwrap_or(0) % t.series.len();
                        ui.add(egui::Label::new(egui::RichText::new(format!("{:<8}", l.service)).font(mono.clone()).color(t.series[k])).extend());
                    }
                    ui.add(egui::Label::new(logq::line_job(&plain(&l.text), color, &mono, m.as_ref())).extend());
                });
            }
        });
    });
}

fn keys(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let st = app.st();
    let envs: Vec<(String, String)> = if p.envs.is_empty() { vec![("dev".into(), "Development".into())] } else { p.envs.clone() };
    let env_key = format!("keys.env:{}", p.id);
    if app.field(&env_key).is_empty() {
        *app.field(&env_key) = if p.run_env.is_empty() { envs[0].0.clone() } else { p.run_env.clone() };
    }
    // A new environment: shown once the engine has it.
    if let Some(slug) = app.answer(&format!("env-new:{}", p.id)).and_then(|v| v["slug"].as_str().map(String::from)) {
        *app.field(&env_key) = slug;
    }
    let mut cur = envs.iter().position(|e| &e.0 == app.field(&env_key)).unwrap_or(0);
    let mode_key = format!("envs.mode:{}", p.id);
    tall_row(ui, |ui| {
        if envs.len() > 1 {
            let items: Vec<(&str, Option<usize>)> = envs.iter().map(|e| (e.1.as_str(), None)).collect();
            if segmented(ui, Id::unique(("keys-env", &p.id)), &items, &mut cur) {
                *app.field(&env_key) = envs[cur].0.clone();
                app.field(&mode_key).clear();
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if button_icon(ui, icon_plus, "New environment", Kind::Ghost, Size::Sm).on_hover_text("Its own set of keys, e.g. QA or Demo").clicked() {
                *app.field(&mode_key) = "new".into();
                app.field("envs.name").clear();
            }
            let (slug, name) = envs[cur].clone();
            // dev always stays (dev mode needs it); prod is the built-in production one.
            if !matches!(slug.as_str(), "dev" | "prod") && button(ui, "Delete", Kind::Ghost, Size::Sm).on_hover_text(format!("Delete {name} and its keys")).clicked() {
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Delete the {name} environment?"),
                    text: format!("Forge forgets {name} and every key {} has in it. Other environments keep theirs. This can't be undone.", p.name),
                    yes: "Delete environment".into(),
                    danger: true,
                    call: Call { key: format!("env-del:{}", p.id), method: "DELETE", path: format!("/api/projects/{}/environments/{}", enc(&p.id), enc(&slug)), body: json!({}), done: format!("{name} deleted."), refresh: vec![] },
                });
            }
            if button(ui, "Rename", Kind::Ghost, Size::Sm).clicked() {
                *app.field(&mode_key) = "rename".into();
                *app.field("envs.name") = name;
            }
        });
    });
    ui.add_space(8.0);
    let (env, env_name) = envs[cur].clone();
    env_form(app, ui, p, &mode_key, &env, &env_name);
    ui.add_space(4.0);
    let data_key = format!("env:{}:{env}", p.id);
    let base = format!("/api/projects/{}/env", enc(&p.id));
    let data = app.fetch(&data_key, &format!("{base}?env={}", enc(&env)), Duration::from_secs(15));
    let save = |app: &mut App, name: &str, value: String| {
        app.act(&format!("key:{name}"), "PUT", format!("{base}/{}", enc(name)), json!({"env": env, "value": value}), &format!("{name} saved."), &[&data_key]);
    };
    // What an agent waits for: the person types the value, the agent only ever learns that it is there.
    let wants: Vec<_> = st.wants.iter().filter(|w| w.project == p.id).cloned().collect();
    if !wants.is_empty() {
        callout(Tone::Warn).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(rt(format!("Your agent needs {} key{}", wants.len(), if wants.len() == 1 { "" } else { "s" }), Type::Heading, t.text1));
            ui.label(rt("Type each value here. Your agent sees only that the key exists, never the value.", Type::Caption, t.text2));
            ui.add_space(8.0);
            // A few at a time: many asks of one project stay one short box until the person wants them all.
            let all = app.field("keys.asks.all") == "1";
            let name_w = (ui.available_width() * 0.32).clamp(140.0, 300.0);
            for w in wants.iter().take(if all { wants.len() } else { ASKS_SHOWN }) {
                let fk = format!("want:{}", w.name);
                let busy = app.busy(&format!("key:{}", w.name));
                ui.horizontal(|ui| {
                    ui.allocate_ui_with_layout(vec2(name_w, 32.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_min_width(name_w);
                        ui.add(egui::Label::new(egui::RichText::new(&w.name).font(egui::FontId::monospace(12.5)).color(t.text1)).truncate()).on_hover_text(if w.why.is_empty() { w.name.clone() } else { format!("{}: {}", w.name, w.why) });
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let filled = !app.field(&fk).is_empty();
                        let go = btn(ui, None, "Save", if filled { Kind::Primary } else { Kind::Secondary }, Size::Sm, filled && !busy, busy).clicked();
                        let width = ui.available_width() - 8.0;
                        let r = ui.add(egui::TextEdit::singleline(app.field(&fk)).password(true).hint_text(if w.why.is_empty() { "Value" } else { w.why.as_str() }).desired_width(width).margin(vec2(10.0, 6.0)));
                        if go || (filled && r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                            let v = std::mem::take(app.field(&fk));
                            save(app, &w.name, v);
                        }
                    });
                });
                ui.add_space(2.0);
            }
            if wants.len() > ASKS_SHOWN {
                ui.add_space(4.0);
                let label = if all { "Show fewer".to_string() } else { format!("Show all {}", wants.len()) };
                if button(ui, &label, Kind::Ghost, Size::Sm).clicked() {
                    *app.field("keys.asks.all") = if all { String::new() } else { "1".into() };
                }
            }
        });
        ui.add_space(12.0);
    }
    card_fit(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(rt(format!("Keys in {env_name}"), Type::Heading, t.text1));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if button_icon(ui, icon_plus, "Add key", Kind::Secondary, Size::Sm).clicked() {
                    *app.field("keys.adding") = "1".into();
                }
                if button(ui, "Paste a .env file", Kind::Ghost, Size::Sm).clicked() {
                    app.field("paste.text").clear();
                    app.dialog = Some(Dialog::PasteKeys { project: p.id.clone(), env: env.clone() });
                }
                if button(ui, "Export as a file", Kind::Ghost, Size::Sm).clicked() {
                    app.sh.lock().unwrap().data.remove("export-pick");
                    app.dialog = Some(Dialog::ExportKeys { project: p.id.clone(), env: env.clone() });
                }
            });
        });
        ui.label(rt("Forge keeps the values sealed and gives them to your apps when they start. Agents see names only.", Type::Caption, t.text2));
        ui.add_space(8.0);
        if app.field("keys.adding") == "1" {
            ui.horizontal(|ui| {
                let w = ui.available_width();
                text_input(ui, app.field("keys.new.name"), "NAME", (w * 0.3).max(120.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ghost(ui, "Cancel").clicked() {
                        app.field("keys.adding").clear();
                    }
                    let name = app.field("keys.new.name").trim().to_string();
                    let ok = !name.is_empty() && !app.field("keys.new.value").is_empty();
                    let go = btn(ui, None, "Save", Kind::Primary, Size::Sm, ok, false).clicked();
                    let width = ui.available_width() - 8.0;
                    ui.add(egui::TextEdit::singleline(app.field("keys.new.value")).password(true).hint_text("Value").desired_width(width).margin(vec2(10.0, 7.0)));
                    if go {
                        let v = std::mem::take(app.field("keys.new.value"));
                        app.field("keys.new.name").clear();
                        app.field("keys.adding").clear();
                        save(app, &name, v);
                    }
                });
            });
            ui.add_space(8.0);
        }
        let Some(data) = data else {
            skeleton_rows(ui, 3, 36.0);
            return;
        };
        if let Some(e) = data["error"].as_str() {
            note(ui, e, t.bad);
            return;
        }
        let mut names: Vec<(String, u64)> = data["names"].as_array().map(|a| a.iter().map(|k| (k["name"].as_str().unwrap_or("").to_string(), k["length"].as_u64().unwrap_or(0))).collect()).unwrap_or_default();
        names.sort();
        let all = names.len();
        // A filter by name (never by value: the window has no values to look in).
        if all > 6 || !app.field(&format!("keys.find:{}", p.id)).is_empty() {
            let q = super::find::filter_row(app, ui, &format!("keys.find:{}", p.id), "Filter keys by name");
            names.retain(|(n, _)| super::find::hit(&q, &[n]));
        }
        if names.is_empty() {
            ui.add_space(8.0);
            ui.label(rt(if all > 0 { "No key name matches.".to_string() } else { format!("No keys in {env_name} yet.") }, Type::Body, t.text3));
            ui.add_space(4.0);
        }
        for (i, (name, len)) in names.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let editing = app.field("keys.edit") == name;
            ui.horizontal(|ui| {
                ui.set_min_height(38.0);
                let name_w = (ui.available_width() * 0.4).clamp(140.0, 360.0);
                ui.allocate_ui_with_layout(vec2(name_w, 32.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.set_min_width(name_w);
                    ui.add(egui::Label::new(egui::RichText::new(name).font(egui::FontId::monospace(12.5)).color(t.text1)).truncate());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if editing {
                        if ghost(ui, "Cancel").clicked() {
                            app.field("keys.edit").clear();
                            app.field("keys.edit.value").clear();
                        }
                        let filled = !app.field("keys.edit.value").is_empty();
                        let go = btn(ui, None, "Save", Kind::Primary, Size::Sm, filled, false).clicked();
                        let width = ui.available_width() - 8.0;
                        let r = ui.add(egui::TextEdit::singleline(app.field("keys.edit.value")).password(true).hint_text("New value").desired_width(width).margin(vec2(10.0, 6.0)));
                        if !r.has_focus() && !filled {
                            r.request_focus();
                        }
                        if go {
                            let v = std::mem::take(app.field("keys.edit.value"));
                            app.field("keys.edit").clear();
                            save(app, name, v);
                        }
                    } else {
                        if icon_button(ui, icon_x, "Delete this key").clicked() {
                            app.dialog = Some(Dialog::Confirm {
                                title: format!("Delete {name}?"),
                                text: format!("Forge forgets its value in {env_name}. Apps that read it stop getting it at their next start."),
                                yes: "Delete key".into(),
                                danger: true,
                                call: Call { key: format!("key:{name}"), method: "DELETE", path: format!("{base}/{}?env={}", enc(name), enc(&env)), body: json!({}), done: format!("{name} deleted."), refresh: vec![data_key.clone()] },
                            });
                        }
                        if button(ui, "Replace", Kind::Ghost, Size::Sm).clicked() {
                            *app.field("keys.edit") = name.clone();
                            app.field("keys.edit.value").clear();
                        }
                        ui.label(rt(format!("••••••••  {len} characters"), Type::Caption, t.text3));
                    }
                });
            });
        }
    });
    ui.add_space(24.0);
}

/// New environment / Rename, under the environment picker of the Keys tab.
fn env_form(app: &mut App, ui: &mut egui::Ui, p: &Proj, mode_key: &str, env: &str, env_name: &str) {
    let t = tok();
    let mode = app.field(mode_key).clone();
    if !matches!(mode.as_str(), "new" | "rename") {
        return;
    }
    let safety_key = "envs.safety";
    card_fit(ui, |ui| {
        let new = mode == "new";
        ui.label(rt(if new { "New environment".to_string() } else { format!("Rename {env_name}") }, Type::Heading, t.text1));
        ui.label(rt(
            if new { "Its own set of keys, picked wherever you choose where the project runs. Starts empty." } else { "Only the name changes: its keys stay." },
            Type::Caption,
            t.text2,
        ));
        ui.add_space(8.0);
        let mut safety: usize = if app.field(safety_key) == "shared" { 1 } else { 0 };
        let mut go = false;
        ui.horizontal(|ui| {
            text_input(ui, app.field("envs.name"), if new { "Name, e.g. QA or Demo" } else { "New name" }, 220.0);
            if new {
                ui.add_space(6.0);
                if segmented(ui, Id::unique(("env-safety", &p.id)), &[("Local", None), ("Shared", None)], &mut safety) {
                    *app.field(safety_key) = if safety == 1 { "shared".into() } else { String::new() };
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ghost(ui, "Cancel").clicked() {
                    app.field(mode_key).clear();
                }
                let name = app.field("envs.name").trim().to_string();
                let ok = !name.is_empty() && name.chars().count() <= 60;
                go = btn(ui, None, if new { "Create" } else { "Save" }, Kind::Primary, Size::Sm, ok, false).clicked();
            });
        });
        if new {
            ui.label(rt(
                if safety == 1 { "Shared: its databases are used by others, so Forge never runs setup steps there. Agents can start it." } else { "Local: like dev, on this computer. Agents can start it. Only production asks you first." },
                Type::Caption,
                t.text3,
            ));
        }
        if go {
            let name = app.field("envs.name").trim().to_string();
            app.field(mode_key).clear();
            if new {
                let body = json!({"name": name, "safety": if safety == 1 { "shared" } else { "local" }});
                app.act(&format!("env-new:{}", p.id), "POST", format!("/api/projects/{}/environments", enc(&p.id)), body, &format!("{name} added."), &[]);
            } else {
                app.act(&format!("env-rename:{}", p.id), "PUT", format!("/api/projects/{}/environments/{}", enc(&p.id), enc(env)), json!({"name": name}), &format!("Now called {name}."), &[]);
            }
        }
    });
}

/// "Paste a .env file". True when the dialog closes.
pub fn paste_dialog(app: &mut App, ui: &mut egui::Ui, project: &str, env: &str) -> bool {
    let t = tok();
    let mut close = false;
    ui.set_width(520.0);
    ui.label(rt("Paste a .env file", Type::Heading, t.text1));
    ui.add_space(4.0);
    ui.label(rt("Each NAME=value line becomes a key. A key that already exists gets the new value.", Type::Body, t.text2));
    ui.add_space(12.0);
    egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
        ui.add(egui::TextEdit::multiline(app.field("paste.text")).font(egui::FontId::monospace(12.5)).hint_text("API_KEY=...\nDATABASE_URL=...").desired_width(f32::INFINITY).desired_rows(10).margin(vec2(10.0, 8.0)));
    });
    if let Some(v) = app.answer("paste") {
        let n = v["imported"].as_u64().unwrap_or(0);
        app.toast(format!("{n} key{} saved.", if n == 1 { "" } else { "s" }), true);
        app.field("paste.text").clear();
        return true;
    }
    let busy = app.busy("paste");
    ui.add_space(18.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let filled = !app.field("paste.text").trim().is_empty();
        if btn(ui, None, "Save keys", Kind::Primary, Size::Md, filled && !busy, busy).clicked() {
            let text = app.field("paste.text").clone();
            let refresh = format!("env:{project}:{env}");
            app.act("paste", "POST", format!("/api/projects/{}/env/paste", enc(project)), json!({"env": env, "text": text}), "", &[&refresh]);
        }
        if ghost(ui, "Cancel").clicked() {
            app.field("paste.text").clear();
            close = true;
        }
    });
    close
}

/// "Export as a file": the two options, then the system's save dialog (off the frame), then a yes. The engine writes
/// the file; the window never sees a value. True when the dialog closes.
pub fn export_dialog(app: &mut App, ui: &mut egui::Ui, project: &str, env: &str) -> bool {
    use super::savedialog::{Picked, export_body, pick, start_dir};
    let t = tok();
    let env_name = app.st().project(project).map(|p| p.env_name(env)).unwrap_or_else(|| env.to_string());
    let mut inherited = app.field("export.noinh").is_empty();
    let mut overwrite = !app.field("export.over").is_empty();
    // The save dialog answered: a yes first, with the path in full.
    let answer = app.sh.lock().unwrap().data.remove("export-pick");
    if let Some(r) = answer {
        match r["path"].as_str() {
            Some(path) => {
                let picked = Picked::from_dialog(path);
                app.dialog = Some(Dialog::Confirm {
                    title: "Write the values to a file?".into(),
                    text: format!("Write the values of {env_name} in plain text to {}? Keep that file out of git and delete it when done.", picked.shown()),
                    yes: "Write the file".into(),
                    danger: true,
                    call: Call {
                        key: "export".into(),
                        method: "POST",
                        path: format!("/api/projects/{}/env/export", enc(project)),
                        body: export_body(env, &picked, super::engine_wsl().is_some(), inherited, overwrite),
                        done: format!("Saved to {}. Keep it out of git and delete it when done.", picked.shown()),
                        refresh: vec![],
                    },
                });
                return false;
            }
            None => {
                if let Some(e) = r["error"].as_str() {
                    app.toast(e, false);
                }
            }
        }
    }
    let mut close = false;
    ui.set_width(460.0);
    ui.label(rt("Export as a file", Type::Heading, t.text1));
    ui.add_space(4.0);
    ui.label(rt(format!("Writes the values of {env_name} in plain text: keep the file out of git and delete it when done. You pick where it goes."), Type::Body, t.text2));
    ui.add_space(14.0);
    toggle(ui, &mut inherited, "With inherited values");
    ui.add_space(2.0);
    toggle(ui, &mut overwrite, "Overwrite a file that is already there");
    *app.field("export.noinh") = if inherited { String::new() } else { "1".into() };
    *app.field("export.over") = if overwrite { "1".into() } else { String::new() };
    let busy = app.busy("export-pick");
    ui.add_space(20.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if btn(ui, None, if busy { "Waiting for the save dialog…" } else { "Choose where to save…" }, Kind::Primary, Size::Md, !busy, busy).clicked() {
            let (sh, ctx) = (app.sh.clone(), app.ctx.clone());
            sh.lock().unwrap().busy.insert("export-pick".into());
            let name = format!("{project}-{env}.env");
            std::thread::spawn(move || {
                let dir = start_dir().to_string_lossy().into_owned();
                let v = match pick(&dir, &name) {
                    Ok(Some(p)) => json!({"path": p.shown()}),
                    Ok(None) => json!({"cancelled": true}),
                    Err(e) => json!({"error": e}),
                };
                let mut g = sh.lock().unwrap();
                g.busy.remove("export-pick");
                g.data.insert("export-pick".into(), v);
                drop(g);
                ctx.request_repaint();
            });
        }
        if ghost(ui, "Cancel").clicked() {
            close = true;
        }
    });
    close
}

/// The note every sharing page shows while Tailscale isn't there.
pub fn tailnet_note(ui: &mut egui::Ui, tailnet: &Value) {
    if tailnet.is_null() || tailnet["running"] == true {
        return;
    }
    let t = tok();
    callout(Tone::Warn).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(rt("Tailscale isn't running on this computer", Type::Heading, t.text1));
        let why = tailnet["error"].as_str().map(|e| format!(" ({e})")).unwrap_or_default();
        ui.label(rt(format!("Sharing uses your own Tailscale network. Install Tailscale and sign in, then come back.{why}"), Type::Body, t.text2));
    });
    ui.add_space(12.0);
}

/// One shared link: where it goes, Copy, Stop.
pub fn share_row(app: &mut App, ui: &mut egui::Ui, title: &str, share: &Value, refresh: &str) {
    let t = tok();
    let ctx = ui.ctx().clone();
    let url = share["url"].as_str().unwrap_or("").to_string();
    let id = share["id"].as_str().unwrap_or("").to_string();
    let (mut copy, mut stop) = (false, false);
    item(ui, Lead::Icon(icon_link, t.ok), title, None, &url, |ui| {
        stop = button(ui, "Stop sharing", Kind::DangerSoft, Size::Sm).clicked();
        copy = button(ui, "Copy link", Kind::Secondary, Size::Sm).clicked();
    });
    if copy {
        ctx.copy_text(url);
        app.toast("Link copied.", true);
    }
    if stop {
        app.act(&format!("share:{id}"), "DELETE", format!("/api/shares/{}", enc(&id)), json!({}), "Sharing stopped.", &[refresh, "shares"]);
    }
}

fn sharing(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let ctx = ui.ctx().clone();
    let key = format!("sharing:{}", p.id);
    let Some(data) = app.fetch(&key, &format!("/api/projects/{}/sharing", enc(&p.id)), Duration::from_secs(8)) else {
        skeleton_rows(ui, 3, 48.0);
        return;
    };
    if let Some(e) = data["error"].as_str() {
        note(ui, e, t.bad);
        return;
    }
    let tailnet = &data["tailnet"];
    tailnet_note(ui, tailnet);
    // A link just made: on the clipboard at once.
    if let Some(v) = app.answer("share")
        && let Some(u) = v["url"].as_str()
    {
        ctx.copy_text(u.to_string());
        app.toast("Shared. Link copied.", true);
    }
    card_fit(ui, |ui| {
        let host = tailnet["host"].as_str().filter(|_| tailnet["running"] == true);
        section(ui, "Share on your Tailscale", host.map(|h| format!("This computer is {h}. Only your own devices on Tailscale can open a link.")).as_deref());
        let list = data["services"].as_array().cloned().unwrap_or_default();
        if list.is_empty() {
            ui.label(rt("This project has no app to share.", Type::Body, t.text3));
        }
        let busy = app.busy("share");
        for (i, s) in list.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let name = s["name"].as_str().unwrap_or("");
            if s["share"].is_object() {
                share_row(app, ui, name, &s["share"], &key);
                continue;
            }
            let state = s["state"].as_str().unwrap_or("stopped");
            let can = s["port"].as_u64().is_some() && s["internalOnly"] != true;
            let sub = if s["port"].as_u64().is_none() {
                "No port to share"
            } else if s["internalOnly"] == true {
                "Kept on this computer only"
            } else if state == "running" {
                "Not shared"
            } else {
                "Not running. A link works once it runs."
            };
            let mut go = false;
            item(ui, Lead::Dot(state), name, None, sub, |ui| {
                if can {
                    go = btn(ui, Some(icon_link), "Share", Kind::Secondary, Size::Sm, tailnet["running"] == true && !busy, busy).clicked();
                }
            });
            if go {
                let sid = s["id"].as_str().unwrap_or("");
                app.act("share", "POST", format!("/api/services/{}/share", enc(sid)), json!({"kind": "internal", "hours": 24}), "", &[&key, "shares"]);
            }
        }
    });
    ui.add_space(8.0);
    ui.label(rt("A link opens the app from your other devices on Tailscale. Links end after 24 hours.", Type::Caption, t.text3));
    ui.add_space(24.0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_text_loses_its_colour_codes() {
        assert_eq!(plain("\u{1b}[32mready\u{1b}[0m in 3s"), "ready in 3s");
        assert_eq!(plain("a\tb\u{7}"), "a    b");
        assert_eq!(plain("plain"), "plain");
    }

    #[test]
    fn states_in_plain_words() {
        assert_eq!(state_word("crashed"), "Stopped with an error");
        assert_eq!(state_word("anything else"), "Stopped");
    }
}
