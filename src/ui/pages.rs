//! The small pages: Databases (what Forge runs in Docker), Sharing (every link that is open) and Settings (the engine,
//! the look, the editor, git profiles, health and updates).

use super::theme::*;
use super::{App, Call, Dialog, Lead, enc, hairline, item, place_label, project, tilde};
use eframe::egui::{self, vec2};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// A database kind by its everyday name.
pub fn db_name(kind: &str) -> String {
    match kind {
        "postgres" => "PostgreSQL",
        "valkey" => "Valkey (Redis)",
        "redis" => "Redis",
        "mongo" => "MongoDB",
        "mysql" => "MySQL",
        "mailpit" => "Mailpit (test email)",
        "kafka" => "Kafka",
        "rabbitmq" => "RabbitMQ",
        "nats" => "NATS",
        "meilisearch" => "Meilisearch",
        "minio" => "MinIO (S3 storage)",
        "s3" => "S3 storage",
        "clickhouse" => "ClickHouse",
        "elasticsearch" => "Elasticsearch",
        "qdrant" => "Qdrant",
        "opensearch" => "OpenSearch",
        "localstack" => "LocalStack (AWS)",
        "temporal" => "Temporal",
        other => other,
    }
    .to_string()
}

fn failed(ui: &mut egui::Ui, v: &Value) -> bool {
    match v["error"].as_str() {
        Some(e) => {
            note(ui, e, tok().bad);
            true
        }
        None => false,
    }
}

pub fn databases(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    page_title(ui, "Databases", Some("Forge runs these in Docker and starts one when a project needs it. Nothing gets installed on your computer."));
    let Some(data) = app.fetch("containers", "/api/containers", Duration::from_secs(5)) else {
        skeleton_rows(ui, 5, 48.0);
        return;
    };
    if failed(ui, &data) {
        return;
    }
    page_scroll(ui, |ui| {
        if matches!(data["engine"].as_str(), None | Some("none")) {
            callout(Tone::Warn).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(rt("Docker isn't running", Type::Heading, t.text1));
                        ui.label(rt("Databases need Docker. Start it, then come back.", Type::Body, t.text2));
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let busy = app.busy("docker");
                        if btn(ui, None, "Start Docker", Kind::Secondary, Size::Md, !busy, busy).clicked() {
                            app.act("docker", "POST", "/api/docker/start".into(), json!({}), "Docker is starting.", &["containers"]);
                        }
                    });
                });
            });
            ui.add_space(12.0);
        }
        let mut list = data["containers"].as_array().cloned().unwrap_or_default();
        list.sort_by_key(|c| (c["running"] != true, db_name(c["kind"].as_str().unwrap_or(""))));
        let all = list.len();
        let q = if all > 0 { super::find::filter_row(app, ui, "find.databases", "Filter databases") } else { String::new() };
        list.retain(|c| super::find::hit(&q, &[&db_name(c["kind"].as_str().unwrap_or("")), c["kind"].as_str().unwrap_or(""), c["image"].as_str().unwrap_or("")]));
        card_fit(ui, |ui| {
            if list.is_empty() {
                ui.label(rt(if all > 0 { "No database matches." } else { "No databases available." }, Type::Body, t.text3));
            }
            for (i, c) in list.iter().enumerate() {
                if i > 0 {
                    hairline(ui);
                }
                let kind = c["kind"].as_str().unwrap_or("");
                let running = c["running"] == true;
                let key = format!("db:{kind}");
                let busy = app.busy(&key);
                let badge = running.then(|| format!("Port {}", c["port"].as_u64().unwrap_or(0)));
                let mut go = false;
                item(ui, Lead::Dot(if running { "running" } else { "stopped" }), &db_name(kind), badge.as_deref().map(|b| (b, Tone::Ok)), c["image"].as_str().unwrap_or(""), |ui| {
                    go = btn(ui, (!running).then_some(icon_play as Icon), if running { "Stop" } else { "Start" }, Kind::Secondary, Size::Sm, !busy, busy).clicked();
                });
                if go {
                    app.act(&key, "POST", format!("/api/containers/{}/{}", enc(kind), if running { "stop" } else { "start" }), json!({}), "", &["containers"]);
                }
            }
        });
        ui.add_space(24.0);
    });
}

pub fn sharing(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    page_title(ui, "Sharing", Some("Apps you are sharing right now, over your own Tailscale network."));
    let Some(data) = app.fetch("shares", "/api/shares", Duration::from_secs(8)) else {
        skeleton_rows(ui, 3, 48.0);
        return;
    };
    if failed(ui, &data) {
        return;
    }
    page_scroll(ui, |ui| {
        project::tailnet_note(ui, &data["tailnet"]);
        let shares = data["shares"].as_array().cloned().unwrap_or_default();
        if shares.is_empty() {
            empty_state(ui, icon_globe, "Nothing is shared", "Open a project, go to its Sharing tab and share an app with your other devices.", None);
            return;
        }
        let q = super::find::filter_row(app, ui, "find.shares", "Filter shares");
        let shares: Vec<Value> = shares.into_iter().filter(|s| super::find::hit(&q, &[s["projectName"].as_str().unwrap_or(""), s["serviceName"].as_str().unwrap_or(""), s["url"].as_str().unwrap_or("")])).collect();
        card_fit(ui, |ui| {
            if shares.is_empty() {
                ui.label(rt("No share matches.", Type::Body, t.text3));
            }
            for (i, s) in shares.iter().enumerate() {
                if i > 0 {
                    hairline(ui);
                }
                let title = [s["projectName"].as_str().unwrap_or(""), s["serviceName"].as_str().unwrap_or("")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" / ");
                project::share_row(app, ui, &title, s, "shares");
            }
        });
        if let Some(h) = data["tailnet"]["host"].as_str().filter(|_| data["tailnet"]["running"] == true) {
            ui.add_space(8.0);
            ui.label(rt(format!("This computer is {h} on your Tailscale network."), Type::Caption, t.text3));
        }
        ui.add_space(24.0);
    });
}

fn save_look(f: impl FnOnce(&mut crate::runtime::LocalConfig)) {
    let mut c = crate::runtime::load();
    f(&mut c);
    let _ = crate::runtime::save(&c);
}

pub fn settings(app: &mut App, ui: &mut egui::Ui) {
    page_title(ui, "Settings", None);
    page_scroll(ui, |ui| {
        let mut m = Masonry::begin(ui, "settings");
        m.item(ui, |ui| general_card(app, ui));
        m.item(ui, |ui| engine_card(app, ui));
        m.item(ui, look_card);
        m.item(ui, |ui| super::layout::card(app, ui));
        m.item(ui, |ui| health_card(app, ui));
        m.item(ui, |ui| super::vaultbackup::card(app, ui));
        m.item(ui, |ui| editor_card(app, ui));
        m.item(ui, |ui| super::packages::card(app, ui));
        // Installed packages' sections (Git profiles...).
        super::packages::settings_sections(app, ui, &mut m);
        m.item(ui, |ui| update_card(app, ui));
        m.end(ui);
        ui.add_space(24.0);
    });
}

fn engine_card(app: &mut App, ui: &mut egui::Ui) {
    let ctx = ui.ctx().clone();
    let settings = app.fetch("settings", "/api/settings", Duration::from_secs(60)).unwrap_or(Value::Null);
    card_fit(ui, |ui| {
        section(ui, "Forge's engine", Some("It runs your apps and databases and keeps your keys. One per computer."));
        let place = place_label(&super::engine_wsl());
        let mut sub = format!("Forge {} · port {}", env!("CARGO_PKG_VERSION"), app.port);
        if let Some(d) = settings["dataDir"].as_str() {
            sub.push_str(&format!(" · data in {}", tilde(d)));
        }
        let mut stop = false;
        item(ui, Lead::Dot("running"), &format!("Running on {place}"), None, &sub, |ui| {
            stop = button(ui, "Stop the engine", Kind::DangerSoft, Size::Sm).clicked();
        });
        if stop {
            app.dialog = Some(Dialog::Confirm {
                title: "Stop Forge's engine?".into(),
                text: "Every running app and database stops. Start it again from this window.".into(),
                yes: "Stop everything".into(),
                danger: true,
                call: Call { key: "engine-stop".into(), method: "POST", path: "/api/shutdown".into(), body: json!({}), done: String::new(), refresh: vec![] },
            });
        }
        // Windows can run the engine in WSL instead (asked once, off the frame: wsl.exe takes a moment).
        if cfg!(windows) && !cfg!(test) {
            let wsl = wsl_view(app, &ctx);
            let distros: Vec<String> = wsl["distros"].as_array().map(|a| a.iter().filter_map(|d| d.as_str().map(String::from)).collect()).unwrap_or_default();
            if !distros.is_empty() {
                hairline(ui);
                let current = crate::runtime::load().wsl.map(|w| w.distro);
                item(ui, Lead::None, "Where the engine runs", None, "Projects in WSL folders run best with the engine in WSL.", |ui| {
                    for d in distros.iter().rev() {
                        let on = current.as_deref() == Some(d.as_str());
                        if btn(ui, None, &format!("WSL: {d}"), if on { Kind::Primary } else { Kind::Secondary }, Size::Sm, !on, false).clicked() {
                            app.dialog = Some(Dialog::MoveEngine { to: Some(d.clone()) });
                        }
                    }
                    let on = current.is_none();
                    if btn(ui, None, "Windows", if on { Kind::Primary } else { Kind::Secondary }, Size::Sm, !on, false).clicked() {
                        app.dialog = Some(Dialog::MoveEngine { to: None });
                    }
                });
            }
        }
    });
}

/// The WSL distros on this computer: `{distros: [name]}`, read once off the frame.
fn wsl_view(app: &mut App, ctx: &egui::Context) -> Value {
    let mut g = app.sh.lock().unwrap();
    if let Some(v) = g.data.get("wsl") {
        return v.clone();
    }
    g.data.insert("wsl".into(), json!({}));
    let (sh, ctx) = (app.sh.clone(), ctx.clone());
    std::thread::spawn(move || {
        let names: Vec<String> = if crate::runtime::wsl_available() { crate::runtime::distros().unwrap_or_default().into_iter().filter(|d| d.version == 2).map(|d| d.name).collect() } else { vec![] };
        sh.lock().unwrap().data.insert("wsl".into(), json!({"distros": names}));
        ctx.request_repaint();
    });
    Value::Null
}

/// "Move the engine to …?". True when the dialog closes.
pub fn move_dialog(app: &mut App, ui: &mut egui::Ui, to: Option<String>) -> bool {
    let t = tok();
    let mut close = false;
    let place = to.as_ref().map(|d| format!("WSL ({d})")).unwrap_or_else(|| "Windows".into());
    ui.set_max_width(440.0);
    ui.label(rt(format!("Move the engine to {place}?"), Type::Heading, t.text1));
    ui.add_space(6.0);
    ui.label(rt("Running apps stop. Projects and keys stay where they are now, so the new place starts with its own list.", Type::Body, t.text2));
    ui.add_space(20.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        if button(ui, "Move the engine", Kind::Primary, Size::Md).clicked() {
            let (c, sh, ctx, port) = (app.c.clone(), app.sh.clone(), ui.ctx().clone(), app.port);
            sh.lock().unwrap().busy.insert("gate".into());
            std::thread::spawn(move || {
                let mut lines: Vec<String> = vec![];
                let r = crate::runtime::switch(&c, port, to.as_deref(), &mut |p| {
                    use crate::runtime::Progress;
                    if let Progress::Begin(s) | Progress::Line(s) | Progress::Note(s) = p {
                        lines.push(s);
                    }
                });
                let trust = c.check_trust();
                let mut g = sh.lock().unwrap();
                g.busy.remove("gate");
                g.trust = trust;
                g.data.clear();
                match r {
                    Ok(()) => g.toasts.push(("The engine moved.".into(), true, Instant::now())),
                    Err(e) => g.toasts.push((if lines.is_empty() { e } else { format!("{e} (after: {})", lines.join("; ")) }, false, Instant::now())),
                }
                drop(g);
                ctx.request_repaint();
            });
            close = true;
        }
        if ghost(ui, "Cancel").clicked() {
            close = true;
        }
    });
    close
}

/// Settings > General: which clock times are shown in.
fn general_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let engine = app.st().clock.clone();
    card_fit(ui, |ui| {
        section(ui, "General", None);
        tall_row(ui, |ui| {
            ui.label(rt("Times", Type::Body, t.text1));
            ui.add_space(12.0);
            let mut cur = usize::from(app.times_server);
            if segmented(ui, egui::Id::unique("times-zone"), &[("Local (this computer)", None), ("Server (engine's computer)", None)], &mut cur) {
                app.times_server = cur == 1;
                let v = if app.times_server { "server" } else { "local" }.to_string();
                save_look(|c| c.times = Some(v));
            }
        });
        let here = crate::tz::local_now().label();
        let there = engine.as_ref().map_or("not known yet".to_string(), |z| z.label());
        ui.label(rt(format!("This computer: {here} · Engine: {there}. Logs, activity and every other time use it; so does Today in log filters."), Type::Caption, t.text2));
    });
}

fn look_card(ui: &mut egui::Ui) {
    let t = tok();
    let ctx = ui.ctx().clone();
    let (cur, accent) = choice();
    card_fit(ui, |ui| {
        section(ui, "Look", None);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 12.0);
            let mut picks = vec![Choice::System];
            picks.extend(ThemeId::SHOWN.iter().map(|x| Choice::Fixed(*x)));
            for c in picks {
                let tip = match c {
                    Choice::System => "Match my computer".to_string(),
                    Choice::Fixed(th) => th.blurb().to_string(),
                };
                if theme_tile(ui, &ctx, c, cur == c).on_hover_text(tip).clicked() && cur != c {
                    set_choice(c, accent);
                    if c == Choice::System {
                        probe_os_theme(None);
                    }
                    save_look(|cfg| cfg.theme = Some(c.key().to_string()));
                }
            }
        });
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            ui.label(rt("Accent color", Type::Label, t.text1));
            ui.add_space(8.0);
            ui.spacing_mut().item_spacing.x = 6.0;
            for a in Accent::ALL {
                if accent_swatch(ui, a, accent == a).clicked() && accent != a {
                    set_choice(cur, a);
                    save_look(|cfg| cfg.accent = Some(a.key().to_string()));
                }
            }
            ui.add_space(8.0);
            ui.label(rt(accent.label(), Type::Body, t.text2));
        });
    });
}

/// ok, warn or bad for a check's level.
pub fn check_mark(level: &str) -> &'static str {
    match level {
        "ok" => "ok",
        "error" | "bad" | "fail" => "bad",
        _ => "warn",
    }
}

fn health_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    // The checks probe Docker and Tailscale (seconds on a cold start): the page draws first, this fills in.
    let data = app.fetch("doctor", "/api/setup/doctor", Duration::from_secs(120));
    card_fit(ui, |ui| {
        let checks: Vec<Value> = data.as_ref().and_then(|d| d["checks"].as_array().cloned()).unwrap_or_default();
        let (wrong, fine): (Vec<&Value>, Vec<&Value>) = checks.iter().partition(|c| check_mark(c["level"].as_str().unwrap_or("")) != "ok");
        ui.horizontal(|ui| {
            let r = ui.label(rt("Health", Type::Heading, t.text1));
            jump_check(&r, "Health");
            match &data {
                None => {
                    ui.label(rt("Checking this computer…", Type::Caption, t.text3));
                }
                Some(_) if wrong.is_empty() => {
                    badge(ui, "All good", Tone::Ok);
                }
                Some(_) => {
                    badge(ui, &if wrong.len() == 1 { "1 thing to look at".to_string() } else { format!("{} things to look at", wrong.len()) }, Tone::Warn);
                }
            }
            if !fine.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if app.show_passed { "Hide passed".to_string() } else { format!("Show {} passed", fine.len()) };
                    if button(ui, &label, Kind::Ghost, Size::Sm).clicked() {
                        app.show_passed = !app.show_passed;
                    }
                });
            }
        });
        let shown: Vec<&Value> = if app.show_passed { wrong.iter().chain(fine.iter()).copied().collect() } else { wrong };
        if !shown.is_empty() {
            ui.add_space(6.0);
        }
        for (i, c) in shown.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let lead = match check_mark(c["level"].as_str().unwrap_or("")) {
                "ok" => Lead::Icon(icon_check, t.ok),
                "bad" => Lead::Icon(icon_alert, t.bad),
                _ => Lead::Icon(icon_alert, t.warn),
            };
            item(ui, lead, c["title"].as_str().unwrap_or(""), None, c["text"].as_str().unwrap_or(""), |_| {});
        }
    });
}

fn editor_card(app: &mut App, ui: &mut egui::Ui) {
    let Some(settings) = app.fetch("settings", "/api/settings", Duration::from_secs(60)).filter(|s| s["error"].is_null()) else { return };
    if !app.fields.contains_key("editor") {
        *app.field("editor") = settings["editor"].as_str().unwrap_or("").to_string();
    }
    card_fit(ui, |ui| {
        section(ui, "Editor", None);
        let mut save = false;
        item(ui, Lead::None, "Command that opens a project", None, "For example code, cursor or zed.", |ui| {
            save = button(ui, "Save", Kind::Secondary, Size::Sm).clicked();
            text_input(ui, app.field("editor"), "code", 160.0);
        });
        if save {
            let editor = app.field("editor").trim().to_string();
            app.act("editor", "PATCH", "/api/settings".into(), json!({"editor": editor}), "Editor saved.", &["settings"]);
        }
    });
}

pub(crate) fn git_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let Some(data) = app.fetch("profiles", "/api/git/profiles", Duration::from_secs(30)) else { return };
    let Some(profiles) = data.as_array().cloned() else { return };
    if let Some(v) = app.answer("git-apply") {
        let written: Vec<&str> = v["written"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
        app.toast(if written.is_empty() { "Git already matches.".to_string() } else { format!("Written: {}", written.join(", ")) }, true);
    }
    card_fit(ui, |ui| {
        ui.horizontal(|ui| {
            let r = ui.label(rt("Git profiles", Type::Heading, t.text1));
            jump_check(&r, "Git profiles");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if button_icon(ui, icon_plus, "Add profile", Kind::Secondary, Size::Sm).clicked() {
                    for k in ["name", "who", "mail", "key", "dirs"] {
                        app.field(&format!("profile.{k}")).clear();
                    }
                    app.dialog = Some(Dialog::Profile { editing: false });
                }
                let busy = app.busy("git-apply");
                if !profiles.is_empty() && btn(ui, None, "Write to git", Kind::Ghost, Size::Sm, !busy, busy).on_hover_text("Writes these profiles to your git and SSH config").clicked() {
                    app.act("git-apply", "POST", "/api/git/apply".into(), json!({}), "", &["profiles"]);
                }
            });
        });
        ui.label(rt("A profile sets the git name, email and SSH key for the repos in a folder, like work and personal.", Type::Caption, t.text2));
        ui.add_space(6.0);
        for (i, p) in profiles.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let name = p["name"].as_str().unwrap_or("").to_string();
            let dirs: Vec<&str> = p["folderRules"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
            let mut sub = [p["authorName"].as_str().unwrap_or(""), p["authorEmail"].as_str().unwrap_or("")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ");
            if !dirs.is_empty() {
                sub.push_str(&format!(" · in {}", dirs.join(", ")));
            }
            let (mut edit, mut delete) = (false, false);
            item(ui, Lead::Icon(icon_branch, t.text3), &name, (p["keyExists"] == false).then_some(("No SSH key yet", Tone::Warn)), &sub, |ui| {
                delete = icon_button(ui, icon_x, "Delete this profile").clicked();
                edit = button(ui, "Edit", Kind::Secondary, Size::Sm).clicked();
            });
            if edit {
                *app.field("profile.name") = name.clone();
                *app.field("profile.who") = p["authorName"].as_str().unwrap_or("").to_string();
                *app.field("profile.mail") = p["authorEmail"].as_str().unwrap_or("").to_string();
                *app.field("profile.key") = p["keyPath"].as_str().unwrap_or("").to_string();
                *app.field("profile.dirs") = dirs.join(", ");
                app.sh.lock().unwrap().data.insert("profile-editing".into(), p.clone());
                app.dialog = Some(Dialog::Profile { editing: true });
            }
            if delete {
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Delete the {name} profile?"),
                    text: "Forge forgets it. Your git files change when you press Write to git.".into(),
                    yes: "Delete profile".into(),
                    danger: true,
                    call: Call { key: format!("profile:{name}"), method: "DELETE", path: format!("/api/git/profiles/{}", enc(&name)), body: json!({}), done: "Profile deleted.".into(), refresh: vec!["profiles".into()] },
                });
            }
        }
    });
}

/// A git profile's form. True when the dialog closes.
pub fn profile_dialog(app: &mut App, ui: &mut egui::Ui, editing: bool) -> bool {
    let t = tok();
    let mut close = false;
    ui.set_width(460.0);
    let title = if editing { format!("Edit {}", app.field("profile.name")) } else { "Add a git profile".to_string() };
    ui.label(rt(title, Type::Heading, t.text1));
    ui.add_space(10.0);
    let fields: [(&str, &str, &str, &str); 5] = [
        ("name", "Name", "work", "Lowercase letters, digits and dashes."),
        ("who", "Your name on commits", "Ada Lovelace", ""),
        ("mail", "Email on commits", "ada@example.com", ""),
        ("key", "SSH key", "~/.ssh/id_ed25519_work", "The private key's path. Forge never reads it."),
        ("dirs", "Folders", "~/projects/work", "Repos inside these folders use this profile. Separate with commas."),
    ];
    for (k, label, hint, help) in fields {
        if k == "name" && editing {
            continue;
        }
        ui.label(rt(label, Type::Label, t.text1));
        ui.add_space(2.0);
        let w = ui.available_width();
        text_input(ui, app.field(&format!("profile.{k}")), hint, w);
        if !help.is_empty() {
            ui.label(rt(help, Type::Caption, t.text3));
        }
        ui.add_space(8.0);
    }
    if app.answer("profile-save").is_some() {
        return true;
    }
    let busy = app.busy("profile-save");
    ui.add_space(10.0);
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let name = app.field("profile.name").trim().to_string();
        if btn(ui, None, "Save profile", Kind::Primary, Size::Md, !name.is_empty() && !busy, busy).clicked() {
            // What the form doesn't show (hosts, signing, rules by remote) stays as it was.
            let mut body = if editing { app.sh.lock().unwrap().data.get("profile-editing").cloned().unwrap_or(json!({})) } else { json!({}) };
            body["authorName"] = json!(app.field("profile.who").trim());
            body["authorEmail"] = json!(app.field("profile.mail").trim());
            body["keyPath"] = json!(app.field("profile.key").trim());
            body["folderRules"] = json!(app.field("profile.dirs").split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>());
            app.act("profile-save", "PUT", format!("/api/git/profiles/{}", enc(&name)), body, "Profile saved. Press Write to git to use it.", &["profiles"]);
        }
        if ghost(ui, "Cancel").clicked() {
            close = true;
        }
    });
    close
}

fn update_card(app: &mut App, ui: &mut egui::Ui) {
    let upd = app.st().update.clone();
    card_fit(ui, |ui| {
        section(ui, "Updates", None);
        let sub = if let Some(v) = upd["newVersion"].as_str() {
            format!("Forge {v} is ready to install.")
        } else if let Some(e) = upd["error"].as_str() {
            e.to_string()
        } else if upd["enabled"] == true {
            match upd["checkedAt"].as_i64() {
                Some(at) => format!("Up to date. Checked {}.", super::ago(at)),
                None => "Up to date.".to_string(),
            }
        } else {
            "This build installs updates by hand.".to_string()
        };
        let (mut install, mut check) = (false, false);
        let busy = app.busy("update");
        item(ui, Lead::None, &format!("Forge {}", upd["version"].as_str().unwrap_or(env!("CARGO_PKG_VERSION"))), None, &sub, |ui| {
            if upd["newVersion"].is_string() {
                install = btn(ui, None, "Install and restart", Kind::Primary, Size::Sm, !busy, busy).clicked();
            }
            if upd["enabled"] == true {
                check = btn(ui, None, "Check now", Kind::Secondary, Size::Sm, !busy, false).clicked();
            }
        });
        if install {
            app.act("update", "POST", "/api/update/install".into(), json!({}), "", &[]);
        }
        if check {
            app.act("update", "POST", "/api/update/check".into(), json!({}), "Checked for updates.", &[]);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn databases_and_checks_read_plainly() {
        assert_eq!(db_name("postgres"), "PostgreSQL");
        assert_eq!(db_name("something-new"), "something-new");
        assert_eq!(check_mark("ok"), "ok");
        assert_eq!(check_mark("error"), "bad");
        assert_eq!(check_mark("warning"), "warn");
        assert_eq!(check_mark(""), "warn", "an unknown level is looked at, not passed");
    }
}
