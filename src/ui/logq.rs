//! The query bar every log view shares (a project's logs, a group's combined logs, a pipeline run): text or a regex
//! (the `.*` toggle or `/pattern/`), level, time range, only-matching or highlight, and live lines or the engine's
//! history. The live lines are filtered here (what the window already holds); History asks the engine
//! (`/api/logs?q=&regex=&level=&since=`), which searches the files of the last 14 days.

use super::theme::*;
use super::{App, LogLine, enc};
use crate::logs::Matcher;
use eframe::egui::{self, Id, text::LayoutJob};
use std::hash::{Hash, Hasher};

/// Time ranges: label and how far back (ms); None: everything, `TODAY`: since this computer's midnight.
pub const RANGES: [(&str, Option<u64>); 5] = [("All", None), ("5m", Some(5 * 60_000)), ("15m", Some(15 * 60_000)), ("1h", Some(3_600_000)), ("Today", Some(TODAY))];
const TODAY: u64 = u64::MAX;
/// What History asks the engine for at most.
const HISTORY_LIMIT: usize = 2000;

/// What a log view's bar is set to (kept in `App::fields` under its key, so it stays while the person looks elsewhere).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Query {
    pub text: String,
    pub regex: bool,
    /// 0 every level, 1 warnings and errors, 2 errors.
    pub level: usize,
    /// Index into `RANGES`.
    pub range: usize,
    /// Highlight matches and keep every line (false: only matching lines).
    pub highlight: bool,
    /// The engine's history instead of the live lines.
    pub history: bool,
}

impl Query {
    pub fn load(app: &mut App, key: &str) -> Query {
        let mut f = |k: &str| app.field(&format!("{key}.{k}")).clone();
        Query {
            text: f("q"),
            regex: f("re") == "1",
            level: f("lv").parse().unwrap_or(0).min(2),
            range: f("tr").parse().unwrap_or(0).min(RANGES.len() - 1),
            highlight: f("hl") == "1",
            history: f("src") == "1",
        }
    }

    pub fn store(&self, app: &mut App, key: &str) {
        let b = |v: bool| if v { "1".to_string() } else { String::new() };
        for (k, v) in [("q", self.text.clone()), ("re", b(self.regex)), ("lv", self.level.to_string()), ("tr", self.range.to_string()), ("hl", b(self.highlight)), ("src", b(self.history))] {
            *app.field(&format!("{key}.{k}")) = v;
        }
    }

    /// The text as a matcher (`Matcher::Any` when empty), or why the pattern is not valid.
    pub fn matcher(&self) -> Result<Matcher, String> {
        Matcher::new(&self.text, self.regex)
    }

    /// The oldest time shown (ms), None: no limit.
    pub fn since(&self, now: u64) -> Option<u64> {
        match RANGES[self.range].1? {
            TODAY => Some(local_midnight(now)),
            back => Some(now.saturating_sub(back)),
        }
    }

    pub fn is_plain(&self) -> bool {
        self.text.trim().is_empty() && self.level == 0 && self.range == 0
    }
}

/// The start of today in the zone times are shown in (this computer's, or the engine's: `clock`).
pub fn local_midnight(now: u64) -> u64 {
    super::clock::today_start(now)
}

/// Levels a filter shows: 0 everything, 1 warnings and errors, 2 errors only.
pub fn level_rank(level: &str) -> usize {
    match level {
        "error" | "fatal" => 2,
        "warn" | "warning" => 1,
        _ => 0,
    }
}

/// A line passes the level and the time range (its text is the matcher's business).
pub fn keeps(l: &LogLine, min_level: usize, since: Option<u64>) -> bool {
    level_rank(&l.level) >= min_level && since.is_none_or(|s| l.ts == 0 || l.ts >= s)
}

/// The indexes of the lines the query shows: level, time and (in only-matching mode) the text. A bad pattern filters
/// nothing by text (the bar says why).
pub fn filter(lines: &[LogLine], q: &Query, m: Option<&Matcher>, since: Option<u64>, extra: impl Fn(&LogLine) -> bool) -> Vec<usize> {
    let text = m.filter(|m| !m.is_any() && !q.highlight);
    lines.iter().enumerate().filter(|(_, l)| keeps(l, q.level, since) && extra(l) && text.is_none_or(|m| m.is_match(&l.text))).map(|(i, _)| i).collect()
}

/// `filter`, kept between frames while nothing changed (the lines, the query, the minute for a time range): a log view
/// repaints often and holds thousands of lines.
pub fn filter_cached(ui: &egui::Ui, key: &str, lines: &[LogLine], q: &Query, m: Option<&Matcher>, scope: &str, extra: impl Fn(&LogLine) -> bool) -> Vec<usize> {
    let now = crate::logs::now_ms();
    let since = q.since(now);
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (lines.len(), lines.first().map(|l| (&l.text, l.ts)), lines.last().map(|l| (&l.text, l.ts)), format!("{q:?}"), scope, since.map(|s| s / 1000)).hash(&mut h);
    let sig = h.finish();
    let id = Id::unique(("logq-cache", key));
    if let Some((s, v)) = ui.ctx().data(|d| d.get_temp::<(u64, std::sync::Arc<Vec<usize>>)>(id))
        && s == sig
    {
        return v.as_ref().clone();
    }
    let v = filter(lines, q, m, since, extra);
    ui.ctx().data_mut(|d| d.insert_temp(id, (sig, std::sync::Arc::new(v.clone()))));
    v
}

/// The engine path History asks: `scope` is `project=..` or `projects=..` (and `&service=..`).
pub fn history_path(scope: &str, q: &Query, now: u64) -> String {
    let mut p = format!("/api/logs?{scope}&limit={HISTORY_LIMIT}");
    if !q.text.trim().is_empty() {
        p.push_str(&format!("&q={}", enc(q.text.trim())));
        if q.regex {
            p.push_str("&regex=1");
        }
    }
    match q.level {
        2 => p.push_str("&level=error"),
        1 => p.push_str("&level=warn"),
        _ => {}
    }
    // The engine keeps 14 days: "All" is all of them.
    let since = q.since(now).unwrap_or(now.saturating_sub(14 * 86_400_000));
    p.push_str(&format!("&since={since}"));
    p
}

/// The engine's history for this view: asked again when the query settles (typing pauses for 400 ms), not on every
/// key. None while the first answer is on its way; an error answer comes back as `Err`.
pub fn history(app: &mut App, ui: &egui::Ui, key: &str, scope: &str, q: &Query) -> Option<Result<Vec<LogLine>, String>> {
    let now = crate::logs::now_ms();
    // The range moves with the clock: a new path at most once a minute.
    let path = history_path(scope, q, now - now % 60_000);
    let id = Id::unique(("logq-hist", key));
    let (mut shown, mut typed, mut at): (String, String, f64) = ui.ctx().data(|d| d.get_temp(id)).unwrap_or_default();
    let time = ui.input(|i| i.time);
    if path != typed {
        typed = path.clone();
        at = time;
    }
    if shown.is_empty() || (typed != shown && time - at >= 0.4) {
        if !shown.is_empty() {
            app.sh.lock().unwrap().data.remove(&format!("logq:{shown}"));
        }
        shown = typed.clone();
    } else if typed != shown {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(120));
    }
    ui.ctx().data_mut(|d| d.insert_temp(id, (shown.clone(), typed, at)));
    let v = app.fetch(&format!("logq:{shown}"), &shown, std::time::Duration::from_secs(3600))?;
    Some(match v["error"].as_str() {
        Some(e) => Err(e.to_string()),
        None => Ok(parse_lines(&v)),
    })
}

/// Lines of an engine answer (`[{ts, project, service, level, text}]`).
pub fn parse_lines(v: &serde_json::Value) -> Vec<LogLine> {
    let a = v.as_array().or_else(|| v["lines"].as_array());
    a.map(|a| a.iter().map(LogLine::from_json).collect()).unwrap_or_default()
}

/// The bar: query (with `.*`), Only matching / Highlight, Live / History on the first row; level and time range on
/// the second (`full`; a pipeline run's log has neither). Returns the query and its matcher (an error in plain words
/// is shown under the bar).
pub fn bar(app: &mut App, ui: &mut egui::Ui, key: &str, full: bool) -> (Query, Result<Matcher, String>) {
    let t = tok();
    let mut q = Query::load(app, key);
    let before = q.clone();
    tall_row(ui, |ui| {
        let mut focus = app.focus_search;
        let w = (ui.available_width() * 0.42).clamp(180.0, 420.0);
        let hint = if q.regex { "Regex, e.g. timeout|5\\d\\d" } else { "Search the logs  (/regex/ too)" };
        search_input(ui, &mut q.text, hint, w, &mut focus);
        app.focus_search = focus;
        app.filter_drawn = true;
        ui.add_space(4.0);
        toggle(ui, &mut q.regex, ".*").on_hover_text("Regular expression (case-insensitive). /pattern/ is one too.");
        ui.add_space(8.0);
        let mut mode = usize::from(q.highlight);
        if segmented(ui, Id::unique(("logq-mode", key)), &[("Only matching", None), ("Highlight", None)], &mut mode) {
            q.highlight = mode == 1;
        }
        if full {
            ui.add_space(8.0);
            let mut src = usize::from(q.history);
            if segmented(ui, Id::unique(("logq-src", key)), &[("Live", None), ("History", None)], &mut src) {
                q.history = src == 1;
            }
        }
    });
    if full {
        ui.add_space(6.0);
        second_row(ui, key, &mut q);
    }
    if q != before {
        q.store(app, key);
    }
    let m = q.matcher();
    if let Err(e) = &m {
        ui.add_space(4.0);
        ui.label(rt(e, Type::Caption, t.bad));
    }
    (q, m)
}

fn second_row(ui: &mut egui::Ui, key: &str, q: &mut Query) {
    tall_row(ui, |ui| {
        let _ = segmented(ui, Id::unique(("logq-level", key)), &[("All levels", None), ("Warnings", None), ("Errors", None)], &mut q.level);
        ui.add_space(8.0);
        let items: Vec<(&str, Option<usize>)> = RANGES.iter().map(|(l, _)| (*l, None)).collect();
        let _ = segmented(ui, Id::unique(("logq-range", key)), &items, &mut q.range);
        if !q.is_plain() {
            ui.add_space(6.0);
            if ghost(ui, "Clear").clicked() {
                *q = Query { history: q.history, highlight: q.highlight, ..Default::default() };
            }
        }
        // Which clock the times (and "Today") are in.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(rt(super::clock::caption(), Type::Caption, tok().text3)).on_hover_text("Settings > General > Times: this computer's zone or the engine's");
        });
    });
}

/// One log line as a layout: matches on a soft accent ground. `text` is what is shown (colour codes gone).
pub fn line_job(text: &str, color: egui::Color32, font: &egui::FontId, m: Option<&Matcher>) -> LayoutJob {
    let t = tok();
    let mut job = LayoutJob::default();
    let plain = egui::TextFormat { font_id: font.clone(), color, ..Default::default() };
    let spans = m.map(|m| m.spans(text)).unwrap_or_default();
    let mut at = 0;
    for r in spans {
        if r.start < at || r.end > text.len() {
            continue;
        }
        job.append(&text[at..r.start], 0.0, plain.clone());
        job.append(&text[r.clone()], 0.0, egui::TextFormat { font_id: font.clone(), color: t.text1, background: t.accent_soft, ..Default::default() });
        at = r.end;
    }
    job.append(&text[at..], 0.0, plain);
    job
}

/// What the view says when no line is shown though the window holds some.
pub fn none_match(q: &Query) -> &'static str {
    if q.history { "Nothing in the last 14 days matches." } else { "No line matches. History searches the last 14 days." }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(ts: u64, level: &str, text: &str) -> LogLine {
        LogLine { ts, project: "p".into(), service: "web".into(), level: level.into(), text: text.into() }
    }

    #[test]
    fn the_bar_filters_by_text_regex_level_and_time() {
        let now = 10_000_000_000u64;
        let lines = vec![line(now - 3_600_000 * 2, "info", "GET /users 200 12ms"), line(now - 600_000, "warn", "slow query 900ms"), line(now - 1000, "error", "Error: job 42 failed"), line(now, "info", "ready")];
        let run = |q: &Query| {
            let m = q.matcher().ok();
            filter(&lines, q, m.as_ref(), q.since(now), |_| true)
        };
        assert_eq!(run(&Query::default()), [0, 1, 2, 3]);
        assert_eq!(run(&Query { text: "MS".into(), ..Default::default() }), [0, 1]);
        assert_eq!(run(&Query { text: r"job \d+".into(), regex: true, ..Default::default() }), [2]);
        assert_eq!(run(&Query { text: "/^(get|ready)/".into(), ..Default::default() }), [0, 3]);
        // Highlight keeps every line; the level and time still apply.
        assert_eq!(run(&Query { text: "ms".into(), highlight: true, ..Default::default() }), [0, 1, 2, 3]);
        assert_eq!(run(&Query { level: 1, ..Default::default() }), [1, 2]);
        assert_eq!(run(&Query { level: 2, ..Default::default() }), [2]);
        assert_eq!(run(&Query { range: 2, ..Default::default() }), [1, 2, 3], "15 minutes");
        assert_eq!(run(&Query { range: 1, ..Default::default() }), [2, 3], "5 minutes");
        // A bad pattern says why and hides nothing.
        let bad = Query { text: "(oops".into(), regex: true, ..Default::default() };
        assert!(bad.matcher().unwrap_err().starts_with("Not a valid pattern"));
        assert_eq!(run(&bad), [0, 1, 2, 3]);
        // The extra filter (a project, an app).
        let q = Query::default();
        assert_eq!(filter(&lines, &q, None, None, |l| l.level == "info"), [0, 3]);
    }

    #[test]
    fn today_starts_at_local_midnight_and_history_asks_the_engine() {
        let now = crate::logs::now_ms();
        let m = local_midnight(now);
        assert!(m <= now && now - m < 86_400_000);
        let q = Query { text: "a b".into(), regex: true, level: 1, range: 3, ..Default::default() };
        let p = history_path("project=shop", &q, now);
        assert!(p.starts_with("/api/logs?project=shop&limit=2000&q=a%20b&regex=1&level=warn&since="), "{p}");
        assert_eq!(p.rsplit('=').next().unwrap().parse::<u64>().unwrap(), now - 3_600_000);
        let all = history_path("projects=a,b", &Query::default(), now);
        assert!(!all.contains("q=") && all.contains("&since="), "{all}");
    }

    #[test]
    fn matches_are_highlighted_in_the_line() {
        let m = Matcher::new("err", false).unwrap();
        let j = line_job("an ERRor and err", egui::Color32::WHITE, &egui::FontId::monospace(12.0), Some(&m));
        let parts: Vec<&str> = j.sections.iter().map(|s| &j.text[s.byte_range.start.0..s.byte_range.end.0]).collect();
        assert_eq!(parts, ["an ", "ERR", "or and ", "err", ""]);
        assert_eq!(j.sections[1].format.background, tok().accent_soft);
    }
}
