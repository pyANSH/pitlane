//! The worktrees package in the window: the project's Worktrees tab (new worktree, base-branch editor, the table with
//! ahead / behind chips, owner, check result, Check / Preview / Merge / Remove, bulk actions) and the global Worktrees
//! page across projects. Everything is one call to the engine (`/api/worktrees...`, packages::worktrees).

use super::theme::*;
use super::{App, Call, Dialog, Lead, ago, enc, hairline, item};
use eframe::egui;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::time::Duration;

const ENVS: [&str; 3] = ["dev", "staging", "prod"];
const MODES: [&str; 4] = ["merge", "squash", "rebase", "pr"];

/// What the tab keeps between frames (per project, in egui's memory).
#[derive(Clone, Default)]
struct St {
    env: usize,
    mode: usize,
    selected: BTreeSet<String>,
    /// The last preview / merge / cleanup answer to show.
    shown: Option<Value>,
    bases_loaded: bool,
}

fn st_id(scope: &str) -> egui::Id {
    egui::Id::unique(("worktrees-tab", scope.to_string()))
}

fn load(ui: &egui::Ui, scope: &str) -> St {
    ui.ctx().data_mut(|d| d.get_temp::<St>(st_id(scope)).unwrap_or_default())
}

fn save(ui: &egui::Ui, scope: &str, st: St) {
    ui.ctx().data_mut(|d| d.insert_temp(st_id(scope), st));
}

/// The project's Worktrees tab.
pub fn project_tab(app: &mut App, ui: &mut egui::Ui, p: &super::Proj) {
    let key = format!("worktrees:{}", p.id);
    let Some(data) = app.fetch(&key, &format!("/api/worktrees?project={}", enc(&p.id)), Duration::from_secs(5)) else {
        skeleton_rows(ui, 4, 48.0);
        return;
    };
    if let Some(e) = data["error"].as_str() {
        note(ui, e, tok().bad);
        return;
    }
    let mut st = load(ui, &p.id);
    take_answers(app, &mut st, &p.id);
    let list = data["worktrees"].as_array().cloned().unwrap_or_default();
    let info = data["project"].clone();
    page_scroll(ui, |ui| {
        let mut m = Masonry::begin(ui, "worktrees-tab");
        // Rows of controls that need the whole width.
        m.wide(ui, |ui| header(app, ui, &mut st, &p.id, &info, &list, &key));
        m.wide(ui, |ui| bases(app, ui, &mut st, &p.id, &info));
        m.wide(ui, |ui| shown(app, ui, &mut st));
        m.wide(ui, |ui| table(app, ui, &mut st, &list, &key, false));
        m.end(ui);
        ui.add_space(24.0);
    });
    save(ui, &p.id, st);
}

/// The global page: every project's worktrees.
/// A worktree row matches the filter: its branch, name, folder, environment or project.
fn matches_worktree(q: &str, w: &Value, names: &[(String, String)]) -> bool {
    let s = |k: &str| w[k].as_str().unwrap_or("").to_string();
    let pname = names.iter().find(|n| n.0 == s("project")).map(|n| n.1.clone()).unwrap_or_default();
    super::find::hit(q, &[&s("branch"), &s("name"), &s("path"), &s("env"), &s("project"), &pname])
}

pub fn page(app: &mut App, ui: &mut egui::Ui) {
    page_title(ui, "Worktrees", Some("Every worktree of every project, including ones agents made outside Forge. Merge what is done, remove what is merged or stale."));
    let key = "worktrees:all";
    let Some(data) = app.fetch(key, "/api/worktrees", Duration::from_secs(8)) else {
        skeleton_rows(ui, 5, 48.0);
        return;
    };
    if let Some(e) = data["error"].as_str() {
        note(ui, e, tok().bad);
        return;
    }
    let mut st = load(ui, "*");
    take_answers(app, &mut st, "*");
    let list = data["worktrees"].as_array().cloned().unwrap_or_default();
    page_scroll(ui, |ui| {
        ui.horizontal(|ui| {
            let n = list.len();
            let merged = list.iter().filter(|w| w["merged"] == true).count();
            let stale = list.iter().filter(|w| w["stale"] == true && w["merged"] != true).count();
            ui.label(rt(format!("{n} worktrees · {merged} merged · {stale} stale"), Type::Body, tok().text2));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| bulk_buttons(app, ui, None, key, merged, stale));
        });
        ui.add_space(8.0);
        shown(app, ui, &mut st);
        if list.is_empty() {
            empty_state(ui, icon_grid, "No worktrees", "Make one from a project's Worktrees tab, or let an agent call worktree_new. Worktrees made with git worktree add show up here too.", None);
            return;
        }
        let q = super::find::filter_row(app, ui, "find.worktrees", "Filter by branch, project or folder");
        let names: Vec<(String, String)> = data["projects"].as_array().into_iter().flatten().map(|x| (x["id"].as_str().unwrap_or("").to_string(), x["name"].as_str().unwrap_or("").to_string())).collect();
        let list: Vec<Value> = list.iter().filter(|w| matches_worktree(&q, w, &names)).cloned().collect();
        if list.is_empty() {
            ui.label(rt("No worktree matches.", Type::Body, tok().text3));
        }
        let mut projects: Vec<String> = list.iter().filter_map(|w| w["project"].as_str().map(String::from)).collect();
        projects.dedup();
        for pid in projects {
            let rows: Vec<Value> = list.iter().filter(|w| w["project"] == pid.as_str()).cloned().collect();
            let name = data["projects"].as_array().into_iter().flatten().find(|x| x["id"] == pid.as_str()).and_then(|x| x["name"].as_str()).unwrap_or(&pid).to_string();
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(rt(name, Type::Heading, tok().text1));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if btn(ui, None, "Open project", Kind::Ghost, Size::Sm, true, false).clicked() {
                        app.open_project(&pid, 0);
                    }
                });
            });
            table(app, ui, &mut st, &rows, key, true);
        }
        ui.add_space(24.0);
    });
    save(ui, "*", st);
}

/// Answers of this scope's calls (preview, merge, cleanup) kept to show.
fn take_answers(app: &mut App, st: &mut St, scope: &str) {
    for k in ["preview", "merge", "cleanup", "handoff"] {
        if let Some(v) = app.answer(&format!("wt-{k}:{scope}")) {
            st.shown = Some(json!({"kind": k, "answer": v}));
        }
    }
}

fn bulk_buttons(app: &mut App, ui: &mut egui::Ui, project: Option<&str>, refresh: &str, merged: usize, stale: usize) {
    let scope = project.unwrap_or("*").to_string();
    for (what, n) in [("stale", stale), ("merged", merged)] {
        let k = format!("wt-cleanup:{scope}");
        if btn(ui, None, &format!("Remove {what} ({n})"), Kind::DangerSoft, Size::Sm, n > 0 && !app.busy(&k), app.busy(&k)).clicked() {
            app.dialog = Some(Dialog::Confirm {
                title: format!("Remove {n} {what} worktree{}?", if n == 1 { "" } else { "s" }),
                text: format!("Each goes with its instance and own database{}. Worktrees with uncommitted changes stay.", if what == "merged" { " and its merged branch" } else { "; unmerged branches stay" }),
                yes: "Remove".into(),
                danger: true,
                call: Call { key: k.clone(), method: "POST", path: "/api/worktrees/cleanup".into(), body: json!({"project": project, "what": what}), done: String::new(), refresh: vec![refresh.to_string()] },
            });
        }
    }
    let k = "wt-scan".to_string();
    if btn(ui, None, "Scan", Kind::Ghost, Size::Sm, !app.busy(&k), app.busy(&k)).clicked() {
        app.act(&k, "POST", "/api/worktrees/scan".into(), json!({}), "Scanned for worktrees.", &[refresh]);
    }
}

fn header(app: &mut App, ui: &mut egui::Ui, st: &mut St, pid: &str, info: &Value, list: &[Value], refresh: &str) {
    let t = tok();
    card_fit(ui, |ui| {
        let max = info["maxWorktrees"].as_u64().unwrap_or(20);
        section(ui, "Worktrees", Some(&format!("{} of {max} · each has its own ports and database · stale after {} days without a commit", list.len(), info["staleAfterDays"].as_u64().unwrap_or(7))));
        tall_row(ui, |ui| {
            let fk = format!("wt-new:{pid}");
            text_input(ui, app.field(&fk), "new branch, e.g. fix-login", 220.0);
            segmented(ui, egui::Id::unique(("wt-env", pid)), &ENVS.map(|e| (e, None)), &mut st.env);
            let base = info["baseBranches"][ENVS[st.env]].as_str().unwrap_or("?").to_string();
            ui.label(rt(format!("from {base}"), Type::Caption, t.text3));
            let k = format!("wt-new:{pid}");
            let name = app.field(&fk).trim().to_string();
            let full = list.len() as u64 >= max;
            if btn(ui, Some(icon_plus as Icon), "New worktree", Kind::Primary, Size::Sm, !name.is_empty() && !full && !app.busy(&k), app.busy(&k)).clicked() {
                app.act(&k, "POST", "/api/worktrees".into(), json!({"project": pid, "name": name, "env": ENVS[st.env]}), &format!("Worktree {name} made."), &[refresh]);
                app.field(&fk).clear();
            }
            if full {
                ui.label(rt("At the limit: remove merged or stale ones first.", Type::Caption, t.warn));
            }
        });
        ui.add_space(6.0);
        hairline(ui);
        ui.add_space(6.0);
        tall_row(ui, |ui| {
            let merged = list.iter().filter(|w| w["merged"] == true).count();
            let stale = list.iter().filter(|w| w["stale"] == true && w["merged"] != true).count();
            let n = st.selected.iter().filter(|id| list.iter().any(|w| w["id"] == id.as_str())).count();
            ui.label(rt("Merge mode", Type::Caption, t.text3));
            segmented(ui, egui::Id::unique(("wt-mode", pid)), &MODES.map(|m| (m, None)), &mut st.mode);
            let k = format!("wt-merge:{pid}");
            if btn(ui, None, &format!("Merge selected ({n})"), Kind::Secondary, Size::Sm, n > 0 && !app.busy(&k), app.busy(&k)).clicked() {
                let ids: Vec<String> = list.iter().filter_map(|w| w["id"].as_str()).filter(|id| st.selected.contains(*id)).map(String::from).collect();
                merge_dialog(app, &k, &ids, MODES[st.mode], refresh);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| bulk_buttons(app, ui, Some(pid), refresh, merged, stale));
        });
    });
}

fn bases(app: &mut App, ui: &mut egui::Ui, st: &mut St, pid: &str, info: &Value) {
    let t = tok();
    if !st.bases_loaded && info["baseBranches"].is_object() {
        for e in ENVS {
            *app.field(&format!("wt-base:{pid}:{e}")) = info["baseBranches"][e].as_str().unwrap_or("").to_string();
        }
        st.bases_loaded = true;
    }
    card_fit(ui, |ui| {
        section(ui, "Base branches", Some("New worktrees of an environment start from its base branch; Merge puts them back into it. Saved in the project's .forge/worktrees.md."));
        ui.horizontal(|ui| {
            for e in ENVS {
                ui.label(rt(e, Type::Caption, t.text2));
                text_input(ui, app.field(&format!("wt-base:{pid}:{e}")), "branch", 110.0);
                ui.add_space(6.0);
            }
            let k = format!("wt-bases:{pid}");
            if btn(ui, None, "Save", Kind::Secondary, Size::Sm, !app.busy(&k), app.busy(&k)).clicked() {
                let mut m = serde_json::Map::new();
                for e in ENVS {
                    let v = app.field(&format!("wt-base:{pid}:{e}")).trim().to_string();
                    if !v.is_empty() {
                        m.insert(e.into(), json!(v));
                    }
                }
                app.act(&k, "PUT", "/api/packages/worktrees/config".into(), json!({"project": pid, "values": {"base_branches": m}, "log": "base branches set in the window"}), "Base branches saved.", &[&format!("worktrees:{pid}")]);
                st.bases_loaded = false;
            }
        });
    });
}

fn merge_dialog(app: &mut App, key: &str, ids: &[String], mode: &str, refresh: &str) {
    let what = if ids.len() == 1 { ids[0].clone() } else { format!("{} worktrees", ids.len()) };
    let (title, text) = if mode == "pr" {
        (format!("Open a pull request for {what}?"), "Forge doesn't push: this says what to do until the git package can open requests.".to_string())
    } else {
        (format!("Merge {what} ({mode})?"), format!("In this order: {}. Each base branch is checkpointed first; Forge stops at the first conflict and pushes nothing.", ids.join(", ")))
    };
    app.dialog = Some(Dialog::Confirm {
        title,
        text,
        yes: if mode == "pr" { "Continue".into() } else { "Merge".into() },
        danger: false,
        call: Call { key: key.to_string(), method: "POST", path: "/api/worktrees/merge".into(), body: json!({"ids": ids, "mode": mode, "handConflicts": false}), done: String::new(), refresh: vec![refresh.to_string()] },
    });
}

/// The last preview / merge / cleanup answer.
fn shown(app: &mut App, ui: &mut egui::Ui, st: &mut St) {
    let Some(s) = st.shown.clone() else { return };
    let t = tok();
    let a = &s["answer"];
    let mut close = false;
    callout(if a["stoppedAt"].is_string() || a["clean"] == false { Tone::Warn } else { Tone::Accent }).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let title = match s["kind"].as_str() {
                Some("preview") => format!("{} into {}", a["branch"].as_str().unwrap_or(""), a["base"].as_str().unwrap_or("")),
                Some("merge") => "Merge".into(),
                Some("cleanup") => "Cleanup".into(),
                _ => "Handed to an agent".into(),
            };
            ui.label(rt(title, Type::Heading, t.text1));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close = btn(ui, None, "Close", Kind::Ghost, Size::Sm, true, false).clicked();
            });
        });
        match s["kind"].as_str() {
            Some("preview") => {
                ui.label(rt(format!("{} commits · {} files · +{} -{}", a["ahead"], a["files"], a["insertions"], a["deletions"]), Type::Body, t.text2));
                match a["clean"].as_bool() {
                    Some(true) => note(ui, "No conflicts.", t.ok),
                    Some(false) => note(ui, &format!("Conflicts in {}", a["conflicts"].as_array().map(|x| x.iter().filter_map(|y| y.as_str()).collect::<Vec<_>>().join(", ")).unwrap_or_default()), t.warn),
                    None => note(ui, a["note"].as_str().unwrap_or("Conflicts unknown."), t.text3),
                }
                if a["uncommitted"].as_u64().unwrap_or(0) > 0 {
                    note(ui, &format!("{} uncommitted files in the worktree are not part of the merge.", a["uncommitted"]), t.warn);
                }
                for c in a["commits"].as_array().into_iter().flatten().take(8) {
                    ui.label(rt(format!("{}  {}", c["sha"].as_str().unwrap_or(""), c["subject"].as_str().unwrap_or("")), Type::Caption, t.text2));
                }
                if a["clean"] == false
                    && let Some(id) = a["id"].as_str()
                {
                    let k = format!("wt-handoff:{}", scope_of(id));
                    if btn(ui, None, "Hand conflicts to an agent", Kind::Secondary, Size::Sm, !app.busy(&k), app.busy(&k)).clicked() {
                        app.act(&k, "POST", format!("/api/worktrees/{}/handoff", enc(id)), json!({"kind": "conflicts"}), "Handed to an agent.", &[]);
                    }
                }
            }
            Some("merge") => {
                for m in a["merged"].as_array().into_iter().flatten() {
                    note(ui, &format!("Merged {} into {} ({}).", m["branch"].as_str().unwrap_or(""), m["base"].as_str().unwrap_or(""), m["mode"].as_str().unwrap_or("")), t.ok);
                }
                if let Some(e) = a["error"].as_str() {
                    note(ui, &format!("Stopped at {}: {e}", a["stoppedAt"].as_str().unwrap_or("")), t.warn);
                }
                for p in a["pullRequests"].as_array().into_iter().flatten() {
                    note(ui, p["error"].as_str().unwrap_or(""), t.text2);
                }
            }
            Some("cleanup") => {
                note(ui, &format!("Removed {} · kept {}", a["removed"].as_array().map(|x| x.len()).unwrap_or(0), a["kept"].as_array().map(|x| x.len()).unwrap_or(0)), t.text2);
                for k in a["kept"].as_array().into_iter().flatten() {
                    note(ui, &format!("{}: {}", k["id"].as_str().unwrap_or(""), k["why"].as_str().unwrap_or("")), t.warn);
                }
            }
            _ => {
                let brief = a["brief"].as_str().unwrap_or("").to_string();
                ui.label(rt(&brief, Type::Caption, t.text2));
                if let Some(x) = a["error"].as_str() {
                    note(ui, x, t.warn);
                }
                super::agents::handoff(app, ui, &a["job"], &brief);
            }
        }
    });
    ui.add_space(10.0);
    if close {
        st.shown = None;
    }
}

/// The scope a worktree id's answers go to: its project (`shop:fix` -> `shop`).
fn scope_of(id: &str) -> String {
    id.split(':').next().unwrap_or(id).to_string()
}

fn table(app: &mut App, ui: &mut egui::Ui, st: &mut St, list: &[Value], refresh: &str, global: bool) {
    let t = tok();
    if list.is_empty() {
        if !global {
            empty_state(ui, icon_grid, "No worktrees yet", "Make one above, or let an agent call worktree_new. Worktrees made with git worktree add, Claude Code or T3 show up here on their own.", None);
        }
        return;
    }
    card_fit(ui, |ui| {
        for (i, w) in list.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let id = w["id"].as_str().unwrap_or("").to_string();
            let scope = if global { "*".to_string() } else { scope_of(&id) };
            let branch = w["branch"].as_str().unwrap_or("(detached)").to_string();
            let tag = if w["exists"] == false {
                Some(("Gone", Tone::Bad))
            } else if w["merged"] == true {
                Some(("Merged", Tone::Ok))
            } else {
                match w["check"]["state"].as_str() {
                    Some("passed") => Some(("Check passed", Tone::Ok)),
                    Some("failed") => Some(("Check failed", Tone::Bad)),
                    Some("running") => Some(("Checking", Tone::Accent)),
                    _ if w["stale"] == true => Some(("Stale", Tone::Warn)),
                    _ => None,
                }
            };
            let owner = match w["ownerKind"].as_str() {
                Some("adopted") => format!("adopted ({})", w["source"].as_str().unwrap_or("git")),
                Some(k) => format!("{} ({k})", w["owner"].as_str().unwrap_or("")),
                None => String::new(),
            };
            let last = w["lastCommit"]["at"].as_i64().map(|at| format!("last commit {}: {}", ago(at), w["lastCommit"]["subject"].as_str().unwrap_or(""))).unwrap_or_default();
            let sub = [format!("{} from {}", w["env"].as_str().unwrap_or("dev"), w["base"].as_str().unwrap_or("?")), owner, last].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ");
            let mut sel = st.selected.contains(&id);
            let (mut check, mut preview, mut merge, mut remove) = (false, false, false, false);
            let busy = |app: &App, k: &str| app.busy(&format!("{k}:{scope}"));
            ui.horizontal(|ui| {
                if !global && ui.checkbox(&mut sel, "").changed() {
                    if sel {
                        st.selected.insert(id.clone());
                    } else {
                        st.selected.remove(&id);
                    }
                }
                ui.vertical(|ui| {
                    item(ui, Lead::Dot(if w["running"] == true { "running" } else { "stopped" }), &branch, tag, &sub, |ui| {
                        remove = btn(ui, None, "Remove", Kind::DangerSoft, Size::Sm, !busy(app, "wt-remove"), false).clicked();
                        merge = btn(ui, None, "Merge", Kind::Secondary, Size::Sm, w["merged"] != true && !busy(app, "wt-merge"), false).clicked();
                        preview = btn(ui, None, "Preview", Kind::Ghost, Size::Sm, !busy(app, "wt-preview"), busy(app, "wt-preview")).clicked();
                        check = btn(ui, None, "Check", Kind::Ghost, Size::Sm, w["check"]["state"] != "running", false).clicked();
                        if let Some(d) = w["dirty"].as_u64().filter(|d| *d > 0) {
                            badge(ui, &format!("{d} changed"), Tone::Warn);
                        }
                        if let Some(r) = w["remote"].as_object() {
                            let (a, b) = (r["ahead"].as_u64().unwrap_or(0), r["behind"].as_u64().unwrap_or(0));
                            badge(ui, &if a + b == 0 { "pushed".to_string() } else { format!("remote +{a} -{b}") }, Tone::Neutral);
                        }
                        if let Some(b) = w["behind"].as_u64().filter(|b| *b > 0) {
                            badge(ui, &format!("{b} behind"), Tone::Warn);
                        }
                        if let Some(a) = w["ahead"].as_u64() {
                            badge(ui, &format!("{a} ahead"), if a > 0 { Tone::Accent } else { Tone::Neutral });
                        }
                    });
                });
            });
            if let Some(h) = w["handoff"].as_object() {
                note(ui, &format!("Handed to an agent: {}{}", h.get("kind").and_then(|x| x.as_str()).unwrap_or(""), h.get("thread").and_then(|x| x.as_str()).map(|x| format!(" (thread {x})")).unwrap_or_default()), t.text3);
            }
            if w["check"]["state"] == "failed"
                && let Some(r) = w["check"]["results"].as_array().and_then(|r| r.iter().find(|x| x["ok"] == false))
            {
                note(ui, &format!("{} failed: {}", r["command"].as_str().unwrap_or(""), r["tail"].as_str().unwrap_or("").lines().last().unwrap_or("")), t.bad);
            }
            if check {
                app.act(&format!("wt-check:{scope}"), "POST", format!("/api/worktrees/{}/check", enc(&id)), json!({}), "Check started.", &[refresh]);
            }
            if preview {
                app.act(&format!("wt-preview:{scope}"), "GET", format!("/api/worktrees/{}/preview", enc(&id)), json!({}), "", &[]);
            }
            if merge {
                merge_dialog(app, &format!("wt-merge:{scope}"), std::slice::from_ref(&id), MODES[st.mode], refresh);
            }
            if remove {
                app.dialog = Some(Dialog::Confirm {
                    title: format!("Remove the worktree {branch}?"),
                    text: format!("{} goes with its instance and own database; its branch goes only if it is merged. Refused while it has uncommitted changes.", w["path"].as_str().unwrap_or("")),
                    yes: "Remove".into(),
                    danger: true,
                    call: Call { key: format!("wt-remove:{scope}"), method: "DELETE", path: format!("/api/worktrees/{}", enc(&id)), body: json!({}), done: format!("Removed {branch}."), refresh: vec![refresh.to_string()] },
                });
            }
        }
    });
}
