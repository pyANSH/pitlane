//! The agents and automation packages in the window: Settings > Agents (connect Claude Code / T3 Code with a preview,
//! the agentic workflow per job kind, the agent limit), Settings > Automation (switches per event), and the project
//! tab "Activity" (agent jobs with their threads, automation offers, the timeline with Undo). Also what other
//! screens use to hand a brief to an agent: [`startable`], [`tool_buttons`], [`job_line`], [`handoff`] ("Start in
//! T3 Code" / "Start in Claude Code" first, "Copy brief" as the fallback).

use super::theme::*;
use super::{App, Lead, Proj, ago, enc, hairline, item};
use eframe::egui::{self, Id};
use serde_json::{Value, json};
use std::time::Duration;

const KIND_LABELS: &[(&str, &str)] = &[("setup", "Setup"), ("crash_fix", "Crash fix"), ("qa", "QA review"), ("merge_conflict", "Merge conflicts"), ("dep_update", "Dependency updates"), ("try_again", "Try again")];
const TOOLS: &[(&str, &str)] = &[("preferred", "Preferred"), ("t3", "T3 Code"), ("claude-code", "Claude Code"), ("none", "Nobody")];
const EFFORTS: &[&str] = &["default", "low", "medium", "high", "xhigh", "max"];

/// Agent tools: (id the engine takes, label, key in `GET /api/agents` `reach`).
pub const STARTABLE: &[(&str, &str, &str)] = &[("t3", "T3 Code", "t3"), ("claude-code", "Claude Code", "claude")];

/// Job states with an agent on it.
pub const ACTIVE: &[&str] = &["starting", "running", "waiting"];

/// The agent tools Forge can start from here (preferred first): `(id, label)`, and why none can when the list is
/// empty.
pub fn startable(app: &mut App) -> (Vec<(&'static str, &'static str)>, Option<String>) {
    if !super::packages::installed(app).iter().any(|p| p.name() == "agents") {
        return (vec![], Some("Install the Agents package (Settings > Packages) to start T3 Code or Claude Code from here.".into()));
    }
    let Some(v) = app.fetch("agents", "/api/agents", Duration::from_secs(15)) else { return (vec![], Some("Asking Forge which agents are here…".into())) };
    let mut out: Vec<(&'static str, &'static str)> = STARTABLE.iter().filter(|(_, _, k)| v["reach"][*k]["available"] == true).map(|(id, l, _)| (*id, *l)).collect();
    let pref = v["settings"]["preferred"].as_str().unwrap_or("");
    out.sort_by_key(|(id, _)| *id != pref);
    if !out.is_empty() {
        return (out, None);
    }
    let why: Vec<String> = STARTABLE.iter().map(|(_, l, k)| format!("{l}: {}", v["reach"][*k]["why"].as_str().unwrap_or("not found").trim_end_matches('.'))).collect();
    (out, Some(format!("Neither agent can be started here ({}).", why.join("; "))))
}

/// "<verb> T3 Code" / "<verb> Claude Code" (the first, the preferred one, as the main button); the tool picked.
pub fn tool_buttons(ui: &mut egui::Ui, tools: &[(&'static str, &'static str)], verb: &str, busy: bool) -> Option<&'static str> {
    let mut picked = None;
    for (i, (id, label)) in tools.iter().enumerate() {
        let kind = if i == 0 { Kind::Primary } else { Kind::Secondary };
        if btn(ui, Some(icon_play as Icon), &format!("{verb} {label}"), kind, Size::Sm, !busy, busy && i == 0).clicked() {
            picked = Some(*id);
        }
    }
    picked
}

/// How long since `at_ms`: "12 s", "3 min 05 s", "1 h 02 min".
pub fn elapsed(at_ms: i64) -> String {
    let s = ((crate::logs::now_ms() as i64 - at_ms) / 1000).max(0);
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min {:02} s", s / 60, s % 60),
        _ => format!("{} h {:02} min", s / 3600, (s % 3600) / 60),
    }
}

pub fn tool_label(id: &str) -> &'static str {
    match id {
        "t3" => "T3 Code",
        "claude-code" => "Claude Code",
        _ => "an agent",
    }
}

/// A job's state in words.
pub fn job_words(st: &str) -> &'static str {
    match st {
        "starting" => "Starting…",
        "running" => "Working…",
        "waiting" => "Waiting for your answer",
        "queued" => "Queued (the project's agent limit is reached)",
        "done" => "Finished",
        "failed" => "Stopped with an error",
        "cancelled" => "Stopped",
        "manual" => "Not started",
        _ => "",
    }
}

/// The agent job on something: a spinner while it runs, "Opened in T3 Code: <title>", its state and time, and
/// "Open in T3 Code" / "Stop". `refresh`: what to read again after Stop.
pub fn job_line(app: &mut App, ui: &mut egui::Ui, job: &Value, refresh: &[&str]) {
    let t = tok();
    let st = job["status"].as_str().unwrap_or("");
    let tool = tool_label(job["tool"].as_str().unwrap_or(""));
    let title = job["title"].as_str().unwrap_or("");
    let active = ACTIVE.contains(&st);
    let id = job["id"].as_str().unwrap_or("").to_string();
    let (mut open, mut stop) = (false, false);
    let head = match (st, job["tool"].as_str()) {
        ("failed", _) if job["thread"].is_null() => format!("{tool} couldn't start: {title}"),
        (_, Some("t3")) => format!("Opened in T3 Code: {title}"),
        (_, Some("claude-code")) => format!("Claude Code, in the background: {title}"),
        _ => title.to_string(),
    };
    let since = job["createdAt"].as_i64().unwrap_or(0);
    let when = if active { elapsed(since) } else { ago(job["updatedAt"].as_i64().unwrap_or(since)) };
    // Two lines: what and where, then its state with Open / Stop (one line cut the title and the buttons short).
    ui.horizontal(|ui| {
        if active {
            spinner(ui, 16.0, t.accent);
        }
        ui.add(egui::Label::new(rt(head, Type::Label, t.text1)).truncate());
    });
    ui.horizontal(|ui| {
        badge(ui, &format!("{} · {when}", job_words(st)), status_tone(st));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if active {
                stop = btn(ui, None, "Stop", Kind::Ghost, Size::Sm, !app.busy(&format!("job:{id}")), false).clicked();
            }
            if job["link"].as_str().is_some_and(|l| l.starts_with("http")) {
                open = button_icon(ui, icon_external, &format!("Open in {tool}"), Kind::Secondary, Size::Sm).clicked();
            }
        });
    });
    if let Some(x) = job["error"].as_str() {
        note(ui, x, tok().warn);
    }
    if open && let Some(l) = job["link"].as_str() {
        app.open_web(l);
    }
    if stop {
        app.act(&format!("job:{id}"), "POST", format!("/api/agents/jobs/{id}/cancel"), json!({}), "Stopped.", refresh);
    }
}

/// A brief handed to an agent: the agent job on it (`job`: its id, a job of the agents package) with its live state,
/// or "Start in T3 Code" / "Start in Claude Code" while nobody took it, and "Copy brief" (the fallback, with why, when
/// neither can be started here).
pub fn handoff(app: &mut App, ui: &mut egui::Ui, job: &Value, brief: &str) {
    let t = tok();
    let id = job.as_str().map(String::from);
    let key = id.as_ref().map(|i| format!("agent-job:{i}"));
    let live = match (&id, &key) {
        (Some(i), Some(k)) => {
            let fast = app.sh.lock().unwrap().data.get(k).is_some_and(|j| ACTIVE.contains(&j["status"].as_str().unwrap_or("")));
            let v = app.fetch(k, &format!("/api/agents/jobs/{}", enc(i)), Duration::from_secs(if fast { 2 } else { 10 }));
            if fast {
                ui.ctx().request_repaint_after(Duration::from_secs(2));
            }
            v.filter(|j| j["id"].is_string())
        }
        _ => None,
    };
    let refresh: Vec<&str> = key.iter().map(String::as_str).collect();
    let st = live.as_ref().and_then(|j| j["status"].as_str()).unwrap_or("manual").to_string();
    if let Some(j) = live.as_ref().filter(|_| st != "manual") {
        job_line(app, ui, j, &refresh);
    }
    let (tools, why) = startable(app);
    ui.horizontal(|ui| {
        if !ACTIVE.contains(&st.as_str()) && id.is_some() && !tools.is_empty() {
            let k = format!("job:{}", id.as_deref().unwrap_or(""));
            let verb = if matches!(st.as_str(), "failed" | "cancelled" | "done") { "Again in" } else { "Start in" };
            if let Some(tool) = tool_buttons(ui, &tools, verb, app.busy(&k)) {
                app.act(&k, "POST", format!("/api/agents/jobs/{}/start", enc(id.as_deref().unwrap_or(""))), json!({"tool": tool}), &format!("Started in {}.", tool_label(tool)), &refresh);
            }
        }
        let main = tools.is_empty() || id.is_none();
        if !brief.is_empty() && btn(ui, None, "Copy brief", if main { Kind::Secondary } else { Kind::Ghost }, Size::Sm, true, false).on_hover_text("Paste it into an agent yourself, or follow it by hand").clicked() {
            ui.ctx().copy_text(brief.to_string());
            app.toast("Brief copied.", true);
        }
    });
    let w = if id.is_none() { Some("Install the Agents package (Settings > Packages) to start T3 Code or Claude Code from here.".to_string()) } else if tools.is_empty() { why } else { None };
    if let Some(w) = w {
        note(ui, &w, t.text3);
    }
}

fn save_agents(app: &mut App, values: Value, done: &str) {
    app.act("agents-save", "PUT", "/api/packages/agents/config".into(), json!({"values": values}), done, &["agents"]);
}

/// Settings > Agents.
pub fn settings(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let Some(v) = app.fetch("agents", "/api/agents", Duration::from_secs(15)) else { return };
    if let Some(r) = app.answer("agents-connect") {
        let n = r["written"].as_array().map(|a| a.len()).unwrap_or(0);
        app.toast(if n == 0 { "Already connected.".to_string() } else { format!("Connected: {n} file(s) written, each backed up first.") }, true);
        app.field("agents.preview").clear();
    }
    for (tool, _, _) in STARTABLE {
        if let Some(r) = app.answer(&format!("agents-test:{tool}")) {
            *app.field(&format!("agents.test.{tool}")) = format!("{}{}", if r["ok"] == true { "+" } else { "-" }, r["text"].as_str().unwrap_or(""));
        }
    }
    card_fit(ui, |ui| {
        section(ui, "Agents", Some("Forge starts T3 Code threads and Claude Code sessions for setups and fixes, with your own config. Connect puts Forge's MCP server, skills and hooks into their config: you see every change first, and each file is backed up. Test reaches the tool and starts nothing."));
        for (tool, id, label) in [("claude", "claude-code", "Claude Code"), ("t3", "t3", "T3 Code")] {
            let reach = &v["reach"][tool];
            let (found, connected, conf) = if tool == "claude" {
                let c = &v["connect"]["claude"];
                (v["detected"]["claude"].is_string() || reach["available"] == true, c["connected"] == true, format!("config in {}", tilde_path(c["dir"].as_str().unwrap_or(""))))
            } else {
                let c = &v["connect"]["t3"];
                let homes: Vec<String> = c["homes"].as_array().into_iter().flatten().filter_map(|h| h["label"].as_str().map(String::from)).collect();
                (c["found"] == true || v["detected"]["t3"]["cli"].is_string(), c["connected"] == true, if homes.is_empty() { "no provider homes found".into() } else { format!("for {}", homes.join(", ")) })
            };
            let how = match reach["available"].as_bool() {
                Some(true) => reach["how"].as_str().unwrap_or("").to_string(),
                _ => reach["why"].as_str().unwrap_or("").to_string(),
            };
            let tag = if connected { ("Connected", Tone::Ok) } else if found { ("Not connected", Tone::Warn) } else { ("Not found", Tone::Neutral) };
            let (mut preview, mut test) = (false, false);
            let tkey = format!("agents-test:{id}");
            let sub = if how.is_empty() { conf } else { format!("{how} · {conf}") };
            item(ui, Lead::Icon(icon_link, if connected { t.ok } else { t.text3 }), label, Some(tag), &sub, |ui| {
                test = btn(ui, None, "Test", Kind::Ghost, Size::Sm, found && !app.busy(&tkey), app.busy(&tkey)).on_hover_text("Proves Forge reaches it; starts nothing").clicked();
                preview = btn(ui, None, if connected { "Check again" } else { "Connect" }, if connected { Kind::Secondary } else { Kind::Primary }, Size::Sm, found || tool == "claude", false).clicked();
            });
            if preview {
                *app.field("agents.preview") = tool.to_string();
            }
            if test {
                app.field(&format!("agents.test.{id}")).clear();
                app.act(&tkey, "POST", format!("/api/agents/test/{id}"), json!({}), "", &[]);
            }
            let res = app.field(&format!("agents.test.{id}")).clone();
            if let Some(ok) = res.strip_prefix('+') {
                note(ui, ok, t.ok);
            } else if let Some(bad) = res.strip_prefix('-') {
                note(ui, bad, t.warn);
            }
            hairline(ui);
        }
        if v["reach"]["t3"]["available"] == true {
            note(ui, "T3 Code: Forge drives it through T3's own `t3` CLI, its trusted local client on this computer. Nothing to pair, and Forge never reads a T3 token.", t.text3);
        }
        let open = app.field("agents.preview").clone();
        if !open.is_empty() {
            preview_box(app, ui, &open);
        }
        if v["lastBackup"].is_string() {
            ui.add_space(6.0);
            if btn(ui, None, "Undo the last connect", Kind::Ghost, Size::Sm, !app.busy("agents-undo"), false).on_hover_text("Puts back the agent config files from before the last connect").clicked() {
                app.act("agents-undo", "POST", "/api/agents/connect-undo".into(), json!({}), "Put back the config from before.", &["agents"]);
            }
        }
    });
    ui.add_space(12.0);
    workflow_card(app, ui, &v);
}

fn preview_box(app: &mut App, ui: &mut egui::Ui, tool: &str) {
    let t = tok();
    let Some(p) = app.fetch(&format!("agents-plan-{tool}"), &format!("/api/agents/connect/{tool}"), Duration::from_secs(5)) else { return };
    callout(Tone::Accent).show(ui, |ui| {
        ui.set_width(ui.available_width());
        if let Some(err) = p["error"].as_str() {
            ui.label(rt(err, Type::Body, t.text1));
            return;
        }
        let changes = p["changes"].as_array().cloned().unwrap_or_default();
        for n in p["notes"].as_array().into_iter().flatten() {
            ui.label(rt(n.as_str().unwrap_or(""), Type::Caption, t.text2));
        }
        if changes.is_empty() {
            ui.label(rt("Nothing to write: already connected.", Type::Body, t.text1));
        }
        for c in &changes {
            ui.add_space(4.0);
            ui.label(rt(c["what"].as_str().unwrap_or(""), Type::Label, t.text1));
            ui.label(rt(tilde_path(c["path"].as_str().unwrap_or("")), Type::Caption, t.text3));
            if let Some(b) = c["before"].as_str() {
                ui.label(rt(format!("- {}", b.replace('\n', "\n- ")), Type::Micro, t.text3));
            }
            ui.label(rt(format!("+ {}", c["after"].as_str().unwrap_or("").replace('\n', "\n+ ")), Type::Micro, t.text2));
        }
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let busy = app.busy("agents-connect");
            if !changes.is_empty() && btn(ui, None, "Write changes", Kind::Primary, Size::Sm, !busy, busy).clicked() {
                app.act("agents-connect", "POST", format!("/api/agents/connect/{tool}"), json!({}), "", &["agents"]);
            }
            if button(ui, "Close", Kind::Ghost, Size::Sm).clicked() {
                app.field("agents.preview").clear();
            }
        });
    });
}

fn tilde_path(p: &str) -> String {
    super::tilde(p)
}

fn workflow_card(app: &mut App, ui: &mut egui::Ui, v: &Value) {
    let t = tok();
    let s = &v["settings"];
    card_fit(ui, |ui| {
        section(ui, "Agentic workflow", Some("Which agent takes each kind of job, with which model and effort. Agents never see secret values, never merge into a base branch and never deploy to production."));
        let pref = s["preferred"].as_str().unwrap_or("none");
        let opts: [(&str, Option<usize>); 3] = [("T3 Code", None), ("Claude Code", None), ("Nobody", None)];
        let mut cur = match pref {
            "t3" => 0,
            "claude-code" => 1,
            _ => 2,
        };
        ui.label(rt("Preferred agent", Type::Label, t.text1));
        if segmented(ui, Id::unique("agents-preferred"), &opts, &mut cur) {
            let word = ["t3", "claude-code", "none"][cur];
            save_agents(app, json!({"preferred": word}), "Saved.");
        }
        ui.add_space(8.0);
        for (kind, label) in KIND_LABELS {
            hairline(ui);
            ui.horizontal(|ui| {
                ui.add_sized([150.0, 24.0], egui::Label::new(rt(*label, Type::Body, t.text1)));
                let now = s["agent_for"][*kind].as_str().unwrap_or("preferred");
                let mut i = TOOLS.iter().position(|x| x.0 == now).unwrap_or(0);
                let before = i;
                egui::ComboBox::from_id_salt(("agent-for", *kind)).selected_text(TOOLS[i].1).show_ui(ui, |ui| {
                    for (n, (_, l)) in TOOLS.iter().enumerate() {
                        ui.selectable_value(&mut i, n, *l);
                    }
                });
                if i != before {
                    let mut m = s["agent_for"].as_object().cloned().unwrap_or_default();
                    m.insert(kind.to_string(), json!(TOOLS[i].0));
                    save_agents(app, json!({"agent_for": m}), "Saved.");
                }
                let e_now = s["effort_for"][*kind].as_str().unwrap_or("default");
                let mut j = EFFORTS.iter().position(|x| *x == e_now).unwrap_or(0);
                let before_j = j;
                egui::ComboBox::from_id_salt(("effort-for", *kind)).selected_text(format!("effort: {}", EFFORTS[j])).show_ui(ui, |ui| {
                    for (n, l) in EFFORTS.iter().enumerate() {
                        ui.selectable_value(&mut j, n, *l);
                    }
                });
                if j != before_j {
                    let mut m = s["effort_for"].as_object().cloned().unwrap_or_default();
                    if j == 0 {
                        m.remove(*kind);
                    } else {
                        m.insert(kind.to_string(), json!(EFFORTS[j]));
                    }
                    save_agents(app, json!({"effort_for": m}), "Saved.");
                }
                let key = format!("agents.model.{kind}");
                if app.field(&key).is_empty() {
                    *app.field(&key) = s["model_for"][*kind].as_str().unwrap_or("").to_string();
                }
                let resp = text_input(ui, app.field(&key), "model (default)", 160.0);
                if resp.lost_focus() {
                    let val = app.field(&key).trim().to_string();
                    if val != s["model_for"][*kind].as_str().unwrap_or("") {
                        let mut m = s["model_for"].as_object().cloned().unwrap_or_default();
                        if val.is_empty() {
                            m.remove(*kind);
                        } else {
                            m.insert(kind.to_string(), json!(val));
                        }
                        save_agents(app, json!({"model_for": m}), "Saved.");
                    }
                }
            });
        }
        hairline(ui);
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            let max = s["max_agents_per_project"].as_i64().unwrap_or(2);
            ui.label(rt(format!("At most {max} agent(s) at once per project"), Type::Body, t.text1));
            if btn(ui, None, "-", Kind::Secondary, Size::Sm, max > 1, false).clicked() {
                save_agents(app, json!({"max_agents_per_project": max - 1}), "Saved.");
            }
            if btn(ui, None, "+", Kind::Secondary, Size::Sm, max < 20, false).clicked() {
                save_agents(app, json!({"max_agents_per_project": max + 1}), "Saved.");
            }
        });
    });
}

/// Settings > Automation.
pub fn automation_settings(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let Some(v) = app.fetch("automation", "/api/automation", Duration::from_secs(15)) else { return };
    let s = &v["settings"];
    let save = |app: &mut App, values: Value| app.act("automation-save", "PUT", "/api/packages/automation/config".into(), json!({"values": values}), "Saved.", &["automation"]);
    card_fit(ui, |ui| {
        section(ui, "Automation", Some("Forge acts on its own when something happens: an agent does it, Forge asks you first, or nothing. Every action shows on the project's Activity tab and can be undone from its checkpoint."));
        let mut on = s["enabled"] == true;
        if toggle(ui, &mut on, "Automation on for every project").changed() {
            save(app, json!({"enabled": on}));
        }
        ui.add_space(6.0);
        for (key, label) in [("on_new_project", "A new project is added"), ("on_crash", "A service crashes"), ("on_dotenv", "A dotenv file appears"), ("on_worktree_done", "An agent finished on its branch")] {
            hairline(ui);
            tall_row(ui, |ui| {
                ui.add_sized([220.0, 24.0], egui::Label::new(rt(label, Type::Body, t.text1)));
                let words = ["agent", "ask", "off"];
                let mut cur = words.iter().position(|w| s[key].as_str() == Some(*w)).unwrap_or(1);
                let items: [(&str, Option<usize>); 3] = [("Agent does it", None), ("Ask me", None), ("Off", None)];
                if segmented(ui, Id::unique(("automation", key)), &items, &mut cur) {
                    save(app, json!({ key: words[cur] }));
                }
            });
        }
        hairline(ui);
        let mut weekly = s["dep_updates"] == "weekly";
        if toggle(ui, &mut weekly, "Weekly dependency updates by an agent, on its own branch").changed() {
            save(app, json!({"dep_updates": if weekly { "weekly" } else { "off" }}));
        }
    });
}

fn status_tone(s: &str) -> Tone {
    match s {
        "running" | "starting" => Tone::Accent,
        "done" => Tone::Ok,
        "waiting" | "queued" | "manual" => Tone::Warn,
        "failed" => Tone::Bad,
        _ => Tone::Neutral,
    }
}

/// The project tab "Activity".
pub fn activity_tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    page_scroll(ui, |ui| activity(app, ui, p));
}

fn activity(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let pid = enc(&p.id);
    let jobs = app.fetch(&format!("agent-jobs:{}", p.id), &format!("/api/agents/jobs?project={pid}"), Duration::from_secs(10)).unwrap_or_default();
    let offers = app.fetch(&format!("automation-offers:{}", p.id), &format!("/api/automation/offers?project={pid}"), Duration::from_secs(10)).unwrap_or_default();
    let acts = app.fetch(&format!("activity:{}", p.id), &format!("/api/agents/activity?project={pid}&limit=200"), Duration::from_secs(10)).unwrap_or_default();
    let refresh = [format!("agent-jobs:{}", p.id), format!("activity:{}", p.id), format!("automation-offers:{}", p.id)];
    let refresh: Vec<&str> = refresh.iter().map(String::as_str).collect();

    let offers = offers["offers"].as_array().cloned().unwrap_or_default();
    let mut m = Masonry::begin(ui, "activity");
    if !offers.is_empty() {
        m.card(ui, |ui| {
            section(ui, "Forge can do this for you", None);
            for (i, o) in offers.iter().enumerate() {
                if i > 0 {
                    hairline(ui);
                }
                let id = o["id"].as_i64().unwrap_or(0);
                let (mut go, mut no) = (false, false);
                item(ui, Lead::Icon(icon_sparkle, t.text3), o["what"].as_str().unwrap_or(""), None, &ago(o["at"].as_i64().unwrap_or(0)), |ui| {
                    no = icon_button(ui, icon_x, "Dismiss").clicked();
                    go = button(ui, "Do it", Kind::Primary, Size::Sm).clicked();
                });
                if go {
                    app.act(&format!("offer:{id}"), "POST", format!("/api/automation/offers/{id}/do"), json!({}), "Done.", &refresh);
                }
                if no {
                    app.act(&format!("offer:{id}"), "POST", format!("/api/automation/offers/{id}/dismiss"), json!({}), "", &refresh);
                }
            }
        });
    }

    m.card(ui, |ui| {
        section(ui, "Agent threads", Some("Jobs Forge handed to T3 Code or Claude Code for this project."));
        let jobs = jobs["jobs"].as_array().cloned().unwrap_or_default();
        let (tools, _) = if jobs.is_empty() { (vec![], None) } else { startable(app) };
        if jobs.is_empty() {
            ui.label(rt("No agent has worked on this project through Forge yet.", Type::Body, t.text2));
        }
        for (i, j) in jobs.iter().take(30).enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let id = j["id"].as_str().unwrap_or("").to_string();
            let st = j["status"].as_str().unwrap_or("");
            let created = j["createdAt"].as_i64().unwrap_or(0);
            let when = if ACTIVE.contains(&st) { format!("{} for {}", job_words(st).trim_end_matches('…'), elapsed(created)) } else { ago(created) };
            let mut sub = format!("{} · {when}", j["kind"].as_str().unwrap_or("").replace('_', " "));
            if let Some(b) = j["branch"].as_str() {
                sub.push_str(&format!(" · {b}"));
            }
            if let Some(x) = j["error"].as_str() {
                sub.push_str(&format!(" · {x}"));
            }
            let (mut open, mut stop, mut start, mut copy) = (false, false, false, false);
            let mut pick: Option<&str> = None;
            let busy = app.busy(&format!("job:{id}"));
            let lead = if ACTIVE.contains(&st) { "starting" } else if st == "done" { "running" } else if st == "failed" { "crashed" } else { "stopped" };
            item(ui, Lead::Dot(lead), j["title"].as_str().unwrap_or(""), Some((st, status_tone(st))), &sub, |ui| {
                copy = icon_button(ui, icon_grid, "Copy brief").clicked();
                if j["link"].as_str().is_some_and(|l| l.starts_with("http")) {
                    let tool = tool_label(j["tool"].as_str().unwrap_or(""));
                    open = button_icon(ui, icon_external, &format!("Open in {tool}"), Kind::Secondary, Size::Sm).clicked();
                }
                if matches!(st, "running" | "starting" | "waiting" | "queued") {
                    stop = button(ui, "Stop", Kind::Ghost, Size::Sm).clicked();
                }
                if matches!(st, "manual" | "failed" | "cancelled" | "queued") {
                    if tools.is_empty() {
                        start = button(ui, if st == "failed" { "Try again" } else { "Start" }, Kind::Secondary, Size::Sm).clicked();
                    }
                    // Right to left: the preferred tool ends up first.
                    for (n, (tid, label)) in tools.iter().enumerate().rev() {
                        let verb = if st == "failed" { "Again in" } else { "Start in" };
                        if btn(ui, Some(icon_play as Icon), &format!("{verb} {label}"), if n == 0 { Kind::Primary } else { Kind::Secondary }, Size::Sm, !busy, busy && n == 0).clicked() {
                            pick = Some(*tid);
                        }
                    }
                }
            });
            if let Some(tool) = pick {
                app.act(&format!("job:{id}"), "POST", format!("/api/agents/jobs/{id}/start"), json!({"tool": tool}), &format!("Started in {}.", tool_label(tool)), &refresh);
            }
            if open && let Some(l) = j["link"].as_str() {
                app.open_web(l);
            }
            if stop {
                app.act(&format!("job:{id}"), "POST", format!("/api/agents/jobs/{id}/cancel"), json!({}), "Stopped.", &refresh);
            }
            if start {
                app.act(&format!("job:{id}"), "POST", format!("/api/agents/jobs/{id}/start"), json!({}), "Started.", &refresh);
            }
            if copy {
                ui.ctx().copy_text(j["brief"].as_str().unwrap_or("").to_string());
                app.toast("Brief copied.", true);
            }
        }
    });
    m.wide_card(ui, |ui| {
        section(ui, "Activity", Some("Who did what here: you, agents and automation. Undo goes back to the checkpoint taken before."));
        let rows = acts["activity"].as_array().cloned().unwrap_or_default();
        if rows.is_empty() {
            ui.label(rt("Nothing yet.", Type::Body, t.text2));
        }
        let q = if rows.len() > 5 { super::find::filter_row(app, ui, &format!("find.activity:{}", p.id), "Filter activity") } else { String::new() };
        let rows: Vec<&Value> = rows.iter().filter(|a| super::find::hit(&q, &[&super::find::strings(a)])).collect();
        for (i, a) in rows.iter().copied().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let id = a["id"].as_i64().unwrap_or(0);
            let who = a["actor"].as_str().unwrap_or("");
            let kind = a["actorKind"].as_str().unwrap_or("");
            let tone = match kind {
                "person" => Tone::Neutral,
                "agent" => Tone::Accent,
                _ => Tone::Warn,
            };
            let undone = a["undoneAt"].is_i64();
            let mut undo = false;
            item(ui, Lead::None, a["what"].as_str().unwrap_or(""), Some((who, tone)), &format!("{}{}", ago(a["at"].as_i64().unwrap_or(0)), if undone { " · undone" } else { "" }), |ui| {
                if a["checkpoint"].is_string() && !undone {
                    undo = button(ui, "Undo", Kind::Secondary, Size::Sm).clicked();
                }
            });
            if undo {
                app.act(&format!("undo:{id}"), "POST", format!("/api/agents/activity/{id}/undo"), json!({}), "Undone.", &refresh);
            }
        }
    });
    m.end(ui);
}
