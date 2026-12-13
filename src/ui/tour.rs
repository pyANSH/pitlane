//! The welcome tour (PLAN-v5 §1): a small card at the bottom right on the first start, one step at a time: is Forge
//! installed and Docker there, git sign-in, a first project, the vault, agents, packages. Each step says what it is,
//! whether it is done (when the engine knows), and takes you there. Skippable; shown once (`layout.json` `tourDone`);
//! Settings > Layout replays it. It never shows in tests or screenshots.

use super::theme::*;
use super::{App, Dialog, Page, enc};
use eframe::egui::{self, vec2};
use std::sync::Mutex;
use std::time::Duration;

/// What the engine says about each step (None: not known yet, or nothing to check).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub engine: bool,
    pub docker: Option<bool>,
    pub git: Option<bool>,
    pub projects: bool,
    pub keys: Option<bool>,
    pub agents: Option<bool>,
    pub packages: Option<bool>,
}

/// Where a step's button takes the person.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Go {
    Settings,
    AddProject,
    Keys,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub id: &'static str,
    pub title: &'static str,
    pub text: &'static str,
    pub done: Option<bool>,
    pub go: Go,
    pub go_label: &'static str,
}

/// The tour's steps, with what is known about each.
pub fn steps(f: &Facts) -> Vec<Step> {
    let install = match (f.engine, f.docker) {
        (false, _) => Some(false),
        (true, d) => d,
    };
    vec![
        Step { id: "install", title: "Forge is installed", text: "Forge's engine runs your apps and keeps your keys. Databases run in Docker, so nothing else lands on your computer.", done: install, go: Go::Settings, go_label: "See health" },
        Step { id: "git", title: "Sign in to git", text: "Install the Git package, then let Forge set up your identities and keys for GitHub, GitLab and Bitbucket.", done: f.git, go: Go::Settings, go_label: "Open packages" },
        Step { id: "project", title: "Your first project", text: "Add a folder you work on. Forge finds what it runs, its port and what it needs.", done: Some(f.projects), go: Go::AddProject, go_label: "Add a project" },
        Step { id: "vault", title: "Keys live in the vault", text: "Put API keys and passwords in Forge's vault instead of a dotenv file. Agents see names, never values.", done: if f.projects { f.keys } else { Some(false) }, go: Go::Keys, go_label: "Open keys" },
        Step { id: "agents", title: "Connect your agents", text: "Give Claude Code and T3 Code Forge's tools, so they start, stop and read logs here instead of in a terminal.", done: f.agents, go: Go::Settings, go_label: "Open settings" },
        Step { id: "packages", title: "Add what you use", text: "Everything beyond the core is a package: worktrees, checkpoints, pipelines, the phone app. Install only what you need.", done: f.packages, go: Go::Settings, go_label: "Open packages" },
    ]
}

/// The step after `i` (None: the tour ends).
pub fn next(i: usize, n: usize) -> Option<usize> {
    (i + 1 < n).then_some(i + 1)
}

/// The step before `i`.
pub fn back(i: usize) -> usize {
    i.saturating_sub(1)
}

/// The step on screen (None: no tour), and whether the first-run check ran.
static STEP: Mutex<(Option<usize>, bool)> = Mutex::new((None, false));

/// Settings > Layout > Replay.
pub fn replay() {
    *STEP.lock().unwrap() = (Some(0), true);
}

fn end() {
    *STEP.lock().unwrap() = (None, true);
    super::layout::set(|l| l.tour_done = true);
}

/// The step on screen; the first call starts the tour when it was never finished. Tests: none, unless replayed.
fn current() -> Option<usize> {
    let mut g = STEP.lock().unwrap();
    if !g.1 {
        g.1 = true;
        if !cfg!(test) && !super::layout::get().tour_done {
            g.0 = Some(0);
        }
    }
    g.0
}

fn facts(app: &mut App) -> Facts {
    let online = app.sh.lock().unwrap().online;
    let st = app.st();
    let installed: Vec<&str> = super::packages::installed(app).iter().map(|p| p.name()).collect();
    let doctor = app.fetch("doctor", "/api/setup/doctor", Duration::from_secs(120));
    let docker = doctor.as_ref().and_then(|d| d["checks"].as_array().and_then(|a| a.iter().find(|c| c["id"] == "docker")).map(|c| c["level"] == "ok"));
    let git = if installed.contains(&"git") { app.fetch("tour-git", "/api/git/profiles", Duration::from_secs(30)).map(|v| v.as_array().is_some_and(|a| !a.is_empty())) } else { Some(false) };
    let keys = st.projects.first().map(|p| p.id.clone()).and_then(|id| app.fetch("tour-keys", &format!("/api/projects/{}/env/names", enc(&id)), Duration::from_secs(30))).map(|v| v["names"].as_array().is_some_and(|a| !a.is_empty()));
    let agents = app.fetch("tour-agents", "/api/setup/agents", Duration::from_secs(60)).and_then(|v| v["forgeMcp"].as_bool());
    let packages = super::packages::installed(app);
    Facts { engine: online, docker, git, projects: !st.projects.is_empty(), keys, agents, packages: Some(!packages.is_empty()) }
}

fn go(app: &mut App, to: Go) {
    match to {
        Go::Settings => app.page = Page::Settings,
        Go::AddProject => {
            app.page = Page::Projects;
            app.dialog = Some(Dialog::AddProject);
        }
        Go::Keys => match app.st().projects.first().map(|p| p.id.clone()) {
            Some(id) => app.open_project(&id, 2),
            None => {
                app.page = Page::Projects;
                app.dialog = Some(Dialog::AddProject);
            }
        },
    }
}

/// The tour's card, over the page (the page stays usable under it).
pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(i) = current() else { return };
    if app.dialog.is_some() {
        return;
    }
    let list = steps(&facts(app));
    let i = i.min(list.len() - 1);
    let s = list[i].clone();
    let t = tok();
    let (mut to_next, mut to_back, mut skip, mut there) = (false, false, false, false);
    egui::Area::new(egui::Id::unique("welcome-tour")).order(egui::Order::Foreground).anchor(egui::Align2::RIGHT_BOTTOM, vec2(-24.0, -24.0)).show(ctx, |ui| {
        egui::Frame::new().fill(t.surface3).stroke(egui::Stroke::new(1.0, t.edge)).shadow(t.e2.key).corner_radius(12).inner_margin(egui::Margin::same(16)).show(ui, |ui| {
            ui.set_width(360.0);
            ui.horizontal(|ui| {
                ui.label(rt(format!("Welcome to Forge · {} of {}", i + 1, list.len()), Type::Micro, t.text3));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    skip = ghost(ui, "Skip tour").clicked();
                });
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(rt(s.title, Type::Heading, t.text1));
                match s.done {
                    Some(true) => {
                        badge(ui, "Done", Tone::Ok);
                    }
                    Some(false) => {
                        badge(ui, "To do", Tone::Warn);
                    }
                    None => {}
                }
            });
            ui.add_space(4.0);
            ui.add(egui::Label::new(rt(s.text, Type::Body, t.text2)).wrap());
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                there = btn(ui, None, s.go_label, Kind::Secondary, Size::Sm, true, false).clicked();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    to_next = btn(ui, None, if next(i, list.len()).is_some() { "Next" } else { "Finish" }, Kind::Primary, Size::Sm, true, false).clicked();
                    if i > 0 {
                        to_back = btn(ui, None, "Back", Kind::Ghost, Size::Sm, true, false).clicked();
                    }
                });
            });
        });
    });
    if there {
        go(app, s.go);
    }
    if skip {
        end();
    } else if to_back {
        STEP.lock().unwrap().0 = Some(back(i));
    } else if to_next {
        match next(i, list.len()) {
            Some(n) => STEP.lock().unwrap().0 = Some(n),
            None => end(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_follow_what_the_engine_knows() {
        let none = Facts::default();
        let s = steps(&none);
        assert_eq!(s.iter().map(|x| x.id).collect::<Vec<_>>(), ["install", "git", "project", "vault", "agents", "packages"]);
        assert_eq!(s[0].done, Some(false), "no engine: not installed yet");
        assert_eq!(s[2].done, Some(false));
        assert_eq!(s[3].done, Some(false), "no project: no keys yet");
        assert_eq!(s[4].done, None, "agents unknown: no mark");
        let f = Facts { engine: true, docker: Some(true), git: Some(true), projects: true, keys: Some(false), agents: Some(true), packages: Some(true) };
        let s = steps(&f);
        assert_eq!(s.iter().map(|x| x.done).collect::<Vec<_>>(), [Some(true), Some(true), Some(true), Some(false), Some(true), Some(true)]);
        assert_eq!(steps(&Facts { engine: true, ..Facts::default() })[0].done, None, "engine up, Docker not checked yet");
        assert_eq!(s[2].go, Go::AddProject);
        assert_eq!(s[3].go, Go::Keys);
    }

    #[test]
    fn next_back_and_no_tour_in_tests() {
        assert_eq!(next(0, 6), Some(1));
        assert_eq!(next(5, 6), None, "the last step finishes");
        assert_eq!(back(0), 0);
        assert_eq!(back(3), 2);
        assert_eq!(current(), None, "tests never start the tour on their own");
    }
}
