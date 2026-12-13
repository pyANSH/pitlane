//! The Git page (package `git`): accounts on GitHub / GitLab / Bitbucket, every profile's state with Fix, auto setup's
//! proposals, clone a repo, the secret commit hook. And the project's Git tab: branches with ahead / behind, fetch /
//! pull / push / publish, pull or merge requests with their checks.

use super::theme::*;
use super::{App, Lead, Proj, ago, enc, hairline, item};
use eframe::egui::{self, vec2};
use serde_json::{Value, json};
use std::time::Duration;

fn arr(v: &Value, k: &str) -> Vec<Value> {
    v[k].as_array().cloned().unwrap_or_default()
}

fn str_of<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

fn host_title(h: &str) -> &'static str {
    match h {
        "github" | "github.com" => "GitHub",
        "gitlab" | "gitlab.com" => "GitLab",
        "bitbucket" | "bitbucket.org" => "Bitbucket",
        _ => "Git host",
    }
}

fn state_tone(s: &str) -> (&'static str, Tone) {
    match s {
        "valid" => ("Valid", Tone::Ok),
        "key-missing" => ("Key missing", Tone::Bad),
        "key-not-on-account" => ("Key not on account", Tone::Warn),
        "email-not-verified" => ("Email not verified", Tone::Warn),
        "no-account" => ("Not signed in", Tone::Neutral),
        _ => ("Unknown", Tone::Neutral),
    }
}

/// An item with no buttons still takes a button's height (else the next row starts inside it).
fn keep_height(ui: &mut egui::Ui) {
    ui.allocate_exact_size(vec2(0.0, 28.0), egui::Sense::hover());
}

fn error_note(ui: &mut egui::Ui, v: &Value) -> bool {
    if let Some(e) = v["error"].as_str() {
        note(ui, e, tok().bad);
        return true;
    }
    false
}

pub fn page(app: &mut App, ui: &mut egui::Ui) {
    page_title(ui, "Git", Some("Your accounts, git identities, cloning, and the hook that keeps keys out of commits."));
    page_scroll(ui, |ui| {
        let mut m = Masonry::begin(ui, "git");
        m.item(ui, |ui| accounts_card(app, ui));
        m.item(ui, |ui| profiles_card(app, ui));
        m.item(ui, |ui| setup_card(app, ui));
        m.item(ui, |ui| clone_card(app, ui));
        m.item(ui, |ui| hook_card(app, ui));
        m.end(ui);
        ui.add_space(24.0);
    });
}

// accounts ------------------------------------------------------------------------------------------------------------

fn accounts_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let data = app.fetch("git-accounts", "/api/git/accounts", Duration::from_secs(30)).unwrap_or(Value::Null);
    // A browser sign-in in progress: its code until the person approves.
    if let Some(v) = app.answer("git-device")
        && let Some(id) = v["id"].as_str()
    {
        *app.field("git.device") = id.to_string();
        if let Some(u) = v["verificationUri"].as_str() {
            app.open_web(u);
        }
    }
    let device = app.field("git.device").clone();
    card_fit(ui, |ui| {
        section(ui, "Accounts", Some("Sign in once: Forge checks your profiles against the account, adds SSH keys, lists repos and pull requests. Tokens stay in Forge's vault."));
        if error_note(ui, &data) {
            return;
        }
        let accounts = arr(&data, "accounts");
        if accounts.is_empty() {
            ui.label(rt("No account yet.", Type::Body, t.text2));
        }
        for (i, a) in accounts.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let id = str_of(a, "id").to_string();
            let verified: Vec<&str> = a["emails"].as_array().into_iter().flatten().filter(|e| e["verified"] == true).filter_map(|e| e["email"].as_str()).collect();
            let mut sub = format!("{} · {}", host_title(str_of(a, "host")), if verified.is_empty() { "no verified e-mail".to_string() } else { verified.join(", ") });
            let orgs: Vec<&str> = a["orgs"].as_array().into_iter().flatten().filter_map(|o| o.as_str()).collect();
            if !orgs.is_empty() {
                sub.push_str(&format!(" · {}", orgs.join(", ")));
            }
            let tag = a["error"].as_str().map(|_| ("Needs sign-in", Tone::Bad));
            let (mut refresh, mut out) = (false, false);
            item(ui, Lead::Icon(icon_key, t.text3), str_of(a, "login"), tag, &sub, |ui| {
                out = icon_button(ui, icon_x, "Sign out (the token is deleted from the vault)").clicked();
                let busy = app.busy(&format!("git-acct:{id}"));
                refresh = btn(ui, Some(icon_restart), "Check", Kind::Secondary, Size::Sm, !busy, busy).clicked();
            });
            if let Some(e) = a["error"].as_str() {
                note(ui, e, t.bad);
            }
            if refresh {
                app.act(&format!("git-acct:{id}"), "POST", format!("/api/git/accounts/{}/refresh", enc(&id)), json!({}), "Checked.", &["git-accounts"]);
            }
            if out {
                app.act(&format!("git-acct:{id}"), "DELETE", format!("/api/git/accounts/{}", enc(&id)), json!({}), "Signed out.", &["git-accounts"]);
            }
        }
        ui.add_space(10.0);
        // Browser sign-in, waiting for the person.
        if !device.is_empty() {
            let st = app.fetch(&format!("git-device:{device}"), &format!("/api/git/accounts/device/{}", enc(&device)), Duration::from_secs(2)).unwrap_or(Value::Null);
            match str_of(&st, "state") {
                "done" => {
                    app.toast(format!("Signed in as {}.", str_of(&st, "account")), true);
                    app.field("git.device").clear();
                    app.sh.lock().unwrap().asked.remove("git-accounts");
                }
                "failed" => {
                    note(ui, &format!("Sign-in failed: {}", str_of(&st, "error")), t.bad);
                    if button(ui, "Close", Kind::Ghost, Size::Sm).clicked() {
                        app.field("git.device").clear();
                    }
                }
                _ => {
                    callout(Tone::Accent).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(rt(format!("Type this code at {}:", host_title(str_of(&st, "host"))), Type::Body, t.text1));
                        ui.horizontal(|ui| {
                            ui.label(rt(str_of(&st, "userCode"), Type::Title, t.text1));
                            if button(ui, "Copy", Kind::Secondary, Size::Sm).clicked() {
                                ui.ctx().copy_text(str_of(&st, "userCode").to_string());
                            }
                            if button_icon(ui, icon_external, "Open the page", Kind::Secondary, Size::Sm).clicked() {
                                app.open_web(str_of(&st, "verificationUri"));
                            }
                            if button(ui, "Cancel", Kind::Ghost, Size::Sm).clicked() {
                                app.field("git.device").clear();
                            }
                        });
                    });
                }
            }
            ui.add_space(8.0);
        }
        sign_in_row(app, ui, &data);
    });
}

fn sign_in_row(app: &mut App, ui: &mut egui::Ui, data: &Value) {
    let t = tok();
    let browser: Vec<String> = arr(data, "browserSignIn").iter().filter_map(|x| x.as_str().map(String::from)).collect();
    ui.horizontal_wrapped(|ui| {
        ui.label(rt("Sign in:", Type::Label, t.text2));
        for h in &browser {
            let busy = app.busy("git-device");
            if btn(ui, Some(icon_globe), &format!("{} in the browser", host_title(h)), Kind::Secondary, Size::Sm, !busy, busy).clicked() {
                app.act("git-device", "POST", "/api/git/accounts/device".into(), json!({"host": h}), "", &[]);
            }
        }
        if data["cli"]["gh"] == true && button(ui, "From gh", Kind::Ghost, Size::Sm).on_hover_text("Use the GitHub account the gh CLI is signed in with").clicked() {
            app.act("git-import", "POST", "/api/git/accounts/import".into(), json!({"host": "github"}), "Signed in from gh.", &["git-accounts"]);
        }
        if data["cli"]["glab"] == true && button(ui, "From glab", Kind::Ghost, Size::Sm).on_hover_text("Use the GitLab account the glab CLI is signed in with").clicked() {
            app.act("git-import", "POST", "/api/git/accounts/import".into(), json!({"host": "gitlab"}), "Signed in from glab.", &["git-accounts"]);
        }
    });
    ui.add_space(6.0);
    // A token (Bitbucket: user name + app password), typed here only.
    let hosts = ["github", "gitlab", "bitbucket"];
    let mut cur: usize = app.field("git.tok.host").parse().unwrap_or(0).min(2);
    ui.horizontal_wrapped(|ui| {
        if segmented(ui, egui::Id::unique("git-tok-host"), &[("GitHub", None), ("GitLab", None), ("Bitbucket", None)], &mut cur) {
            *app.field("git.tok.host") = cur.to_string();
        }
        if cur == 2 {
            text_input(ui, app.field("git.tok.user"), "Bitbucket user name", 150.0);
        }
        let hint = if cur == 2 { "App password" } else { "Personal access token" };
        ui.add(egui::TextEdit::singleline(app.field("git.tok.value")).password(true).hint_text(hint).desired_width(220.0).margin(vec2(10.0, 7.0)));
        let ready = !app.field("git.tok.value").trim().is_empty() && (cur != 2 || !app.field("git.tok.user").trim().is_empty());
        let busy = app.busy("git-token");
        if btn(ui, None, "Sign in", Kind::Primary, Size::Sm, ready && !busy, busy).clicked() {
            let token = std::mem::take(app.field("git.tok.value"));
            let user = app.field("git.tok.user").trim().to_string();
            let mut body = json!({"host": hosts[cur], "token": token});
            if cur == 2 {
                body["username"] = json!(user);
            }
            app.act("git-token", "POST", "/api/git/accounts/token".into(), body, "Signed in.", &["git-accounts"]);
        }
    });
    ui.label(rt(
        match cur {
            0 => "GitHub token scopes: repo, read:org, user:email, write:public_key.",
            1 => "GitLab token scopes: api, read_user.",
            _ => "Bitbucket app password permissions: Account read and write, Repositories read and write, Pull requests read and write.",
        },
        Type::Caption,
        t.text3,
    ));
}

// profiles ------------------------------------------------------------------------------------------------------------

fn profiles_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let data = app.fetch("git-accounts", "/api/git/accounts", Duration::from_secs(30)).unwrap_or(Value::Null);
    let rows = arr(&data, "validity");
    card_fit(ui, |ui| {
        section(ui, "Profiles", Some("Each git identity on each host it uses. Fix adds the profile's SSH key to its account."));
        if rows.is_empty() {
            ui.label(rt("No profiles yet: use Auto setup below, or Settings > Git profiles.", Type::Body, t.text2));
        }
        let q = if rows.len() > 4 { super::find::filter_row(app, ui, "find.git-profiles", "Filter profiles") } else { String::new() };
        let rows: Vec<&Value> = rows.iter().filter(|r| super::find::hit(&q, &[&super::find::strings(r)])).collect();
        for (i, r) in rows.iter().copied().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let name = str_of(r, "profile").to_string();
            let host = str_of(r, "host").to_string();
            let (label, tone) = state_tone(str_of(r, "state"));
            let mut fix = false;
            item(ui, Lead::Icon(icon_branch, t.text3), &format!("{name} on {host}"), Some((label, tone)), str_of(r, "detail"), |ui| {
                keep_height(ui);
                if r["fixable"] == true {
                    let busy = app.busy(&format!("git-fix:{name}"));
                    fix = btn(ui, None, "Fix", Kind::Primary, Size::Sm, !busy, busy).on_hover_text("Adds this profile's public key to the account").clicked();
                }
            });
            if fix {
                app.act(&format!("git-fix:{name}"), "POST", format!("/api/git/profiles/{}/fix", enc(&name)), json!({"host": host}), "Key added to the account.", &["git-accounts"]);
            }
        }
    });
}

// auto setup ----------------------------------------------------------------------------------------------------------

fn setup_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let data = app.fetch("git-setup", "/api/git/setup", Duration::from_secs(300)).unwrap_or(Value::Null);
    if let Some(v) = app.answer("git-setup-apply") {
        let saved: Vec<&str> = v["saved"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
        app.toast(format!("Profiles saved and written: {}.", saved.join(", ")), true);
    }
    card_fit(ui, |ui| {
        section(ui, "Auto setup", Some("What Forge found on this computer (git config, SSH public keys, gh / glab, your projects' remotes) and the profiles it proposes."));
        if data.is_null() {
            ui.label(rt("Looking at git config, SSH keys and each project's remote…", Type::Caption, t.text3));
            skeleton_rows(ui, 2, 40.0);
            return;
        }
        if error_note(ui, &data) {
            return;
        }
        let proposals = arr(&data, "proposals");
        let mut found = vec![];
        if let Some(e) = data["globalEmail"].as_str() {
            found.push(format!("global identity {e}"));
        }
        found.push(format!("{} SSH key{}", arr(&data, "keys").len(), if arr(&data, "keys").len() == 1 { "" } else { "s" }));
        let gh: Vec<&str> = data["ghAccounts"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
        if !gh.is_empty() {
            found.push(format!("gh: {}", gh.join(", ")));
        }
        for g in arr(&data, "glab") {
            found.push(format!("glab: {}", str_of(&g, "user")));
        }
        for h in arr(&data, "credentialHelpers") {
            found.push(format!("credential helper {}", str_of(&h, "helper")));
        }
        found.push(format!("{} project remote{}", arr(&data, "remotes").len(), if arr(&data, "remotes").len() == 1 { "" } else { "s" }));
        ui.label(rt(format!("Found: {}.", found.join(" · ")), Type::Caption, t.text2));
        ui.add_space(6.0);
        if proposals.is_empty() {
            ui.label(rt("Nothing new to propose: your profiles already cover what is here.", Type::Body, t.text2));
            return;
        }
        for (i, p) in proposals.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let pr = &p["profile"];
            let hosts: Vec<&str> = pr["hosts"].as_array().into_iter().flatten().filter_map(|h| h["hostname"].as_str()).collect();
            let reasons: Vec<&str> = p["reasons"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).collect();
            let sub = format!("{} · key {} · {}{}", str_of(pr, "authorEmail"), str_of(pr, "keyPath"), hosts.join(", "), if reasons.is_empty() { String::new() } else { format!(" · {}", reasons.join("; ")) });
            item(ui, Lead::Icon(icon_sparkle, t.accent), str_of(pr, "name"), None, &sub, keep_height);
        }
        ui.add_space(8.0);
        let busy = app.busy("git-setup-apply");
        if btn(ui, None, "Apply these profiles", Kind::Primary, Size::Sm, !busy, busy).on_hover_text("Saves them and writes your git and SSH config (a backup is kept)").clicked() {
            let profiles: Vec<Value> = proposals.iter().map(|p| p["profile"].clone()).collect();
            app.act("git-setup-apply", "POST", "/api/git/setup/apply".into(), json!({"profiles": profiles}), "", &["git-setup", "git-accounts", "profiles"]);
        }
    });
}

// clone ---------------------------------------------------------------------------------------------------------------

fn clone_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let accts = app.fetch("git-accounts", "/api/git/accounts", Duration::from_secs(30)).unwrap_or(Value::Null);
    let accounts = arr(&accts, "accounts");
    card_fit(ui, |ui| {
        section(ui, "Clone a repo", Some("Search your accounts' repos; Forge clones into the right projects folder with the matching profile and adds the project."));
        if accounts.is_empty() {
            ui.label(rt("Sign in to an account above to search its repos.", Type::Body, t.text2));
            return;
        }
        let mut pick = app.field("git.clone.acct").clone();
        ui.horizontal_wrapped(|ui| {
            let label = if pick.is_empty() { "All accounts".to_string() } else { pick.clone() };
            egui::ComboBox::from_id_salt("git-clone-acct").selected_text(label).show_ui(ui, |ui| {
                ui.selectable_value(&mut pick, String::new(), "All accounts");
                for a in &accounts {
                    let id = str_of(a, "id").to_string();
                    ui.selectable_value(&mut pick, id.clone(), id);
                }
            });
            let r = text_input(ui, app.field("git.clone.q"), "Repo name", 220.0);
            let go = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if button(ui, "Search", Kind::Secondary, Size::Sm).clicked() || go {
                let q = app.field("git.clone.q").trim().to_string();
                *app.field("git.clone.ran") = format!("{q}\u{1f}{pick}");
                app.sh.lock().unwrap().asked.remove("git-repos");
            }
        });
        *app.field("git.clone.acct") = pick;
        let ran = app.field("git.clone.ran").clone();
        if ran.is_empty() {
            return;
        }
        let (q, acct) = ran.split_once('\u{1f}').unwrap_or((&ran, ""));
        let path = format!("/api/git/repos?q={}{}", enc(q), if acct.is_empty() { String::new() } else { format!("&account={}", enc(acct)) });
        let Some(res) = app.fetch("git-repos", &path, Duration::from_secs(3600)) else {
            skeleton_rows(ui, 3, 40.0);
            return;
        };
        if error_note(ui, &res) {
            return;
        }
        for e in arr(&res, "errors") {
            note(ui, &format!("{}: {}", str_of(&e, "account"), str_of(&e, "error")), t.warn);
        }
        let repos = arr(&res, "repos");
        if repos.is_empty() {
            ui.label(rt("No repo matches.", Type::Body, t.text2));
        }
        for (i, r) in repos.iter().take(40).enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let repo = &r["repo"];
            let full = str_of(repo, "fullName").to_string();
            let acct = str_of(r, "account").to_string();
            let sub = format!("{} · {}{}", acct, if repo["private"] == true { "private" } else { "public" }, if str_of(repo, "description").is_empty() { String::new() } else { format!(" · {}", str_of(repo, "description")) });
            let mut go = false;
            item(ui, Lead::Icon(icon_folder, t.text3), &full, None, &sub, |ui| {
                let busy = app.busy(&format!("git-clone:{full}"));
                go = btn(ui, None, "Clone", Kind::Secondary, Size::Sm, !busy, busy).clicked();
            });
            if go {
                app.act(&format!("git-clone:{full}"), "POST", "/api/git/clone".into(), json!({"account": acct, "repo": full}), &format!("Cloned {full}: it is in Projects."), &["projects"]);
            }
        }
    });
}

// the hook ------------------------------------------------------------------------------------------------------------

fn hook_card(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    let data = app.fetch("git-hooks", "/api/git/hooks", Duration::from_secs(60)).unwrap_or(Value::Null);
    card_fit(ui, |ui| {
        section(ui, "Secret check on commit", Some("A pre-commit hook in every project's repo stops commits of dotenv files, private keys and lines that look like secrets."));
        if data.is_null() {
            ui.label(rt("Looking at each project's repo…", Type::Caption, t.text3));
            skeleton_rows(ui, 2, 28.0);
            return;
        }
        if error_note(ui, &data) {
            return;
        }
        let mut on = data["on"] != false;
        let before = on;
        ui.horizontal(|ui| {
            toggle(ui, &mut on, "Install the hook in every project");
            if on && button(ui, "Check now", Kind::Ghost, Size::Sm).clicked() {
                app.act("git-hooks-install", "POST", "/api/git/hooks/install".into(), json!({}), "Hooks checked.", &["git-hooks"]);
            }
        });
        if on != before {
            app.act("git-hook-switch", "PUT", "/api/packages/git/config".into(), json!({"values": {"secret_hook": on}, "log": if on { "secret hook switched on in the window" } else { "secret hook switched off in the window" }}), "", &["git-hooks"]);
            app.act("git-hooks-install", "POST", "/api/git/hooks/install".into(), json!({}), "", &["git-hooks"]);
        }
        for r in arr(&data, "repos") {
            let (label, tone) = match str_of(&r, "state") {
                "installed" => ("On", Tone::Ok),
                "foreign" => ("Another hook", Tone::Warn),
                "hooks-path" => ("Uses core.hooksPath", Tone::Warn),
                _ => ("Off", Tone::Neutral),
            };
            ui.horizontal(|ui| {
                badge(ui, label, tone);
                ui.label(rt(super::tilde(str_of(&r, "repo")), Type::Caption, t.text2));
            });
        }
    });
}

// the project tab -----------------------------------------------------------------------------------------------------

pub fn project_tab(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    page_scroll(ui, |ui| project_git(app, ui, p));
}

fn project_git(app: &mut App, ui: &mut egui::Ui, p: &Proj) {
    let t = tok();
    let key = format!("git-proj:{}", p.id);
    let Some(data) = app.fetch(&key, &format!("/api/git/projects/{}", enc(&p.id)), Duration::from_secs(15)) else {
        skeleton_rows(ui, 3, 44.0);
        return;
    };
    if error_note(ui, &data) {
        return;
    }
    let repos = arr(&data, "repos");
    if repos.is_empty() {
        empty_state(ui, icon_branch, "Not a git repo", "Publish it to make it one: Forge commits it as your profile and creates the repo on your account.", None);
        publish_card(app, ui, p, &key);
        return;
    }
    let pull_modes = ["ff-only", "rebase", "merge"];
    let mode_key = format!("git.pullmode:{}", p.id);
    let mut mode = app.field(&mode_key).parse::<usize>().ok().filter(|m| *m < 3).or_else(|| pull_modes.iter().position(|m| Some(*m) == data["pullMode"].as_str())).unwrap_or(0);
    let mut m = Masonry::begin(ui, "git-tab");
    for repo in &repos {
        let rel = str_of(repo, "rel").to_string();
        let body = |extra: Value| {
            let mut b = json!({"repo": rel});
            if let (Some(o), Some(x)) = (b.as_object_mut(), extra.as_object()) {
                o.extend(x.clone());
            }
            b
        };
        m.card(ui, |ui| {
            let head = repo["branch"].as_str().map(String::from).unwrap_or_else(|| format!("detached at {}", str_of(repo, "head")));
            ui.horizontal(|ui| {
                ui.label(rt(if rel == "." { p.name.clone() } else { rel.clone() }, Type::Heading, t.text1));
                badge(ui, &head, Tone::Accent);
                let dirty = repo["dirty"].as_u64().unwrap_or(0);
                if dirty > 0 {
                    badge(ui, &format!("{dirty} uncommitted"), Tone::Warn);
                }
                if repo["hook"] == "installed" {
                    badge(ui, "Secret check on", Tone::Ok);
                }
            });
            let fetched = repo["fetchedAt"].as_i64().filter(|x| *x > 0).map(|ms| format!("fetched {}", ago(ms))).unwrap_or_else(|| "not fetched yet".into());
            let remote = arr(repo, "remotes").first().map(|r| format!("{} · {}", str_of(r, "name"), str_of(r, "url"))).unwrap_or_else(|| "no remote".into());
            ui.label(rt(format!("{remote} · {fetched}"), Type::Caption, t.text2));
            if let Some(e) = repo["fetchError"].as_str() {
                note(ui, &format!("Last fetch failed: {e}"), t.warn);
            }
            ui.add_space(6.0);
            let busy = app.busy(&format!("{key}:act"));
            let has_remote = !arr(repo, "remotes").is_empty();
            ui.horizontal_wrapped(|ui| {
                if has_remote {
                    if btn(ui, Some(icon_restart), "Fetch", Kind::Secondary, Size::Sm, !busy, busy).clicked() {
                        app.act(&format!("{key}:act"), "POST", format!("/api/git/projects/{}/fetch", enc(&p.id)), body(json!({})), "Fetched.", &[&key]);
                    }
                    if btn(ui, None, "Pull", Kind::Secondary, Size::Sm, !busy, false).clicked() {
                        app.act(&format!("{key}:act"), "POST", format!("/api/git/projects/{}/pull", enc(&p.id)), body(json!({"mode": pull_modes[mode]})), "Pulled.", &[&key]);
                    }
                    if btn(ui, None, "Push", Kind::Secondary, Size::Sm, !busy, false).clicked() {
                        app.act(&format!("{key}:act"), "POST", format!("/api/git/projects/{}/push", enc(&p.id)), body(json!({})), "Pushed.", &[&key]);
                    }
                    ui.label(rt("Pull:", Type::Caption, t.text3));
                    if segmented(ui, egui::Id::unique(("git-pull-mode", &p.id, &rel)), &[("Fast-forward", None), ("Rebase", None), ("Merge", None)], &mut mode) {
                        *app.field(&mode_key) = mode.to_string();
                    }
                    if let Some(w) = arr(repo, "remotes").first().and_then(|r| r["web"].as_str().map(String::from)).filter(|w| !w.is_empty())
                        && button_icon(ui, icon_external, "Open", Kind::Ghost, Size::Sm).clicked()
                    {
                        app.open_web(&w);
                    }
                }
            });
            ui.add_space(6.0);
            section(ui, "Branches", None);
            for (i, b) in arr(repo, "branches").iter().take(30).enumerate() {
                if i > 0 {
                    hairline(ui);
                }
                let mut sub = format!("{} · {}", str_of(b, "head"), str_of(b, "subject"));
                if let Some(at) = b["at"].as_i64().filter(|x| *x > 0) {
                    sub.push_str(&format!(" · {}", ago(at)));
                }
                let (a, bh) = (b["ahead"].as_u64().unwrap_or(0), b["behind"].as_u64().unwrap_or(0));
                let tag = if b["gone"] == true {
                    Some(("Gone on remote".to_string(), Tone::Warn))
                } else if b["upstream"].is_null() {
                    Some(("Local only".to_string(), Tone::Neutral))
                } else if a == 0 && bh == 0 {
                    Some(("Up to date".to_string(), Tone::Ok))
                } else {
                    Some((format!("{a} ahead · {bh} behind"), if bh > 0 { Tone::Warn } else { Tone::Accent }))
                };
                let title = if b["current"] == true { format!("{} (current)", str_of(b, "name")) } else { str_of(b, "name").to_string() };
                item(ui, Lead::Icon(icon_branch, if b["current"] == true { t.accent } else { t.text3 }), &title, tag.as_ref().map(|(s, tn)| (s.as_str(), *tn)), &sub, keep_height);
            }
            let wts = arr(repo, "worktrees");
            if wts.len() > 1 {
                ui.add_space(6.0);
                section(ui, "Worktrees", None);
                for w in wts {
                    let pair = w.as_array().cloned().unwrap_or_default();
                    ui.label(rt(format!("{}  ·  {}", pair.get(1).and_then(|x| x.as_str()).unwrap_or(""), super::tilde(pair.first().and_then(|x| x.as_str()).unwrap_or(""))), Type::Caption, t.text2));
                }
            }
        });
        let known = arr(repo, "remotes").first().is_some_and(|r| r["kind"].is_string());
        if known {
            m.item(ui, |ui| prs_card(app, ui, p, &rel, repo));
        } else if arr(repo, "remotes").is_empty() {
            m.item(ui, |ui| publish_card(app, ui, p, &key));
        }
    }
    m.end(ui);
}

fn prs_card(app: &mut App, ui: &mut egui::Ui, p: &Proj, rel: &str, repo: &Value) {
    let t = tok();
    let key = format!("git-prs:{}:{rel}", p.id);
    let data = app.fetch(&key, &format!("/api/git/projects/{}/prs?repo={}", enc(&p.id), enc(rel)), Duration::from_secs(60)).unwrap_or(Value::Null);
    let word = data["word"].as_str().unwrap_or("pull request").to_string();
    card_fit(ui, |ui| {
        section(ui, &format!("Open {word}s"), None);
        if data.is_null() {
            skeleton_rows(ui, 2, 40.0);
            return;
        }
        if error_note(ui, &data) {
            return;
        }
        let prs = arr(&data, "prs");
        if prs.is_empty() {
            ui.label(rt(format!("No open {word}s."), Type::Body, t.text2));
        }
        for (i, pr) in prs.iter().enumerate() {
            if i > 0 {
                hairline(ui);
            }
            let c = &pr["checks"];
            let tag = match str_of(c, "state") {
                "passing" => Some(("Checks pass", Tone::Ok)),
                "failing" => Some(("Checks fail", Tone::Bad)),
                "pending" => Some(("Checks running", Tone::Warn)),
                _ => None,
            };
            let sub = format!("#{} · {} -> {} · {}{}", pr["number"], str_of(pr, "head"), str_of(pr, "base"), str_of(pr, "author"), if pr["draft"] == true { " · draft" } else { "" });
            let mut open = false;
            item(ui, Lead::None, str_of(pr, "title"), tag, &sub, |ui| {
                open = button_icon(ui, icon_external, "Open", Kind::Secondary, Size::Sm).clicked();
            });
            if open {
                app.open_web(str_of(pr, "url"));
            }
        }
        // A new one from the current branch.
        let cur = arr(repo, "branches").into_iter().find(|b| b["current"] == true);
        if let Some(cur) = cur {
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let f = format!("git.pr.title:{}:{rel}", p.id);
                if app.field(&f).is_empty() {
                    *app.field(&f) = str_of(&cur, "subject").to_string();
                }
                text_input(ui, app.field(&f), "Title", 280.0);
                let fb = format!("git.pr.base:{}:{rel}", p.id);
                text_input(ui, app.field(&fb), "Into (default branch)", 150.0);
                let busy = app.busy(&format!("{key}:new"));
                if btn(ui, Some(icon_plus), &format!("Open {word} from {}", str_of(&cur, "name")), Kind::Primary, Size::Sm, !busy, busy).clicked() {
                    let title = app.field(&f).trim().to_string();
                    let base = app.field(&fb).trim().to_string();
                    let mut body = json!({"repo": rel, "title": title});
                    if !base.is_empty() {
                        body["base"] = json!(base);
                    }
                    app.act(&format!("{key}:new"), "POST", format!("/api/git/projects/{}/prs", enc(&p.id)), body, &format!("{} opened.", word[..1].to_uppercase() + &word[1..]), &[&key, &format!("git-proj:{}", p.id)]);
                }
            });
        }
    });
}

fn publish_card(app: &mut App, ui: &mut egui::Ui, p: &Proj, refresh: &str) {
    let t = tok();
    if let Some(v) = app.answer(&format!("git-publish:{}", p.id)) {
        if let Some(e) = v["pushError"].as_str() {
            app.toast(format!("Created, but the push failed: {e}"), false);
        } else if let Some(u) = v["repo"]["webUrl"].as_str() {
            app.toast(format!("Published: {u}"), true);
        }
    }
    card_fit(ui, |ui| {
        section(ui, "Publish", Some("Creates the repo on your account, commits what is here as your profile, and pushes. Files that look like secrets stop it."));
        let hosts = ["github", "gitlab", "bitbucket"];
        let mut cur: usize = app.field(&format!("git.pub.host:{}", p.id)).parse().unwrap_or(0).min(2);
        let mut public = app.field(&format!("git.pub.public:{}", p.id)) == "1";
        ui.horizontal_wrapped(|ui| {
            if segmented(ui, egui::Id::unique(("git-pub-host", &p.id)), &[("GitHub", None), ("GitLab", None), ("Bitbucket", None)], &mut cur) {
                *app.field(&format!("git.pub.host:{}", p.id)) = cur.to_string();
            }
            if toggle(ui, &mut public, "Public").changed() {
                *app.field(&format!("git.pub.public:{}", p.id)) = if public { "1".into() } else { String::new() };
            }
            text_input(ui, app.field(&format!("git.pub.owner:{}", p.id)), "Org (optional)", 140.0);
        });
        ui.add_space(6.0);
        let busy = app.busy(&format!("git-publish:{}", p.id));
        if btn(ui, None, &format!("Publish to {}", host_title(hosts[cur])), Kind::Primary, Size::Sm, !busy, busy).clicked() {
            let owner = app.field(&format!("git.pub.owner:{}", p.id)).trim().to_string();
            let mut body = json!({"host": hosts[cur], "visibility": if public { "public" } else { "private" }});
            if !owner.is_empty() {
                body["owner"] = json!(owner);
            }
            app.act(&format!("git-publish:{}", p.id), "POST", format!("/api/git/projects/{}/publish", enc(&p.id)), body, "", &[refresh]);
        }
        ui.label(rt("Private unless you switch Public on.", Type::Caption, t.text3));
    });
}

/// Canned answers for the window's screenshots (`ui::shot`).
#[cfg(test)]
pub fn shot_data(d: &mut std::collections::HashMap<String, Value>) {
    d.insert(
        "git-accounts".into(),
        json!({"accounts": [
            {"id": "github:ada", "host": "github", "login": "ada", "emails": [{"email": "ada@example.com", "verified": true}], "orgs": ["acme"], "keys": []},
            {"id": "gitlab:ada-work", "host": "gitlab", "login": "ada-work", "emails": [{"email": "ada@company.example", "verified": true}], "orgs": [], "keys": [], "error": "the sign-in is no longer valid: sign in again"}],
          "validity": [
            {"profile": "personal", "host": "github.com", "state": "valid", "account": "github:ada", "detail": "signs in and commits as ada", "fixable": false},
            {"profile": "work", "host": "gitlab.com", "state": "key-not-on-account", "account": "gitlab:ada-work", "detail": "the work key is not on ada-work's GitLab account", "fixable": true},
            {"profile": "work", "host": "github.com", "state": "email-not-verified", "account": "github:ada", "detail": "ada@company.example is not a verified e-mail of ada on GitHub", "fixable": false}],
          "browserSignIn": ["github", "gitlab"], "cli": {"gh": true, "glab": false}}),
    );
    d.insert(
        "git-setup".into(),
        json!({"globalEmail": "ada@example.com", "keys": [{"path": "a"}, {"path": "b"}], "ghAccounts": ["ada"], "glab": [], "credentialHelpers": [{"helper": "manager"}], "remotes": [{}, {}, {}],
          "proposals": [{"profile": {"name": "client", "authorEmail": "ada@client.example", "keyPath": "(new key)", "hosts": [{"hostname": "bitbucket.org"}]}, "reasons": ["repos in ~/projects/client use it", "shop pushes to bitbucket.org"]}]}),
    );
    d.insert("git-hooks".into(), json!({"on": true, "repos": [{"repo": "/home/me/projects/netify", "state": "installed"}, {"repo": "/home/me/projects/billing", "state": "hooks-path"}]}));
    d.insert(
        "git-proj:netify".into(),
        json!({"pullMode": "ff-only", "repos": [{"rel": ".", "path": "/home/me/projects/netify", "branch": "feature/login", "head": "4f2a9c1", "dirty": 2, "hook": "installed", "fetchedAt": 0,
            "remotes": [{"name": "origin", "url": "git@github.com:acme/netify.git", "kind": "github", "web": "https://github.com/acme/netify"}],
            "branches": [
                {"name": "feature/login", "upstream": "origin/feature/login", "ahead": 2, "behind": 0, "current": true, "head": "4f2a9c1", "subject": "Login with magic links", "at": 0},
                {"name": "main", "upstream": "origin/main", "ahead": 0, "behind": 3, "current": false, "head": "a1b2c3d", "subject": "Release 1.4", "at": 0},
                {"name": "spike/cache", "upstream": null, "ahead": 0, "behind": 0, "current": false, "head": "9e8d7c6", "subject": "Try a cache", "at": 0}],
            "worktrees": [["/home/me/projects/netify", "feature/login"], ["/home/me/.forge/worktrees/netify-fix", "fix/typo"]]}]}),
    );
    d.insert(
        "git-prs:netify:.".into(),
        json!({"word": "pull request", "prs": [
            {"number": 42, "title": "Login with magic links", "head": "feature/login", "base": "main", "author": "ada", "url": "https://github.com/acme/netify/pull/42", "checks": {"state": "pending"}},
            {"number": 39, "title": "Bump next to 15.1", "head": "deps/next", "base": "main", "author": "renovate", "url": "", "checks": {"state": "failing"}}]}),
    );
}
