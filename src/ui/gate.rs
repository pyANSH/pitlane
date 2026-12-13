//! The screen instead of the pages while the window can't use the engine: it is starting, it didn't start, the person
//! stopped it, it doesn't trust this window, or where it runs changed. One title, why, and what to press.

use super::theme::*;
use super::{App, place_label};
use crate::client::Trust;
use crate::runtime::Location;
use eframe::egui::{self, vec2};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Do {
    Start,
    Check,
    TakeBack,
    KeyAgain,
    NewKey,
    Place(bool),
}

struct Gate {
    title: String,
    text: Vec<String>,
    /// (label, what it does, the loud one)
    actions: Vec<(String, Do, bool)>,
    spinner: bool,
}

fn gate(app: &App) -> Option<Gate> {
    let (online, starting, hold, error, trust, loaded) = {
        let g = app.sh.lock().unwrap();
        (g.online, g.starting, g.hold, g.start_error.clone(), g.trust.clone(), g.st.version > 0)
    };
    let place = place_label(&super::engine_wsl());
    let one = |title: &str, text: Vec<String>, actions: Vec<(&str, Do, bool)>| Some(Gate { title: title.into(), text, actions: actions.into_iter().map(|(l, d, p)| (l.to_string(), d, p)).collect(), spinner: false });
    // Tests (screenshots) never read this computer's files.
    match if cfg!(test) { Location::Same } else { crate::runtime::location() } {
        Location::Same => {}
        Location::Changed { pinned, named } => {
            let (from, to) = (place_label(&pinned), place_label(&named));
            return Some(Gate {
                title: "Forge's engine was moved".into(),
                text: vec![format!("It was set to run on {to}. This window agreed to {from}."), format!("If you didn't change this, keep {from}.")],
                actions: vec![(format!("Keep {from}"), Do::Place(false), false), (format!("Use {to}"), Do::Place(true), true)],
                spinner: false,
            });
        }
        Location::Unconfirmed { named } => {
            let to = place_label(&named);
            return Some(Gate {
                title: "Where does Forge's engine run?".into(),
                text: vec![format!("Forge can't confirm where this window last agreed to run its engine. The setting says {to}.")],
                actions: vec![(format!("Use {to}"), Do::Place(true), true)],
                spinner: false,
            });
        }
    }
    if hold {
        return one("Forge's engine is stopped", vec!["Your apps and databases are stopped too.".into()], vec![("Start the engine", Do::Start, true)]);
    }
    match &trust {
        Trust::Unknown | Trust::Ok => {}
        Trust::OtherWindow => {
            return one(
                "Another window has the controls",
                vec!["The engine trusts a different Forge window. If you didn't do this, another program took the controls.".into(), "Taking them back restarts the engine. Running apps stop.".into()],
                vec![("Check again", Do::Check, false), ("Take back the controls", Do::TakeBack, true)],
            );
        }
        Trust::Unpinned { busy } => {
            let apps = match busy {
                Some(0) => "Nothing is running, so nothing stops.".to_string(),
                Some(1) => "The 1 running app stops.".to_string(),
                Some(n) => format!("The {n} running apps stop."),
                None => "Any running apps stop.".to_string(),
            };
            return one("Connect this window", vec!["Another program started the engine, so it doesn't trust this window yet. Restart it from here to connect.".into(), apps], vec![("Check again", Do::Check, false), ("Restart the engine", Do::TakeBack, true)]);
        }
        Trust::Impostor { port } => {
            return one("Something else is answering as Forge", vec![trust.sentence().unwrap_or_default(), format!("Close the program using port {port}, then check again.")], vec![("Check again", Do::Check, true)]);
        }
        Trust::NoProof(_) if !online => {}
        Trust::NoProof(_) => return one("Forge can't check its engine", vec![trust.sentence().unwrap_or_default()], vec![("Check again", Do::Check, true)]),
        Trust::NoKey(_) => {
            return one(
                "This window's key can't be read",
                vec![trust.sentence().unwrap_or_default(), "A new key works too: you then take back the controls once.".into()],
                vec![("Make a new key", Do::NewKey, false), ("Try again", Do::KeyAgain, true)],
            );
        }
        Trust::Unplaced => return one("Where does Forge's engine run?", vec![trust.sentence().unwrap_or_default()], vec![("Check again", Do::Check, true)]),
    }
    if online {
        return None;
    }
    if let Some(e) = error.filter(|_| !starting) {
        return one("Forge's engine didn't start", vec![e], vec![("Try again", Do::Start, true)]);
    }
    // A short gap while pages are already on screen (the engine restarts) doesn't blank them.
    if loaded && !starting {
        return None;
    }
    Some(Gate { title: "Starting Forge".into(), text: vec![format!("Getting the engine ready on {place}.")], actions: vec![], spinner: true })
}

pub fn blocking(app: &App) -> bool {
    gate(app).is_some()
}

fn run(app: &mut App, ctx: &egui::Context, what: Do) {
    let (c, sh, ctx, port) = (app.c.clone(), app.sh.clone(), ctx.clone(), app.port);
    if !sh.lock().unwrap().busy.insert("gate".into()) {
        return;
    }
    std::thread::spawn(move || {
        let r: Result<(), String> = match what {
            Do::Start => {
                let mut g = sh.lock().unwrap();
                g.hold = false;
                g.start_error = None;
                g.starting = true;
                drop(g);
                let r = c.ensure(port);
                sh.lock().unwrap().starting = false;
                r
            }
            Do::Check => {
                c.check_trust();
                Ok(())
            }
            Do::TakeBack => c.take_back(),
            Do::KeyAgain => c.key_again(false),
            Do::NewKey => c.key_again(true),
            Do::Place(use_named) => crate::runtime::answer_location(use_named).map(|_| {
                c.check_trust();
            }),
        };
        let trust = c.trust();
        let mut g = sh.lock().unwrap();
        g.busy.remove("gate");
        g.trust = trust;
        if let Err(e) = r {
            if what == Do::Start {
                g.start_error = Some(e);
            } else {
                g.toasts.push((e, false, Instant::now()));
            }
        }
        drop(g);
        ctx.request_repaint();
    });
}

pub fn screen(app: &mut App, ui: &mut egui::Ui) {
    let Some(g) = gate(app) else { return };
    let t = tok();
    let ctx = ui.ctx().clone();
    let busy = app.busy("gate");
    let time = ui.input(|i| i.time) as f32;
    backdrop(ui.painter(), ui.max_rect());
    let w = (ui.available_width() - 48.0).clamp(240.0, 460.0);
    ui.add_space((ui.available_height() * 0.26).max(24.0));
    ui.vertical_centered(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(56.0, 56.0), egui::Sense::hover());
        logo(ui.painter(), r.center(), 22.0);
        ui.add_space(18.0);
        for (i, (text, ty, color)) in std::iter::once((g.title.as_str(), Type::Title, t.text1)).chain(g.text.iter().map(|s| (s.as_str(), Type::Body, t.text2))).enumerate() {
            let mut j = job(text, ty, color);
            j.wrap.max_width = w;
            j.halign = egui::Align::Center;
            let galley = ui.painter().layout_job(j);
            let (r, _) = ui.allocate_exact_size(vec2(w, galley.size().y), egui::Sense::hover());
            ui.painter().galley(egui::pos2(r.center().x, r.top()), galley, color);
            ui.add_space(if i == 0 { 8.0 } else { 4.0 });
        }
        ui.add_space(18.0);
        if g.spinner || busy {
            let (r, _) = ui.allocate_exact_size(vec2(24.0, 24.0), egui::Sense::hover());
            spin_at(ui.painter(), r.center(), 9.0, time, t.accent);
            motion::keep_loop();
        } else if !g.actions.is_empty() {
            // The buttons as one centred group.
            let total: f32 = g.actions.iter().map(|(l, ..)| button_width(ui, l, false, Size::Lg)).sum::<f32>() + 8.0 * (g.actions.len() as f32 - 1.0);
            ui.allocate_ui_with_layout(vec2(total, 40.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                for (label, what, loud) in &g.actions {
                    if button(ui, label, if *loud { Kind::Primary } else { Kind::Secondary }, Size::Lg).clicked() {
                        run(app, &ctx, *what);
                    }
                }
            });
        }
    });
}
