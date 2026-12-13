//! Built-in log store: replaces Vector + VictoriaLogs. Each service's stdout/stderr goes to a ring buffer in memory
//! (the live view) and an append-only file per service per day (search and history). Files older than
//! `RETAIN_DAYS` are deleted. Lines carry a level guessed from their text so the UI can filter warnings and errors.

use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Lines one service keeps in memory (the live view). Older lines are in the day's file (`search`).
const RING_LINES: usize = 1000;
/// And bytes of text: a service that prints long lines keeps fewer of them.
const RING_BYTES: usize = 256 * 1024;
/// One line is cut here (on a character boundary), in memory and on disk.
pub const LINE_MAX: usize = 4096;
/// A ring nothing was printed to for this long, of a service that isn't running, leaves memory (`sweep`). Its lines
/// are still read from the day's file.
const DROP_AFTER_MS: u64 = 30 * 60_000;
/// How much of a day's file `tail` reads for a service whose ring was dropped.
const DISK_TAIL_BYTES: u64 = RING_BYTES as u64;
const RETAIN_DAYS: u64 = 14;

#[derive(Clone, Serialize, Debug)]
pub struct Line {
    /// Grows with every line this engine stores (the logs route's `after` cursor). 0: read from disk.
    pub seq: u64,
    pub ts: u64, // ms since epoch
    pub project: String,
    pub service: String,
    pub level: Level,
    pub text: String,
}

#[derive(Clone, Copy, Serialize, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Warn,
    Error,
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn guess_level(text: &str, stderr: bool) -> Level {
    let t = text.as_bytes();
    let has = |needle: &str| {
        let n = needle.as_bytes();
        t.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
    };
    // nginx before 1.19.5 opens its built-in error log before it reads the config that sends errors to stderr: as a
    // user that fails with this alert and nginx runs on fine (a Forge gateway, Phase 4). Not a red line.
    if has("nginx: [alert] could not open error log file") && has("permission denied") {
        return Level::Info;
    }
    if has("error") || has("[emerg]") || has("[crit]") || has("exception") || has("panic") || has("fatal") || has("traceback") || has("err!") {
        Level::Error
    } else if has("warn") || has("deprecat") {
        Level::Warn
    } else {
        let _ = stderr; // many tools log normal output on stderr; stderr alone is not a warning
        Level::Info
    }
}

/// The longest query a log search takes (text or pattern).
pub const QUERY_MAX: usize = 512;
/// What a compiled pattern may take in memory (the regex crate's own caps; it matches in linear time, so a pattern
/// can't make a search slow, only big, and this stops it there).
const REGEX_SIZE: usize = 1 << 20;
const REGEX_NEST: u32 = 64;

/// What a log search looks for: any line, a piece of text (case-insensitive), or a regular expression (also
/// case-insensitive). `/pattern/` is a regex whatever the toggle says.
#[derive(Clone, Debug)]
pub enum Matcher {
    Any,
    Text(String),
    Regex(regex::Regex),
}

impl Matcher {
    /// `q` as text, or as a regex when `regex` is set or it is written `/pattern/`. An empty query matches every line.
    /// A pattern that doesn't compile (or is too big) is an error in plain words.
    pub fn new(q: &str, regex: bool) -> Result<Matcher, String> {
        let q = q.trim();
        if q.len() > QUERY_MAX {
            return Err(format!("The search is too long (at most {QUERY_MAX} characters)."));
        }
        let (pat, re) = match q.strip_prefix('/').and_then(|r| r.strip_suffix('/')) {
            Some(inner) if q.len() >= 2 => (inner, true),
            _ => (q, regex),
        };
        if pat.is_empty() {
            return Ok(Matcher::Any);
        }
        if !re {
            return Ok(Matcher::Text(pat.to_lowercase()));
        }
        regex::RegexBuilder::new(pat)
            .case_insensitive(true)
            .size_limit(REGEX_SIZE)
            .dfa_size_limit(REGEX_SIZE)
            .nest_limit(REGEX_NEST)
            .build()
            .map(Matcher::Regex)
            .map_err(|e| match e {
                regex::Error::CompiledTooBig(_) => "The pattern is too big.".to_string(),
                e => format!("Not a valid pattern: {}", e.to_string().lines().last().unwrap_or("").trim().trim_start_matches("error: ")),
            })
    }

    pub fn is_any(&self) -> bool {
        matches!(self, Matcher::Any)
    }

    pub fn is_match(&self, text: &str) -> bool {
        match self {
            Matcher::Any => true,
            Matcher::Text(t) => text.to_lowercase().contains(t.as_str()),
            Matcher::Regex(r) => r.is_match(text),
        }
    }

    #[cfg_attr(not(feature = "ui"), allow(dead_code))]
    /// Where it matches in `text` (byte ranges, in order, not overlapping): what the window highlights.
    pub fn spans(&self, text: &str) -> Vec<std::ops::Range<usize>> {
        match self {
            Matcher::Any => vec![],
            Matcher::Regex(r) => r.find_iter(text).filter(|m| !m.is_empty()).map(|m| m.range()).take(256).collect(),
            Matcher::Text(t) => {
                // Lowercasing can change a character's length (rare): find on the lowercase text only when it
                // doesn't, else no highlight (the line still matched).
                let low = text.to_lowercase();
                if low.len() != text.len() || t.is_empty() {
                    return vec![];
                }
                let mut out = vec![];
                let mut from = 0;
                while let Some(i) = low[from..].find(t.as_str()) {
                    let a = from + i;
                    out.push(a..a + t.len());
                    from = a + t.len();
                    if out.len() >= 256 {
                        break;
                    }
                }
                out.retain(|r| text.is_char_boundary(r.start) && text.is_char_boundary(r.end));
                out
            }
        }
    }
}

/// A log search: what to look for, the lowest level, and a time window (ms since epoch, both ends included).
#[derive(Clone, Debug)]
pub struct Filter {
    pub matcher: Matcher,
    pub min: Level,
    pub since: u64,
    pub until: u64,
}

impl Filter {
    #[cfg(test)]
    pub fn new(matcher: Matcher, min: Level, since: u64) -> Filter {
        Filter { matcher, min, since, until: u64::MAX }
    }

    /// Level and time only (the text is matched on what the caller may see: `search_as`).
    pub fn keeps(&self, ts: u64, level: Level) -> bool {
        level >= self.min && ts >= self.since && ts <= self.until
    }

    #[cfg(test)]
    pub fn keeps_line(&self, l: &Line) -> bool {
        self.keeps(l.ts, l.level) && self.matcher.is_match(&l.text)
    }
}

pub fn parse_level(s: Option<&str>) -> Level {
    match s.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("error" | "errors") => Level::Error,
        Some("warn" | "warning" | "warnings") => Level::Warn,
        _ => Level::Info,
    }
}

#[derive(Clone)]
pub struct Logs(Arc<Mutex<Inner>>);

struct Inner {
    dir: PathBuf,
    ring: HashMap<(String, String), Ring>,
    files: HashMap<(String, String), (u64, File)>,
    /// The last line's `seq`. Starts at the clock (ms x 1000), so a cursor from an earlier engine is always older.
    seq: u64,
    /// Where `seq` started: a cursor below it is from an earlier engine.
    base: u64,
    /// No line gets a time before this (`mark`).
    floor: u64,
    /// Rings `sweep` dropped: `tail` reads these from disk until the service prints again.
    dropped: HashSet<(String, String)>,
}

#[derive(Default)]
struct Ring {
    lines: VecDeque<Line>,
    bytes: usize,
    /// `seq` of the newest line that fell out (0: none did).
    lost: u64,
    /// The supervisor runs it now: never dropped.
    live: bool,
    /// Last line or stop (ms).
    last: u64,
}

impl Ring {
    fn add(&mut self, line: Line) {
        self.bytes += line.text.len();
        self.last = line.ts;
        self.lines.push_back(line);
        while self.lines.len() > RING_LINES || (self.bytes > RING_BYTES && self.lines.len() > 1) {
            let Some(old) = self.lines.pop_front() else { break };
            self.bytes -= old.text.len();
            self.lost = old.seq;
        }
    }
}

/// What the logs route answers a poll with a cursor.
pub struct Delta {
    /// Lines after the cursor, oldest first.
    pub lines: Vec<Line>,
    /// Send this next time.
    pub cursor: u64,
    /// Lines between the cursor and the first one here are gone from memory.
    pub gap: bool,
    /// The cursor wasn't one of this engine's (or 0): `lines` is empty, the caller answers with the tail.
    pub reset: bool,
}

/// `text` cut to at most `max` bytes on a character boundary, with `…` when something was cut.
pub fn clip(text: &str, max: usize) -> std::borrow::Cow<'_, str> {
    if text.len() <= max {
        return text.into();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end]).into()
}

fn parse(l: &str) -> Option<(u64, Level, &str)> {
    let mut it = l.splitn(3, '\t');
    let (Some(ts), Some(lv), Some(text)) = (it.next(), it.next(), it.next()) else { return None };
    let level = match lv {
        "E" => Level::Error,
        "W" => Level::Warn,
        _ => Level::Info,
    };
    Some((ts.parse().unwrap_or(0), level, text))
}

/// Raw logs hold whatever an app printed: only this user opens the folder.
fn private_dir(dir: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn private_file(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn day(ts: u64) -> u64 {
    ts / 86_400_000
}

fn safe(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' }).collect()
}

impl Logs {
    pub fn new(dir: PathBuf) -> Self {
        let _ = fs::create_dir_all(&dir);
        private_dir(&dir);
        let base = now_ms() * 1000;
        let me = Logs(Arc::new(Mutex::new(Inner {
            dir,
            ring: HashMap::new(),
            files: HashMap::new(),
            seq: base,
            base,
            floor: 0,
            dropped: HashSet::new(),
        })));
        me.prune();
        me
    }

    pub fn push(&self, project: &str, service: &str, text: &str, stderr: bool) {
        let text = strip_ansi(&clip(text, LINE_MAX));
        let level = guess_level(&text, stderr);
        let mut g = self.0.lock().unwrap();
        let ts = now_ms().max(g.floor);
        g.seq += 1;
        let line = Line { seq: g.seq, ts, project: project.into(), service: service.into(), level, text };
        let key = (line.project.clone(), line.service.clone());
        g.dropped.remove(&key);
        g.ring.entry(key.clone()).or_default().add(line.clone());
        let d = day(ts);
        let dir = g.dir.join(safe(project));
        let need_open = g.files.get(&key).map(|(fd, _)| *fd != d).unwrap_or(true);
        if need_open {
            let _ = fs::create_dir_all(&dir);
            private_dir(&dir);
            let mut o = OpenOptions::new();
            o.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            if let Ok(f) = o.open(dir.join(format!("{}.{d}.log", safe(service)))) {
                #[cfg(unix)]
                {
                    // A file made before this release (or under a loose umask) is tightened too.
                    use std::os::unix::fs::PermissionsExt;
                    let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
                }
                g.files.insert(key.clone(), (d, f));
            }
        }
        if let Some((_, f)) = g.files.get_mut(&key) {
            let lv = match line.level {
                Level::Info => 'I',
                Level::Warn => 'W',
                Level::Error => 'E',
            };
            let _ = writeln!(f, "{ts}\t{lv}\t{}", line.text.replace('\n', " "));
        }
    }

    /// The supervisor started this service: its ring stays in memory while it runs.
    pub fn started(&self, project: &str, service: &str) {
        self.0.lock().unwrap().ring.entry((project.into(), service.into())).or_default().live = true;
    }

    /// It stopped or crashed: the ring stays readable for `DROP_AFTER_MS`, then `sweep` drops it.
    pub fn stopped(&self, project: &str, service: &str) {
        if let Some(r) = self.0.lock().unwrap().ring.get_mut(&(project.to_string(), service.to_string())) {
            r.live = false;
            r.last = now_ms();
        }
    }

    /// Drops the rings (and open files) of services that aren't running and printed nothing for 30 minutes.
    pub fn sweep(&self) {
        self.sweep_at(now_ms());
    }

    fn sweep_at(&self, now: u64) {
        let mut g = self.0.lock().unwrap();
        let old: Vec<(String, String)> = g.ring.iter().filter(|(_, r)| !r.live && now.saturating_sub(r.last) >= DROP_AFTER_MS).map(|(k, _)| k.clone()).collect();
        for k in old {
            g.ring.remove(&k);
            g.files.remove(&k);
            g.dropped.insert(k);
        }
        g.ring.shrink_to_fit();
    }

    /// Newest `limit` lines of one service (or every service of the project) from memory. A service whose ring was
    /// dropped (`sweep`) is read from its newest file instead.
    pub fn tail(&self, project: &str, service: Option<&str>, limit: usize) -> Vec<Line> {
        self.tail_mark(project, service, limit).0
    }

    /// `tail`, and the cursor that continues right after it (`after`).
    pub fn tail_mark(&self, project: &str, service: Option<&str>, limit: usize) -> (Vec<Line>, u64) {
        self.tail_mark_in(&[project], service, limit)
    }

    /// `tail_mark` over several projects at once (a group's combined logs): one cursor for all of them, taken under
    /// the same lock as the lines, so `after(cursor)` never misses or repeats a line of any of them.
    pub fn tail_mark_in(&self, projects: &[&str], service: Option<&str>, limit: usize) -> (Vec<Line>, u64) {
        let (mut out, disk, cursor, until, dir) = {
            let mut g = self.0.lock().unwrap();
            let fits = |p: &str, s: &str| projects.contains(&p) && service.is_none_or(|x| x == s);
            let mut out: Vec<Line> = vec![];
            for (_, r) in g.ring.iter().filter(|((p, s), _)| fits(p, s)) {
                out.extend(r.lines.iter().skip(r.lines.len().saturating_sub(limit)).cloned());
            }
            out.sort_by_key(|l| l.seq);
            let disk: Vec<(String, String)> = g.dropped.iter().filter(|(p, s)| fits(p, s)).cloned().collect();
            let (cursor, until) = g.mark();
            (out, disk, cursor, until, g.dir.clone())
        };
        if !disk.is_empty() {
            for (p, s) in disk {
                out.extend(disk_tail(&dir, &p, &s, limit, until));
            }
            out.sort_by_key(|l| (l.ts, l.seq));
        }
        let n = out.len();
        (out.split_off(n.saturating_sub(limit)), cursor)
    }

    /// The cursor of the newest line and its time: every later line has a later `seq` and a later time, so a disk
    /// search cut at that time and `after(cursor)` never show a line twice.
    pub fn mark(&self) -> (u64, u64) {
        self.0.lock().unwrap().mark()
    }

    /// Lines newer than `cursor` (a `seq` this engine gave) of one project (or all) and one service (or all), from
    /// memory. `cursor` 0 or ahead of this engine: `reset`, no lines (the caller sends the tail).
    pub fn after(&self, project: Option<&str>, service: Option<&str>, cursor: u64) -> Delta {
        let g = self.0.lock().unwrap();
        if cursor == 0 || cursor > g.seq {
            return Delta { lines: vec![], cursor: g.seq, gap: false, reset: true };
        }
        let mut gap = cursor < g.base;
        let mut lines: Vec<Line> = vec![];
        for (_, r) in g.ring.iter().filter(|((p, s), _)| project.is_none_or(|x| x == p) && service.is_none_or(|x| x == s)) {
            gap |= r.lost > cursor;
            let new = r.lines.iter().rev().take_while(|l| l.seq > cursor).count();
            lines.extend(r.lines.iter().skip(r.lines.len() - new).cloned());
        }
        lines.sort_by_key(|l| l.seq);
        Delta { lines, cursor: g.seq, gap, reset: false }
    }

    /// Search the files on disk: substring (case-insensitive), minimum level, since (ms). Newest last.
    #[cfg(test)]
    pub fn search(&self, project: Option<&str>, query: &str, min: Level, since: u64, limit: usize) -> Vec<Line> {
        let f = Filter::new(Matcher::new(query, false).unwrap(), min, since);
        self.search_as(project.map(|p| vec![p]).as_deref(), None, &f, limit, &|t| t.to_string())
    }

    /// The same search for a caller that may not see raw lines (an agent): `view` turns a stored line into what the
    /// caller may see (redaction), the query is matched against THAT text, and that text is what comes back. A query
    /// can't be used to guess a hidden value one character at a time.
    /// `projects`: those (None: every project); `service`: that one (None: every one).
    pub fn search_as(&self, projects: Option<&[&str]>, service: Option<&str>, f: &Filter, limit: usize, view: &dyn Fn(&str) -> String) -> Vec<Line> {
        let dir = self.0.lock().unwrap().dir.clone();
        let mut out = Vec::new();
        let want_svc = service.map(safe);
        let projects: Vec<PathBuf> = match projects {
            Some(ps) => ps.iter().map(|p| dir.join(safe(p))).collect(),
            None => fs::read_dir(&dir).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default(),
        };
        for pdir in projects {
            let pname = pdir.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let Ok(rd) = fs::read_dir(&pdir) else { continue };
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Some((svc, rest)) = name.split_once('.') else { continue };
                if want_svc.as_deref().is_some_and(|w| w != svc) {
                    continue;
                }
                let fday: u64 = rest.trim_end_matches(".log").parse().unwrap_or(0);
                if fday < day(f.since) || fday > day(f.until) {
                    continue;
                }
                let Ok(file) = File::open(e.path()) else { continue };
                for l in BufReader::new(file).lines().map_while(Result::ok) {
                    let Some((ts, level, text)) = parse(&l) else { continue };
                    if !f.keeps(ts, level) {
                        continue;
                    }
                    let shown = view(text);
                    if !f.matcher.is_match(&shown) {
                        continue;
                    }
                    out.push(Line { seq: 0, ts, project: pname.clone(), service: svc.into(), level, text: shown });
                }
            }
        }
        out.sort_by_key(|l| l.ts);
        let n = out.len();
        out.split_off(n.saturating_sub(limit))
    }

    fn prune(&self) {
        let dir = self.0.lock().unwrap().dir.clone();
        let cutoff = day(now_ms()).saturating_sub(RETAIN_DAYS);
        let Ok(rd) = fs::read_dir(&dir) else { return };
        for p in rd.flatten() {
            let Ok(files) = fs::read_dir(p.path()) else { continue };
            private_dir(&p.path());
            for f in files.flatten() {
                private_file(&f.path());
                let n = f.file_name().to_string_lossy().into_owned();
                let d: u64 = n.rsplit('.').nth(1).and_then(|s| s.parse().ok()).unwrap_or(u64::MAX);
                if d < cutoff {
                    let _ = fs::remove_file(f.path());
                }
            }
        }
    }
}

impl Inner {
    fn mark(&mut self) -> (u64, u64) {
        let until = now_ms().max(self.floor);
        self.floor = until + 1;
        (self.seq, until)
    }
}

/// The newest `limit` lines of a service's newest file, none later than `until`: for a ring that left memory.
fn disk_tail(dir: &std::path::Path, project: &str, service: &str, limit: usize, until: u64) -> Vec<Line> {
    let pdir = dir.join(safe(project));
    let want = safe(service);
    let newest = fs::read_dir(&pdir).into_iter().flatten().flatten().filter_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        let (svc, d) = name.strip_suffix(".log")?.rsplit_once('.')?;
        (svc == want).then_some((d.parse::<u64>().ok()?, e.path()))
    });
    let Some((_, path)) = newest.max_by_key(|x| x.0) else { return vec![] };
    let Ok(mut f) = File::open(path) else { return vec![] };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let cut = len > DISK_TAIL_BYTES;
    if cut && f.seek(SeekFrom::Start(len - DISK_TAIL_BYTES)).is_err() {
        return vec![];
    }
    let mut buf = Vec::new();
    let _ = f.take(DISK_TAIL_BYTES).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let mut out: Vec<Line> = text
        .lines()
        .skip(usize::from(cut)) // the first one is likely half a line
        .filter_map(parse)
        .filter(|(ts, _, _)| *ts <= until)
        .map(|(ts, level, t)| Line { seq: 0, ts, project: project.into(), service: service.into(), level, text: t.into() })
        .collect();
    let n = out.len();
    out.split_off(n.saturating_sub(limit))
}

/// Drop terminal colour codes: Vite, Next and friends colour their output even when piped.
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\u{1b}' {
            if it.peek() == Some(&'[') {
                it.next();
                for c in it.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn levels_and_ansi() {
        assert_eq!(guess_level("Error: boom", false), Level::Error);
        assert_eq!(guess_level("nginx: [alert] could not open error log file: open() \"/var/log/nginx/error.log\" failed (13: Permission denied)", true), Level::Info);
        assert_eq!(guess_level("nginx: [emerg] bind() to 127.0.0.1:8080 failed (98: Address already in use)", true), Level::Error, "real nginx errors stay red");
        assert_eq!(guess_level("(!) warning", true), Level::Warn);
        assert_eq!(guess_level("ready in 300ms", true), Level::Info);
        assert_eq!(strip_ansi("\u{1b}[32mok\u{1b}[0m\r"), "ok");
    }
    #[test]
    fn store_and_search() {
        let dir = std::env::temp_dir().join(format!("forge-logs-{}", now_ms()));
        let l = Logs::new(dir.clone());
        l.push("p", "api", "listening on 3000", false);
        l.push("p", "api", "Error: db down", true);
        assert_eq!(l.tail("p", Some("api"), 10).len(), 2);
        let hits = l.search(Some("p"), "db", Level::Error, 0, 10);
        assert_eq!(hits.len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!("forge-logs-{}", crate::vault::random_hex(4)))
    }

    #[test]
    fn the_ring_is_capped_by_lines_and_by_bytes() {
        let d = temp();
        let l = Logs::new(d.clone());
        for i in 0..RING_LINES + 200 {
            l.push("p", "api", &format!("line {i}"), false);
        }
        let t = l.tail("p", Some("api"), 10_000);
        assert_eq!(t.len(), RING_LINES);
        assert_eq!(t.last().unwrap().text, format!("line {}", RING_LINES + 199));
        assert_eq!(t[0].text, "line 200", "the oldest fall out first");
        assert_eq!(l.tail("p", Some("api"), 3).len(), 3);
        // Long lines: the byte cap comes first.
        for _ in 0..200 {
            l.push("p", "big", &"x".repeat(4000), false);
        }
        let t = l.tail("p", Some("big"), 10_000);
        assert!(t.len() < 200 && t.len() >= RING_BYTES / 4000 - 1, "{}", t.len());
        assert!(t.iter().map(|x| x.text.len()).sum::<usize>() <= RING_BYTES);
        // Every service of the project, in the order printed.
        l.push("p", "api", "the newest", false);
        let all = l.tail("p", None, 5);
        assert_eq!(all.len(), 5);
        assert_eq!(all[4].text, "the newest");
        assert!(all.windows(2).all(|w| w[0].seq < w[1].seq));
        // Disk search still finds a line the ring dropped.
        assert_eq!(l.search(Some("p"), "line 7", Level::Info, 0, 500).iter().filter(|x| x.text == "line 7").count(), 1);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_long_line_is_cut_on_a_character_boundary() {
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(clip("aé", 2), "a…", "never inside a character");
        assert_eq!(clip("éa", 2), "é…");
        let d = temp();
        let l = Logs::new(d.clone());
        l.push("p", "api", &"é".repeat(LINE_MAX), false); // two bytes each
        l.push("p", "api", &format!("x{}", "é".repeat(LINE_MAX)), false); // the limit falls inside a character
        let t = l.tail("p", Some("api"), 10);
        for x in &t {
            assert!(x.text.len() <= LINE_MAX + '…'.len_utf8(), "{}", x.text.len());
            assert!(x.text.ends_with('…'));
        }
        assert_eq!(t[0].text.chars().count(), LINE_MAX / 2 + 1);
        assert_eq!(l.search(Some("p"), "", Level::Info, 0, 10)[0].text.len(), t[0].text.len(), "the file holds the cut line too");
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_cursor_returns_only_new_lines() {
        let d = temp();
        let l = Logs::new(d.clone());
        assert!(l.after(Some("p"), None, 0).reset, "0 is the first call");
        l.push("p", "api", "one", false);
        l.push("p", "web", "two", false);
        l.push("other", "api", "not mine", false);
        let (t, c) = l.tail_mark("p", None, 10);
        assert_eq!(t.len(), 2);
        let x = l.after(Some("p"), None, c);
        assert!(x.lines.is_empty() && !x.gap && !x.reset);
        assert_eq!(x.cursor, c);
        l.push("p", "api", "three", false);
        l.push("p", "web", "four", false);
        let x = l.after(Some("p"), None, c);
        assert_eq!(x.lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["three", "four"]);
        assert!(x.lines.iter().all(|l| l.ts > t[1].ts), "a later time than the mark's");
        assert!(x.cursor > c && !x.gap);
        assert_eq!(l.after(Some("p"), Some("web"), c).lines.len(), 1);
        assert_eq!(l.after(None, None, c).lines.len(), 2, "every project: only what is new");
        assert!(l.after(Some("p"), None, x.cursor).lines.is_empty());
        // A cursor older than the ring: what is left, and `gap`.
        for i in 0..RING_LINES + 5 {
            l.push("p", "api", &format!("n{i}"), false);
        }
        let y = l.after(Some("p"), Some("api"), x.cursor);
        assert!(y.gap);
        assert_eq!(y.lines.len(), RING_LINES);
        assert!(!l.after(Some("p"), Some("web"), x.cursor).gap, "another service lost nothing");
        // Not this engine's: ahead of it (reset), or from an engine before it (all of it is new).
        assert!(l.after(Some("p"), None, y.cursor + 1).reset);
        let old = l.after(Some("p"), Some("web"), 5);
        assert!(old.gap && !old.reset);
        assert_eq!(old.lines.len(), 2);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_stopped_services_ring_leaves_memory_and_is_still_readable() {
        let d = temp();
        let l = Logs::new(d.clone());
        l.started("p", "api");
        l.push("p", "api", "running", false);
        l.push("p", "old", "Error: it crashed", true);
        l.stopped("p", "old");
        let later = now_ms() + DROP_AFTER_MS + 1000;
        l.sweep_at(now_ms() + DROP_AFTER_MS / 2);
        assert_eq!(l.0.lock().unwrap().ring.len(), 2, "readable right after a crash");
        l.sweep_at(later);
        {
            let g = l.0.lock().unwrap();
            assert!(g.ring.contains_key(&("p".to_string(), "api".to_string())), "a running service keeps its ring");
            assert!(!g.ring.contains_key(&("p".to_string(), "old".to_string())));
            assert!(!g.files.contains_key(&("p".to_string(), "old".to_string())), "and its file is closed");
        }
        let t = l.tail("p", Some("old"), 10);
        assert_eq!(t.len(), 1, "read from its file");
        assert_eq!((t[0].text.as_str(), t[0].level, t[0].seq), ("Error: it crashed", Level::Error, 0));
        assert_eq!(l.tail("p", None, 10).len(), 2);
        // The cursor after a tail from disk doesn't repeat it.
        let (_, c) = l.tail_mark("p", Some("old"), 10);
        l.push("p", "old", "started again", false);
        assert_eq!(l.after(Some("p"), Some("old"), c).lines.len(), 1);
        assert_eq!(l.tail("p", Some("old"), 10).len(), 1, "printing again: memory only, as before");
        // Stopped: dropped 30 minutes later.
        l.stopped("p", "api");
        l.sweep_at(later + 2 * DROP_AFTER_MS);
        assert!(l.0.lock().unwrap().ring.is_empty());
        let _ = fs::remove_dir_all(d);
    }

    #[cfg(unix)]
    #[test]
    fn log_folders_are_0700_and_files_0600() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp();
        let l = Logs::new(d.clone());
        l.push("proj", "web", "hello", false);
        let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&d), 0o700);
        assert_eq!(mode(&d.join("proj")), 0o700);
        let f = fs::read_dir(d.join("proj")).unwrap().next().unwrap().unwrap().path();
        assert_eq!(mode(&f), 0o600);
        // A file from before: loosened on disk, tightened on the next start.
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        let _ = Logs::new(d.clone());
        assert_eq!(mode(&f), 0o600);
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_search_for_an_agent_matches_the_redacted_text_only() {
        let d = temp();
        let l = Logs::new(d.clone());
        let canary = "CANARYvalue9137";
        l.push("proj", "web", &format!("token={canary} ok"), false);
        let hide = |t: &str| t.replace(canary, "[API_TOKEN]");
        assert_eq!(l.search(Some("proj"), "canaryvalue", Level::Info, 0, 10).len(), 1, "the window's search sees raw text");
        assert!(l.search_as(Some(&["proj"]), None, &Filter::new(Matcher::new("canaryvalue", false).unwrap(), Level::Info, 0), 10, &hide).is_empty(), "the hidden value can't be probed");
        let hits = l.search_as(Some(&["proj"]), None, &Filter::new(Matcher::new("api_token", false).unwrap(), Level::Info, 0), 10, &hide);
        assert_eq!(hits.len(), 1);
        assert!(!hits[0].text.contains(canary));
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn a_query_is_text_or_a_pattern() {
        let m = Matcher::new("DB Down", false).unwrap();
        assert!(m.is_match("error: db down now") && !m.is_match("db is up"));
        assert_eq!(m.spans("Error: DB DOWN, db down"), vec![7..14, 16..23]);
        // The toggle and `/pattern/` both make a regex, case-insensitive.
        let r = Matcher::new(r"time(out)?\s+\d+ms", true).unwrap();
        assert!(r.is_match("TIMEOUT 300ms") && r.is_match("time 5ms") && !r.is_match("timeout ms"));
        let s = Matcher::new("/^GET /api/(users|orders)/", false).unwrap();
        assert!(s.is_match("get /api/orders/7") && !s.is_match("POST /api/orders"));
        assert_eq!(Matcher::new("/a+/", false).unwrap().spans("baaab a"), vec![1..4, 6..7]);
        // Without the toggle a slash is only text.
        assert!(Matcher::new("a/b", false).unwrap().is_match("x a/b y"));
        assert!(Matcher::new("  ", true).unwrap().is_any() && Matcher::new("//", false).unwrap().is_any());
    }

    #[test]
    fn a_bad_or_huge_pattern_is_an_error_not_a_crash() {
        let e = Matcher::new("(unclosed", true).unwrap_err();
        assert!(e.starts_with("Not a valid pattern"), "{e}");
        assert!(Matcher::new("/[z-a]/", false).is_err());
        // Counted repetition that would compile into something enormous is refused by size.
        let e = Matcher::new(r"(\w{100}){100}", true).unwrap_err();
        assert!(e.contains("too big"), "{e}");
        assert!(Matcher::new(&"a".repeat(QUERY_MAX + 1), false).is_err());
        // Matching stays linear: a classic catastrophic pattern answers at once.
        let r = Matcher::new("(a+)+$", true).unwrap();
        let t = std::time::Instant::now();
        assert!(!r.is_match(&format!("{}!", "a".repeat(4000))));
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn a_search_filters_by_pattern_level_and_time() {
        let d = temp();
        let l = Logs::new(d.clone());
        l.push("p", "api", "GET /users 200 in 12ms", false);
        l.push("p", "api", "warning: slow query 900ms", false);
        l.push("p", "worker", "Error: job 42 failed", true);
        let all = |f: &Filter| l.search_as(Some(&["p"]), None, f, 100, &|t| t.to_string()).into_iter().map(|x| x.text).collect::<Vec<_>>();
        let re = Matcher::new(r"\d+ms", true).unwrap();
        assert_eq!(all(&Filter::new(re.clone(), Level::Info, 0)).len(), 2);
        assert_eq!(all(&Filter::new(re, Level::Warn, 0)), ["warning: slow query 900ms"]);
        assert_eq!(all(&Filter::new(Matcher::new("/job \\d+/", false).unwrap(), Level::Info, 0)), ["Error: job 42 failed"]);
        assert_eq!(all(&Filter::new(Matcher::Any, Level::Error, 0)), ["Error: job 42 failed"]);
        let only = l.search_as(Some(&["p"]), Some("worker"), &Filter::new(Matcher::Any, Level::Info, 0), 100, &|t| t.to_string());
        assert_eq!(only.len(), 1);
        assert!(l.search_as(Some(&["other"]), None, &Filter::new(Matcher::Any, Level::Info, 0), 100, &|t| t.to_string()).is_empty());
        // A time window: nothing printed in the future, everything since a minute ago, nothing before an hour ago.
        let now = now_ms();
        assert!(all(&Filter::new(Matcher::Any, Level::Info, now + 60_000)).is_empty());
        assert_eq!(all(&Filter::new(Matcher::Any, Level::Info, now - 60_000)).len(), 3);
        assert!(all(&Filter { matcher: Matcher::Any, min: Level::Info, since: 0, until: now - 3_600_000 }).is_empty());
        // The same test on a line in memory.
        let line = Line { seq: 1, ts: now, project: "p".into(), service: "a".into(), level: Level::Warn, text: "Slow".into() };
        assert!(Filter::new(Matcher::new("slow", false).unwrap(), Level::Warn, now - 1).keeps_line(&line));
        assert!(!Filter::new(Matcher::Any, Level::Error, 0).keeps_line(&line));
        assert_eq!(parse_level(Some("warning")), Level::Warn);
        assert_eq!(parse_level(None), Level::Info);
        let _ = fs::remove_dir_all(d);
    }
}
