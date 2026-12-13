//! The Insights page (package `git-insights`): contribution calendar, the numbers (streaks, busiest hour and day),
//! commits per profile / project / host, hours of the day, and a project's commit graph drawn in lanes, each commit
//! coloured by its git profile.

use super::theme::*;
use super::{App, ago, enc};
use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, pos2, vec2};
use serde_json::{Value, json};
use std::time::Duration;

fn arr(v: &Value, k: &str) -> Vec<Value> {
    v[k].as_array().cloned().unwrap_or_default()
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or("")
}

/// A filter picker: "All" or one of `items` (value, label). True when it changed.
fn picker(ui: &mut egui::Ui, id: &str, all: &str, items: &[(String, String)], cur: &mut String) -> bool {
    let before = cur.clone();
    let label = items.iter().find(|(v, _)| v == cur).map(|(_, l)| l.clone()).unwrap_or_else(|| all.to_string());
    egui::ComboBox::from_id_salt(id).selected_text(label).show_ui(ui, |ui| {
        ui.selectable_value(cur, String::new(), all);
        for (v, l) in items {
            ui.selectable_value(cur, v.clone(), l);
        }
    });
    *cur != before
}

pub fn page(app: &mut App, ui: &mut egui::Ui) {
    let t = tok();
    page_title(ui, "Insights", Some("Your commits across every project, branch and worktree, and on GitHub and GitLab."));
    let ranges = [12u32, 26, 52];
    let mut range = app.field("ins.range").parse::<usize>().unwrap_or(2).min(2);
    let (mut profile, mut host, mut project) = (app.field("ins.profile").clone(), app.field("ins.host").clone(), app.field("ins.project").clone());
    let mut q = format!("/api/insights?weeks={}", ranges[range]);
    for (k, v) in [("profile", &profile), ("host", &host), ("project", &project)] {
        if !v.is_empty() {
            q.push_str(&format!("&{k}={}", enc(v)));
        }
    }
    let key = format!("insights:{q}");
    let data = app.fetch(&key, &q, Duration::from_secs(120));
    let filters = data.as_ref().map(|d| d["filters"].clone()).unwrap_or(Value::Null);
    ui.horizontal_wrapped(|ui| {
        if segmented(ui, egui::Id::unique("ins-range"), &[("3 months", None), ("6 months", None), ("Year", None)], &mut range) {
            *app.field("ins.range") = range.to_string();
        }
        let profiles: Vec<(String, String)> = arr(&filters, "profiles").iter().filter_map(|x| x.as_str()).map(|x| (x.to_string(), x.to_string())).collect();
        if picker(ui, "ins-profile", "Every profile", &profiles, &mut profile) {
            *app.field("ins.profile") = profile.clone();
        }
        let hosts: Vec<(String, String)> = arr(&filters, "hosts").iter().filter_map(|x| x.as_str()).map(|x| (x.to_string(), x.to_string())).collect();
        if picker(ui, "ins-host", "Every host", &hosts, &mut host) {
            *app.field("ins.host") = host.clone();
        }
        let mut projects: Vec<(String, String)> = arr(&filters, "projects").iter().map(|p| (s(p, "id").to_string(), s(p, "name").to_string())).collect();
        projects.sort_by_key(|a| a.1.to_lowercase());
        if picker(ui, "ins-project", "Every project", &projects, &mut project) {
            *app.field("ins.project") = project.clone();
        }
        let busy = app.busy("ins-refresh");
        if btn(ui, Some(icon_restart), "Read again", Kind::Ghost, Size::Sm, !busy, busy).on_hover_text("Reads every repo (and GitHub / GitLab) now").clicked() {
            app.act("ins-refresh", "POST", "/api/insights/refresh".into(), json!({}), "Read again.", &[&key]);
        }
    });
    ui.add_space(8.0);
    let Some(data) = data else {
        skeleton_rows(ui, 4, 60.0);
        return;
    };
    if let Some(e) = data["error"].as_str() {
        note(ui, e, t.bad);
        return;
    }
    page_scroll(ui, |ui| {
        let mut m = Masonry::begin(ui, "insights");
        m.wide(ui, |ui| tiles(ui, &data));
        m.wide_card(ui, |ui| {
            section(ui, "Contributions", data["refreshedAt"].as_i64().filter(|x| *x > 0).map(|ms| format!("Read {}{}", ago(ms), if data["remoteExtra"].as_u64().unwrap_or(0) > 0 { format!(" · {} from GitHub / GitLab not on this computer", data["remoteExtra"]) } else { String::new() })).as_deref());
            calendar(ui, &data);
        });
        m.item(ui, |ui| bars(ui, "Profiles", &arr(&data, "byProfile"), 0));
        m.item(ui, |ui| bars(ui, "Projects", &arr(&data, "byProject"), 1));
        m.item(ui, |ui| bars(ui, "Hosts", &arr(&data, "byHost"), 2));
        m.card(ui, |ui| {
            section(ui, "Hours of the day", Some("In each author's own time."));
            hours(ui, &data);
        });
        let top = data["byProject"][0]["name"].as_str().map(String::from);
        m.wide(ui, |ui| graph_card(app, ui, &filters, top));
        m.end(ui);
        ui.add_space(24.0);
    });
}

fn tiles(ui: &mut egui::Ui, d: &Value) {
    let t = tok();
    let hour = d["busiestHour"].as_u64().map(|h| format!("{h:02}:00")).unwrap_or_else(|| "-".into());
    let longest = d["streak"]["longest"].as_u64().unwrap_or(0);
    let items = [
        ("Commits", d["total"].to_string()),
        ("Active days", d["activeDays"].to_string()),
        ("Streak", format!("{} days", d["streak"]["current"].as_u64().unwrap_or(0))),
        ("Longest streak", format!("{longest} days")),
        ("Busiest hour", hour),
        ("Busiest day", d["busiestWeekday"].as_str().unwrap_or("-").to_string()),
    ];
    ui.columns(items.len(), |c| {
        for (i, (label, value)) in items.iter().enumerate() {
            card_fit(&mut c[i], |ui| {
                ui.set_width(ui.available_width());
                ui.label(rt(*label, Type::Caption, t.text3));
                ui.label(rt(value.clone(), Type::Heading, t.text1));
            });
        }
    });
}

fn heat(n: u64, max: u64) -> Color32 {
    let t = tok();
    if n == 0 || max == 0 {
        return t.surface3;
    }
    let f = 0.25 + 0.75 * (n as f32 / max as f32).min(1.0);
    t.accent.gamma_multiply(f)
}

fn calendar(ui: &mut egui::Ui, d: &Value) {
    let t = tok();
    let days = arr(d, "calendar");
    if days.is_empty() {
        return;
    }
    let max = d["calendarMax"].as_u64().unwrap_or(0);
    let weeks = days.len().div_ceil(7);
    let gap = 3.0;
    let cell = ((ui.available_width() - 30.0) / weeks as f32 - gap).clamp(6.0, 14.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(30.0 + weeks as f32 * (cell + gap), 7.0 * (cell + gap) + 4.0), Sense::hover());
    let p = ui.painter_at(rect);
    for (row, name) in [(1, "Mon"), (3, "Wed"), (5, "Fri")] {
        p.text(pos2(rect.left(), rect.top() + row as f32 * (cell + gap) + cell / 2.0), egui::Align2::LEFT_CENTER, name, font(Type::Micro), t.text3);
    }
    let at = |i: usize| -> Rect {
        let (w, r) = (i / 7, i % 7);
        Rect::from_min_size(pos2(rect.left() + 30.0 + w as f32 * (cell + gap), rect.top() + r as f32 * (cell + gap)), vec2(cell, cell))
    };
    let mut hover: Option<usize> = None;
    for (i, day) in days.iter().enumerate() {
        let r = at(i);
        p.rect_filled(r, 2.0, heat(day["count"].as_u64().unwrap_or(0), max));
        if resp.hover_pos().is_some_and(|h| r.contains(h)) {
            hover = Some(i);
        }
    }
    if let Some(i) = hover {
        let day = &days[i];
        resp.on_hover_text(format!("{}: {} commit{}", s(day, "day"), day["count"], if day["count"] == 1 { "" } else { "s" }));
    }
}

fn bars(ui: &mut egui::Ui, title: &str, rows: &[Value], tint: usize) {
    let t = tok();
    card_fit(ui, |ui| {
        ui.set_width(ui.available_width());
        section(ui, title, None);
        if rows.is_empty() {
            ui.label(rt("Nothing yet.", Type::Caption, t.text3));
        }
        let max = rows.iter().filter_map(|r| r["count"].as_u64()).max().unwrap_or(1).max(1);
        for r in rows.iter().take(8) {
            let n = r["count"].as_u64().unwrap_or(0);
            ui.horizontal(|ui| {
                ui.label(rt(s(r, "name"), Type::Label, t.text1));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| ui.label(rt(n.to_string(), Type::Caption, t.text2)));
            });
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
            ui.painter().rect_filled(rect, 3.0, t.surface3);
            let w = rect.width() * n as f32 / max as f32;
            ui.painter().rect_filled(Rect::from_min_size(rect.min, vec2(w.max(3.0), rect.height())), 3.0, t.series[tint % t.series.len()]);
            ui.add_space(4.0);
        }
    });
}

fn hours(ui: &mut egui::Ui, d: &Value) {
    let t = tok();
    let h: Vec<u64> = d["byHour"].as_array().into_iter().flatten().map(|x| x.as_u64().unwrap_or(0)).collect();
    if h.len() != 24 {
        return;
    }
    let max = h.iter().copied().max().unwrap_or(1).max(1);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 90.0), Sense::hover());
    let p = ui.painter_at(rect);
    let w = rect.width() / 24.0;
    let mut hover = None;
    for (i, n) in h.iter().enumerate() {
        let bh = (rect.height() - 16.0) * *n as f32 / max as f32;
        let r = Rect::from_min_max(pos2(rect.left() + i as f32 * w + 2.0, rect.bottom() - 16.0 - bh), pos2(rect.left() + (i + 1) as f32 * w - 2.0, rect.bottom() - 16.0));
        p.rect_filled(r, 2.0, if d["busiestHour"] == i { t.accent } else { t.series[0] });
        if i % 3 == 0 {
            p.text(pos2(r.center().x, rect.bottom() - 6.0), egui::Align2::CENTER_CENTER, format!("{i:02}"), font(Type::Micro), t.text3);
        }
        if resp.hover_pos().is_some_and(|x| x.x >= rect.left() + i as f32 * w && x.x < rect.left() + (i + 1) as f32 * w) {
            hover = Some((i, *n));
        }
    }
    if let Some((i, n)) = hover {
        resp.on_hover_text(format!("{i:02}:00-{i:02}:59: {n} commits"));
    }
}

// the graph -----------------------------------------------------------------------------------------------------------

/// `top`: the name of the project with the most commits (shown first).
fn graph_card(app: &mut App, ui: &mut egui::Ui, filters: &Value, top: Option<String>) {
    let t = tok();
    let mut projects: Vec<(String, String)> = arr(filters, "projects").iter().map(|p| (s(p, "id").to_string(), s(p, "name").to_string())).collect();
    projects.sort_by_key(|a| a.1.to_lowercase());
    card_fit(ui, |ui| {
        ui.set_width(ui.available_width());
        let mut pick = app.field("ins.graph").clone();
        if pick.is_empty() {
            pick = app.field("ins.project").clone();
        }
        if pick.is_empty()
            && let Some((id, _)) = projects.iter().find(|(_, n)| Some(n) == top.as_ref()).or(projects.first())
        {
            pick = id.clone();
        }
        ui.horizontal(|ui| {
            ui.label(rt("Commit graph", Type::Heading, t.text1));
            let before = pick.clone();
            let label = projects.iter().find(|(v, _)| *v == pick).map(|(_, l)| l.clone()).unwrap_or_default();
            egui::ComboBox::from_id_salt("ins-graph").selected_text(label).show_ui(ui, |ui| {
                for (v, l) in &projects {
                    ui.selectable_value(&mut pick, v.clone(), l);
                }
            });
            if pick != before {
                *app.field("ins.graph") = pick.clone();
            }
        });
        if pick.is_empty() {
            ui.label(rt("No projects yet.", Type::Body, t.text2));
            return;
        }
        let Some(g) = app.fetch(&format!("ins-graph:{pick}"), &format!("/api/insights/graph?project={}&limit=200", enc(&pick)), Duration::from_secs(120)) else {
            skeleton_rows(ui, 4, 22.0);
            return;
        };
        if let Some(e) = g["error"].as_str() {
            note(ui, e, t.bad);
            return;
        }
        draw_graph(ui, &g);
    });
}

/// The colour of a profile (by its place in the list), grey for commits of no profile.
fn profile_color(profiles: &[String], p: Option<&str>) -> Color32 {
    let t = tok();
    match p.and_then(|p| profiles.iter().position(|x| x == p)) {
        Some(i) => t.series[i % t.series.len()],
        None => t.text3,
    }
}

fn draw_graph(ui: &mut egui::Ui, g: &Value) {
    let t = tok();
    let commits = arr(g, "commits");
    let lanes = arr(g, "lanes");
    if commits.is_empty() {
        ui.label(rt("No commits yet.", Type::Body, t.text2));
        return;
    }
    let profiles: Vec<String> = arr(g, "profiles").iter().filter_map(|x| x.as_str().map(String::from)).collect();
    // Legend.
    ui.horizontal_wrapped(|ui| {
        for p in profiles.iter().map(|p| Some(p.as_str())).chain([None]) {
            let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
            ui.painter().circle_filled(r.center(), 4.0, profile_color(&profiles, p));
            ui.label(rt(p.unwrap_or("other"), Type::Caption, t.text2));
            ui.add_space(6.0);
        }
    });
    ui.add_space(4.0);
    let row_h = 24.0;
    let lane_w = 14.0;
    let width = g["width"].as_u64().unwrap_or(1).min(12) as f32;
    let left = 8.0 + width * lane_w + 8.0;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), row_h * commits.len() as f32), Sense::hover());
    let p = ui.painter_at(rect);
    let x = |i: u64| rect.left() + 8.0 + (i as f32).min(11.0) * lane_w + lane_w / 2.0;
    let lane_color = |i: u64| t.series[i as usize % t.series.len()].gamma_multiply(0.7);
    for (r, (c, l)) in commits.iter().zip(lanes.iter()).enumerate() {
        let top = rect.top() + r as f32 * row_h;
        let mid = top + row_h / 2.0;
        let bottom = top + row_h;
        let col = l["col"].as_u64().unwrap_or(0);
        let ids = |k: &str| l[k].as_array().cloned().unwrap_or_default().into_iter().filter_map(|v| v.as_u64()).collect::<Vec<_>>();
        for i in ids("pass") {
            p.line_segment([pos2(x(i), top), pos2(x(i), bottom)], Stroke::new(2.0, lane_color(i)));
        }
        for i in ids("into") {
            p.line_segment([pos2(x(i), top), pos2(x(col), mid)], Stroke::new(2.0, lane_color(i)));
        }
        for i in ids("out") {
            p.line_segment([pos2(x(col), mid), pos2(x(i), bottom)], Stroke::new(2.0, lane_color(i)));
        }
        let center: Pos2 = pos2(x(col), mid);
        p.circle_filled(center, 5.0, profile_color(&profiles, c["profile"].as_str()));
        if c["parents"].as_u64().unwrap_or(1) > 1 {
            p.circle_stroke(center, 5.0, Stroke::new(1.5, t.surface1));
        }
        // Text: branch names, subject, author and when.
        let mut tx = rect.left() + left;
        for name in c["refs"].as_array().into_iter().flatten().filter_map(|x| x.as_str()).take(3) {
            let r = badge_at(&p, pos2(tx, mid - 9.0), name, if name.contains('/') { Tone::Neutral } else { Tone::Accent });
            tx = r.right() + 6.0;
        }
        let meta = format!("{} · {} · {}", s(c, "sha").chars().take(7).collect::<String>(), s(c, "author"), c["at"].as_i64().filter(|x| *x > 0).map(ago).unwrap_or_default());
        let g_meta = p.layout_no_wrap(meta, font(Type::Caption), t.text3);
        let meta_w = g_meta.size().x;
        let room = (rect.right() - tx - meta_w - 16.0).max(40.0);
        let subj = crate::ui::text::clipped(&p, s(c, "subject"), font(Type::Label), t.text1, room);
        p.galley(pos2(tx, mid - subj.size().y / 2.0), subj, t.text1);
        p.galley(pos2(rect.right() - meta_w - 4.0, mid - g_meta.size().y / 2.0), g_meta, t.text3);
    }
}

/// Canned answers for the window's screenshots (`ui::shot`).
#[cfg(test)]
pub fn shot_data(d: &mut std::collections::HashMap<String, Value>) {
    use crate::packages::git_insights::stats;
    let today = 20_800i64;
    let start = today - stats::weekday(today) as i64 - 51 * 7;
    let cal: Vec<Value> = (start..=today).map(|x| json!({"day": stats::date(x), "count": (x * 7919).rem_euclid(11) as u64 % 6})).collect();
    d.insert(
        "insights:/api/insights?weeks=52".into(),
        json!({"total": 1284, "remoteExtra": 97, "activeDays": 211, "calendar": cal, "calendarMax": 5, "refreshedAt": 0,
            "streak": {"current": 6, "longest": 23}, "busiestHour": 15, "busiestWeekday": "Tuesday",
            "byProfile": [{"name": "work", "count": 801}, {"name": "personal", "count": 402}, {"name": "other", "count": 81}],
            "byProject": [{"name": "netify", "count": 640}, {"name": "billing", "count": 380}, {"name": "dotfiles", "count": 264}],
            "byHost": [{"name": "github.com", "count": 1010}, {"name": "gitlab.com", "count": 274}],
            "byHour": [2, 1, 0, 0, 0, 0, 3, 12, 40, 88, 120, 131, 90, 110, 140, 162, 150, 120, 70, 45, 30, 22, 10, 6],
            "filters": {"profiles": ["personal", "work"], "hosts": ["github.com", "gitlab.com"], "projects": [{"id": "netify", "name": "netify"}, {"id": "billing", "name": "billing"}]}}),
    );
    let c = |sha: &str, subj: &str, prof: Option<&str>, refs: &[&str], parents: u64| json!({"sha": sha, "subject": subj, "author": "Ada", "at": 0, "profile": prof, "refs": refs, "parents": parents});
    d.insert(
        "ins-graph:netify".into(),
        json!({"width": 2, "profiles": ["personal", "work"], "commits": [
            c("aa11", "Merge feature/login", Some("work"), &["main", "origin/main"], 2),
            c("bb22", "Login with magic links", Some("work"), &["feature/login"], 1),
            c("cc33", "Fix typo in README", Some("personal"), &[], 1),
            c("dd44", "Release 1.4", None, &["v1.4"], 1)],
          "lanes": [{"col": 0, "pass": [], "into": [], "out": [0, 1]}, {"col": 1, "pass": [0], "into": [1], "out": [1]}, {"col": 0, "pass": [1], "into": [0], "out": [0]}, {"col": 0, "pass": [], "into": [0, 1], "out": []}]}),
    );
}
