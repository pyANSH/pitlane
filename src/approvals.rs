//! Person-only actions an agent may ask for (docs/audit/FIX-PLAN.md 1.5). An agent never gets a credential for the
//! person's action: it asks (`ask`), the person answers in the window with one click (`answer`), and on Allow the
//! engine runs the exact action it holds, as the person. The agent learns the outcome with `wait`.
//!
//! Rules: the engine keeps the action (the agent can't change it after asking); each approval has a digest of its
//! content and the answer must carry it; only the person answers, and `here_only` ones only at this computer's own
//! window; one open per kind and target, at most five open, a Deny makes the same kind for the same project wait 60 s,
//! an approval expires after 10 minutes. Open approvals live in memory (after a restart the agent asks again); what an
//! Allow grants for good (`Grant`) is a setting.
// Part of this API is for the packages built on it (P4, P5: `granted`, `Grant::new`).
#![allow(dead_code)]

use crate::authority::{self, Caller};
use crate::engine::Engine;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

pub const MAX_OPEN: usize = 5;
/// At most this many open of one kind (L1): one kind can't take every slot.
pub const MAX_OPEN_PER_KIND: usize = 3;
pub const DEFAULT_TTL: Duration = Duration::from_secs(600);
pub const DENY_COOLDOWN: Duration = Duration::from_secs(60);
/// How long an answered or expired approval stays readable by `wait`.
const KEEP_DONE: Duration = Duration::from_secs(600);

/// What the engine runs on Allow, as the person.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// An MCP tool call (`mcp::call`).
    Tool { name: String, args: Value },
    /// An HTTP route (`api::route`): method, path with query, body.
    Route { method: String, path: String, body: Value },
    /// Nothing: the Allow is the answer (the asker retries, or a `Grant` is what it was for).
    None,
}

impl Action {
    /// What runs, as the card shows it: the tool or route, then every argument (`"key": value`, keys in order, values
    /// as JSON so nothing is cut or hidden). Agents' arguments never hold an environment's values (they never see
    /// them), so this is names, targets and paths only.
    pub fn summary(&self) -> Vec<String> {
        let fields = |v: &Value| -> Vec<String> {
            match v {
                Value::Object(m) => m.iter().map(|(k, v)| format!("{}: {v}", Value::String(k.clone()))).collect(),
                Value::Null => vec![],
                v => vec![format!("body: {v}")],
            }
        };
        match self {
            Action::Tool { name, args } => std::iter::once(format!("tool {}", clean(name, 120))).chain(fields(args)).collect(),
            Action::Route { method, path, body } => std::iter::once(format!("{} {}", clean(method, 16), clean(path, 2000))).chain(fields(body)).collect(),
            Action::None => vec![],
        }
    }
}

/// Characters that change how text around them reads without showing themselves (REVIEW-2 N5): bidirectional
/// overrides, embeddings and isolates, zero-width characters, invisible separators and operators, the soft hyphen and
/// Unicode tag characters. A card shows them escaped, so an argument can't reorder or hide what is next to it.
fn is_format(c: char) -> bool {
    matches!(c,
        '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}' | '\u{180B}'..='\u{180F}' |
        '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' |
        '\u{FEFF}' | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0000}'..='\u{E0FFF}')
}

/// One line of a card: control and format characters (newlines, bidirectional and zero-width ones included) shown
/// escaped, at most `max` characters.
pub fn clean(s: &str, max: usize) -> String {
    clean_counted(s, max).0
}

/// `clean`, and how many characters of `s` were cut (0: all shown).
fn clean_counted(s: &str, max: usize) -> (String, usize) {
    let mut out = String::new();
    let mut n = 0;
    for (i, c) in s.chars().enumerate() {
        let piece: String = if c.is_control() || is_format(c) { c.escape_default().collect() } else { c.to_string() };
        n += piece.chars().count();
        if n > max {
            out.push('…');
            return (out, s.chars().count() - i);
        }
        out.push_str(&piece);
    }
    (out, 0)
}

/// The longest line of what runs on Allow (N5): a whole command fits; past it the line says how much was cut, so
/// padding can't push the part that matters out of sight.
const ACTION_LINE_MAX: usize = 2100;

/// One line of what runs on Allow: runs of white space collapsed, `clean`, and when cut, how much.
fn action_line(l: &str) -> String {
    match clean_counted(&collapse_spaces(l), ACTION_LINE_MAX) {
        (s, 0) => s,
        (s, cut) => format!("{s} ({cut} more characters not shown)"),
    }
}

/// Runs of white space this long or longer are written as their count (REVIEW-3 T6): 2100 spaces can't fill the box.
const SPACE_RUN: usize = 4;

/// `l` with every run of `SPACE_RUN` or more white-space characters (spaces, tabs, wide spaces) as `(N spaces)`.
fn collapse_spaces(l: &str) -> String {
    let (mut out, mut run) = (String::new(), 0usize);
    let flush = |out: &mut String, run: usize| match run {
        0 => {}
        n if n >= SPACE_RUN => out.push_str(&format!(" ({n} spaces) ")),
        n => out.push_str(&" ".repeat(n)),
    };
    for c in l.chars() {
        if c.is_whitespace() && c != '\n' && c != '\r' {
            run += 1;
        } else {
            flush(&mut out, run);
            run = 0;
            out.push(c);
        }
    }
    flush(&mut out, run);
    out
}

/// The most lines of what runs on Allow a card shows; past it one line says how many more there are (T6).
const ACTION_LINES_MAX: usize = 40;

/// The longest title a card shows (L2: one line; the rest is in the lines and the action).
const TITLE_MAX: usize = 200;
/// The longest line (a whole command fits: commands are at most 2000 characters).
const LINE_MAX: usize = 2100;

/// The digest of a card: exactly what the window renders (kind, title, lines, the action's lines, here-only). The
/// engine computes it from the approval it holds, the window from the card it drew (`ui::approvals`); an answer
/// whose digest differs is refused, so what the person saw is what runs.
pub fn card_digest(kind: &str, title: &str, lines: &[String], action: &[String], here_only: bool) -> String {
    let v = json!({"kind": kind, "title": title, "lines": lines, "action": action, "hereOnly": here_only});
    crate::vault::hex(ring::digest::digest(&ring::digest::SHA256, v.to_string().as_bytes()).as_ref())
}

/// What an Allow grants for good: a setting written on Allow (e.g. `cmdok.<service>` = the command's hash, or
/// `grant.<key>` = a file's hash; see `grant_setting` and `granted`).
#[derive(Clone, Debug, PartialEq)]
pub struct Grant {
    pub setting: String,
    pub value: Value,
}

/// What an Allow remembers, in words for the two kinds the person meets most (Phase 4: the card read
/// `remembers cmdok.shop:worker = "444ade…"`, the hash breaking onto its own line), else the setting itself. The
/// fingerprint stays on the line (shortened), so two cards that remember different things never read the same.
fn grant_words(g: &Grant) -> String {
    let v = g.value.as_str().map(String::from).unwrap_or_else(|| g.value.to_string());
    let short: String = v.chars().take(12).collect();
    let fp = if v.chars().count() > 12 { format!("{short}…") } else { short };
    if let Some(svc) = g.setting.strip_prefix("cmdok.") {
        return format!("remembers this command for {}: it runs again without asking until it changes (fingerprint {fp})", clean(svc, 120));
    }
    if let Some(h) = g.setting.strip_prefix("hookok.") {
        return format!("remembers this setup step ({}): it runs again without asking until it changes (fingerprint {fp})", clean(h, 120));
    }
    format!("remembers {} = {}", clean(&g.setting, 200), g.value)
}

impl Grant {
    /// The grant `granted(e, key, digest)` checks.
    pub fn new(key: &str, digest: &str) -> Grant {
        Grant { setting: grant_setting(key), value: json!(digest) }
    }
}

pub fn grant_setting(key: &str) -> String {
    format!("grant.{key}")
}

/// Whether the person allowed `key` for exactly `digest` (e.g. `devcontainer:<project>` and the file's hash).
pub fn granted(e: &Engine, key: &str, digest: &str) -> bool {
    e.store.setting(&grant_setting(key)).is_some_and(|v| v.as_str() == Some(digest))
}

/// What is asked. Cards show `title` and `lines`: names, commands, targets and counts, never values.
#[derive(Clone, Debug)]
pub struct Spec {
    /// The kind (`share`, `deploy`, `start`, `command`, `update`, `remote`, ...): with `project`, what a Deny's
    /// cooldown covers.
    pub kind: String,
    /// "share api on a public link for 1 hour" (the card reads "An agent wants to <title>").
    pub title: String,
    pub lines: Vec<String>,
    pub project: Option<String>,
    /// What within the kind and project (a service, a target): one open approval per kind, project and target.
    pub target: String,
    pub action: Action,
    pub grant: Vec<Grant>,
    /// Only the person at this computer's own window answers it (values leave the engine, trust changes, a shell).
    pub here_only: bool,
    pub ttl: Duration,
    /// Builds the card again from the state now (the tool gate's or a route's ask): on Allow, a card that would read
    /// differently now (a port, a commit, a target changed since the ask) is not run.
    pub recheck: Option<Recheck>,
}

/// What the ask would be now for this action: `Ok(None)` no ask is needed any more, `Ok(Some)` this card,
/// `Err` refused now.
pub type Recheck = fn(&Engine, &Action) -> Result<Option<Spec>, String>;

impl Spec {
    pub fn new(kind: &str, title: &str) -> Spec {
        Spec { kind: kind.into(), title: title.into(), lines: vec![], project: None, target: String::new(), action: Action::None, grant: vec![], here_only: false, ttl: DEFAULT_TTL, recheck: None }
    }

    /// The title as the card shows it.
    pub fn shown_title(&self) -> String {
        clean(&self.title, TITLE_MAX)
    }

    /// The lines as the card shows them.
    pub fn shown_lines(&self) -> Vec<String> {
        self.lines.iter().map(|l| clean(l, LINE_MAX)).collect()
    }

    /// What runs on Allow, as the card shows it: the action's lines, then what an Allow remembers for good.
    pub fn shown_action(&self) -> Vec<String> {
        let mut v = self.action.summary();
        // What an Allow remembers is never the part left out.
        let grants: Vec<String> = self.grant.iter().map(grant_words).collect();
        let room = ACTION_LINES_MAX.saturating_sub(grants.len()).max(1);
        if v.len() > room {
            let more = v.len() - (room - 1);
            v.truncate(room - 1);
            v.push(format!("({more} more lines not shown)"));
        }
        v.extend(grants);
        v.iter().map(|l| action_line(l)).collect()
    }

    /// The digest of the card this approval shows (`card_digest`): the window's answer carries the one it computed
    /// from what it drew.
    pub fn digest(&self) -> String {
        card_digest(&self.kind, &self.shown_title(), &self.shown_lines(), &self.shown_action(), self.here_only)
    }
}

/// An ask that was made (or joined: the same content was already open).
#[derive(Clone, Debug)]
pub struct Ask {
    pub id: String,
    pub digest: String,
    /// A new approval; false: the same one was already open.
    pub fresh: bool,
    /// Someone is at the Forge window now.
    pub window: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Pending,
    /// Allowed; the action runs now.
    Running,
    /// Allowed; the action's result.
    Allowed(Result<Value, String>),
    Denied,
    Expired,
    /// Allowed, but what the card showed had changed by then (or no longer holds): nothing ran.
    Changed(String),
    Unknown,
}

impl State {
    pub fn word(&self) -> &'static str {
        match self {
            State::Pending | State::Running => "pending",
            State::Allowed(_) => "allowed",
            State::Denied => "denied",
            State::Expired => "expired",
            State::Changed(_) => "changed",
            State::Unknown => "unknown",
        }
    }
}

struct Rec {
    id: String,
    /// Who asked (`asker`): a Deny also says no to that caller's other open asks of the same kind.
    asker: String,
    spec: Spec,
    digest: String,
    asked_ms: i64,
    expires: Instant,
    expires_ms: i64,
    state: State,
    done_at: Option<Instant>,
}

#[derive(Default)]
struct Book {
    recs: Vec<Rec>,
    /// (kind, project) -> when the person last said no.
    denied: BTreeMap<(String, String), Instant>,
}

struct Books {
    m: Mutex<BTreeMap<PathBuf, Book>>,
    cv: Condvar,
}

static BOOKS: Books = Books { m: Mutex::new(BTreeMap::new()), cv: Condvar::new() };

fn now_ms() -> i64 {
    crate::logs::now_ms() as i64
}

/// Expired approvals leave the open list; answered ones are kept a while for `wait`. True when something expired.
fn sweep(b: &mut Book) -> bool {
    let now = Instant::now();
    let mut changed = false;
    for r in b.recs.iter_mut() {
        if r.state == State::Pending && r.expires <= now {
            r.state = State::Expired;
            r.done_at = Some(now);
            changed = true;
        }
    }
    b.recs.retain(|r| r.done_at.is_none_or(|t| now.duration_since(t) < KEEP_DONE));
    b.denied.retain(|_, t| now.duration_since(*t) < DENY_COOLDOWN);
    changed
}

/// Who is asking now, as a key: the agent, a setup run, or the window.
fn asker() -> String {
    match authority::caller() {
        Caller::Window => "window".into(),
        Caller::Agent { setup_run: Some(r) } => format!("setup:{r}"),
        Caller::Agent { setup_run: None } | Caller::Nobody => "agent".into(),
    }
}

fn open(r: &Rec) -> bool {
    r.state == State::Pending
}

/// Asks the person. `Err`: the sentence for the agent (a cooldown, the limit, another ask about the same thing).
pub fn ask(e: &Engine, spec: Spec) -> Result<Ask, String> {
    let digest = spec.digest();
    let window = crate::api::window_present(e);
    let project = spec.project.clone().unwrap_or_default();
    let mut g = BOOKS.m.lock().unwrap();
    let b = g.entry(e.data.clone()).or_default();
    sweep(b);
    if let Some(r) = b.recs.iter().find(|r| open(r) && r.spec.kind == spec.kind && r.spec.project == spec.project && r.spec.target == spec.target) {
        if r.digest == digest {
            return Ok(Ask { id: r.id.clone(), digest, fresh: false, window });
        }
        return Err(format!("Forge is already asking the person about this (\"{}\"). Wait for that answer: call wait_approval with approvalId \"{}\".", r.spec.title, r.id));
    }
    if b.denied.contains_key(&(spec.kind.clone(), project.clone())) {
        return Err("The person said no to this a moment ago. Don't retry; ask them in the chat.".into());
    }
    if b.recs.iter().filter(|r| open(r)).count() >= MAX_OPEN {
        return Err(format!("{MAX_OPEN} requests are already waiting for the person. Wait for those first."));
    }
    if b.recs.iter().filter(|r| open(r) && r.spec.kind == spec.kind).count() >= MAX_OPEN_PER_KIND {
        return Err(format!("{MAX_OPEN_PER_KIND} requests like this are already waiting for the person. Wait for those first."));
    }
    let id = format!("ap_{}", crate::vault::hex(&crate::vault::random_bytes::<4>()));
    let now = Instant::now();
    let ttl = if spec.ttl.is_zero() { DEFAULT_TTL } else { spec.ttl };
    let title = spec.title.clone();
    b.recs.push(Rec { id: id.clone(), asker: asker(), digest: digest.clone(), asked_ms: now_ms(), expires: now + ttl, expires_ms: now_ms() + ttl.as_millis() as i64, state: State::Pending, done_at: None, spec });
    drop(g);
    e.store.add_event("approval.asked", (!project.is_empty()).then_some(project.as_str()), Some(&id), &format!("An agent asked to {title}"));
    e.bump();
    Ok(Ask { id, digest, fresh: true, window })
}

/// The approval's state now (expiry applied).
pub fn state(e: &Engine, id: &str) -> State {
    let mut g = BOOKS.m.lock().unwrap();
    let b = g.entry(e.data.clone()).or_default();
    if sweep(b) {
        e.bump();
    }
    b.recs.iter().find(|r| r.id == id).map(|r| r.state.clone()).unwrap_or(State::Unknown)
}

/// Waits up to `timeout` for the approval to be answered (and, when allowed, for its action to finish).
pub fn wait(e: &Engine, id: &str, timeout: Duration) -> State {
    let end = Instant::now() + timeout;
    let mut g = BOOKS.m.lock().unwrap();
    loop {
        let b = g.entry(e.data.clone()).or_default();
        if sweep(b) {
            e.bump();
        }
        let st = b.recs.iter().find(|r| r.id == id).map(|r| r.state.clone()).unwrap_or(State::Unknown);
        let now = Instant::now();
        if !matches!(st, State::Pending | State::Running) || now >= end {
            return st;
        }
        // Wake at least every second, so expiry is seen without an answer.
        let step = (end - now).min(Duration::from_secs(1));
        g = BOOKS.cv.wait_timeout(g, step).unwrap().0;
    }
}

fn finish(e: &Engine, id: &str, st: State) {
    let mut g = BOOKS.m.lock().unwrap();
    if let Some(r) = g.get_mut(&e.data).and_then(|b| b.recs.iter_mut().find(|r| r.id == id)) {
        r.state = st;
        r.done_at = Some(Instant::now());
    }
    drop(g);
    BOOKS.cv.notify_all();
    e.bump();
}

/// The person's answer (`POST /api/approvals/:id {allow, digest}`). Refused unless the caller is the person (and at
/// this computer for a `here_only` one), and unless `digest` is the one the approval has.
pub fn answer(e: &Engine, id: &str, allow: bool, digest: &str) -> Result<Value, (u16, String)> {
    if !authority::is_person() {
        return Err((403, "Only the person answers this, in the Forge window.".into()));
    }
    let mut g = BOOKS.m.lock().unwrap();
    let b = g.entry(e.data.clone()).or_default();
    sweep(b);
    let Some(r) = b.recs.iter_mut().find(|r| r.id == id) else { return Err((404, format!("no approval {id}"))) };
    if r.state != State::Pending {
        return Err((409, format!("This was already answered or expired ({}).", r.state.word())));
    }
    if r.spec.here_only && !authority::is_person_here() {
        return Err((403, "This one is answered at the computer itself, in its Forge window.".into()));
    }
    if !crate::vault::same_secret(&r.digest, digest) {
        return Err((409, "What the window showed is not what Forge holds. Look at the request again.".into()));
    }
    // What Forge holds is still what the digest says (the action and its card were never changed in memory).
    if r.spec.digest() != r.digest {
        return Err((409, "This request was changed after it was asked. Forge ran nothing.".into()));
    }
    let title = r.spec.title.clone();
    let project = r.spec.project.clone();
    let ev = |kind: &str, summary: String| {
        e.store.add_event(kind, project.as_deref(), Some(id), &summary);
    };
    if !allow {
        r.state = State::Denied;
        r.done_at = Some(Instant::now());
        let (kind, who) = (r.spec.kind.clone(), r.asker.clone());
        b.denied.insert((kind.clone(), project.clone().unwrap_or_default()), Instant::now());
        // One Deny answers the same caller's other open asks of this kind too (L1: a burst of them can't keep the
        // person busy).
        for x in b.recs.iter_mut().filter(|x| x.state == State::Pending && x.spec.kind == kind && x.asker == who) {
            x.state = State::Denied;
            x.done_at = Some(Instant::now());
        }
        drop(g);
        BOOKS.cv.notify_all();
        ev("approval.denied", format!("The person said no to: {title}"));
        e.bump();
        return Ok(json!({"id": id, "state": "denied"}));
    }
    // Claimed: a second answer now gets "already answered".
    r.state = State::Running;
    let spec = r.spec.clone();
    let held = r.digest.clone();
    drop(g);
    // The card is built again from the state now: one that would read differently (a port, a commit, a target that
    // changed since the ask) or is refused now is not run, and the agent is told to ask again.
    if let Some(f) = spec.recheck {
        let now = authority::with_caller(Caller::agent(), || f(e, &spec.action));
        let why = match now {
            Ok(None) => None,
            Ok(Some(s)) if s.digest() == held => None,
            Ok(Some(s)) => Some(format!("What the card showed changed before it ran (now: \"{}\"{}).", s.shown_title(), s.shown_lines().first().map(|l| format!(", {l}")).unwrap_or_default())),
            Err(m) => Some(format!("It is refused now: {m}")),
        };
        if let Some(why) = why {
            finish(e, id, State::Changed(why.clone()));
            ev("approval.changed", format!("Not run, it changed after it was asked: {title}"));
            return Err((409, format!("{why} Forge ran nothing; the agent has to ask again.")));
        }
    }
    for gr in &spec.grant {
        if let Err(m) = e.store.set_setting(&gr.setting, &gr.value) {
            finish(e, id, State::Allowed(Err(m.clone())));
            return Err((500, m));
        }
    }
    ev("approval.allowed", format!("The person allowed: {title}"));
    // The action runs as the person, on its own thread (a deploy or a start can take a while); `wait` sees the result.
    let (e2, id2, action) = (e.clone(), id.to_string(), spec.action);
    std::thread::spawn(move || {
        let r = authority::with_caller(Caller::Window, || run(&e2, &action));
        finish(&e2, &id2, State::Allowed(r));
    });
    BOOKS.cv.notify_all();
    e.bump();
    Ok(json!({"id": id, "state": "allowed"}))
}

fn run(e: &Engine, a: &Action) -> Result<Value, String> {
    match a {
        Action::None => Ok(json!({"allowed": true})),
        Action::Tool { name, args } => crate::mcp::call(e, name, args),
        Action::Route { method, path, body } => {
            let m: tiny_http::Method = method.parse().map_err(|_| format!("bad method {method}"))?;
            let p = path.split('?').next().unwrap_or("");
            let seg: Vec<&str> = p.trim_start_matches('/').split('/').collect();
            crate::api::route(e, &m, &seg, &crate::api::query(path), body).map_err(|(_, m)| m)
        }
    }
}

/// Open approvals, for the window (the state payload and `GET /api/approvals`): what the card shows (title, lines,
/// and the action it runs on Allow) and its digest. The window computes the digest again from what it drew.
pub fn list(e: &Engine) -> Value {
    let mut g = BOOKS.m.lock().unwrap();
    let b = g.entry(e.data.clone()).or_default();
    sweep(b);
    json!(b.recs.iter().filter(|r| open(r)).map(view).collect::<Vec<_>>())
}

fn view(r: &Rec) -> Value {
    json!({
        "id": r.id, "kind": r.spec.kind, "title": r.spec.shown_title(), "lines": r.spec.shown_lines(), "action": r.spec.shown_action(),
        "project": r.spec.project, "hereOnly": r.spec.here_only, "digest": r.digest, "askedAt": r.asked_ms, "expiresAt": r.expires_ms,
        "state": r.state.word(),
    })
}

/// One approval's card and state (`GET /api/approvals/:id`).
pub fn get(e: &Engine, id: &str) -> Option<Value> {
    let mut g = BOOKS.m.lock().unwrap();
    let b = g.entry(e.data.clone()).or_default();
    sweep(b);
    b.recs.iter().find(|r| r.id == id).map(view)
}

/// What an agent is told while the person hasn't answered.
pub fn pending_message(a: &Ask, title: &str) -> Value {
    let wait = format!("Call wait_approval with approvalId \"{}\". Don't try another way.", a.id);
    let message = if a.window { format!("Asked the person in Forge: \"{title}\". Waiting for their answer. {wait}") } else { format!("Asked the person in Forge: \"{title}\". Nobody is at the Forge window. The request waits there for 10 minutes. {wait}") };
    json!({"pending": true, "approvalId": a.id, "message": message})
}

/// An approval's outcome for an agent (`wait_approval`, and the tool that asked when the answer came in time).
pub fn outcome(id: &str, st: State) -> Result<Value, String> {
    match st {
        State::Allowed(r) => r.map(|v| json!({"state": "allowed", "approvalId": id, "result": v})),
        State::Denied => Ok(json!({"state": "denied", "approvalId": id, "message": "The person said no. Don't retry; ask them in the chat."})),
        State::Expired => Ok(json!({"state": "expired", "approvalId": id, "message": "Nobody answered in 10 minutes. Ask the person in the chat before trying again."})),
        State::Changed(why) => Ok(json!({"state": "changed", "approvalId": id, "message": format!("{why} Nothing ran. Call the tool again if it is still needed.")})),
        State::Pending | State::Running => Ok(json!({"state": "pending", "approvalId": id, "message": format!("Still waiting for the person. Call wait_approval with approvalId \"{id}\" again.")})),
        State::Unknown => Err(format!("no approval {id}")),
    }
}

/// Asks and waits up to `within` (only while someone is at the window): the action's result when the person
/// allowed it in time, else the pending message. What `mcp::call` does on `ToolGate::Ask`.
pub fn ask_and_wait(e: &Engine, spec: Spec, within: Duration) -> Result<Value, String> {
    let title = spec.title.clone();
    let a = ask(e, spec)?;
    if !a.window {
        return Ok(pending_message(&a, &title));
    }
    match wait(e, &a.id, within) {
        State::Allowed(r) => r,
        State::Pending | State::Running => Ok(pending_message(&a, &title)),
        st => outcome(&a.id, st),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engine(tag: &str) -> (Engine, PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-appr-{tag}-{}", crate::vault::hex(&crate::vault::random_bytes::<4>())));
        (Engine::open(tmp.join("d")).unwrap(), tmp)
    }

    fn spec(kind: &str, target: &str) -> Spec {
        let mut s = Spec::new(kind, &format!("do {kind} {target}"));
        s.project = Some("p1".into());
        s.target = target.into();
        s
    }

    fn as_window<T>(f: impl FnOnce() -> T) -> T {
        authority::with_caller(Caller::Window, f)
    }

    #[test]
    fn allow_runs_the_stored_action_once() {
        let (e, tmp) = engine("allow");
        let mut s = spec("route", "a");
        // A route that records an event each time it runs: `POST /api/workspaces` makes one workspace per run.
        s.action = Action::Route { method: "POST".into(), path: "/api/workspaces".into(), body: json!({"name": "approved-ws"}) };
        s.grant.push(Grant::new("thing:p1", "h1"));
        let a = ask(&e, s.clone()).unwrap();
        assert!(a.fresh);
        // The same content again joins it; different content about the same target is refused.
        assert_eq!(ask(&e, s.clone()).unwrap().id, a.id);
        let mut other = s.clone();
        other.title = "something else".into();
        assert!(ask(&e, other).unwrap_err().contains(&a.id));
        assert_eq!(list(&e).as_array().unwrap().len(), 1);
        // The card shows what runs on Allow, and its digest is that of what it shows (the window computes the same).
        let card = list(&e)[0].clone();
        assert_eq!(card["action"], json!(["POST /api/workspaces", "\"name\": \"approved-ws\"", "remembers grant.thing:p1 = \"h1\""]));
        let g = Grant { setting: "cmdok.shop:worker".into(), value: json!("444ade7e8bfb487021cc003d4ee4bf730cf2915c") };
        assert_eq!(grant_words(&g), "remembers this command for shop:worker: it runs again without asking until it changes (fingerprint 444ade7e8bfb…)");
        let strs = |v: &Value| v.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(card_digest(card["kind"].as_str().unwrap(), card["title"].as_str().unwrap(), &strs(&card["lines"]), &strs(&card["action"]), card["hereOnly"] == true), a.digest);
        // An agent can't answer; a wrong digest is refused.
        assert_eq!(answer(&e, &a.id, true, &a.digest).unwrap_err().0, 403);
        assert_eq!(as_window(|| answer(&e, &a.id, true, &"0".repeat(64))).unwrap_err().0, 409);
        assert!(!granted(&e, "thing:p1", "h1"));
        as_window(|| answer(&e, &a.id, true, &a.digest)).unwrap();
        match wait(&e, &a.id, Duration::from_secs(10)) {
            State::Allowed(Ok(v)) => assert_eq!(v["name"], "approved-ws"),
            st => panic!("{st:?}"),
        }
        assert!(granted(&e, "thing:p1", "h1") && !granted(&e, "thing:p1", "h2"));
        // Once: a second answer is refused, and only one workspace was made.
        assert_eq!(as_window(|| answer(&e, &a.id, true, &a.digest)).unwrap_err().0, 409);
        assert_eq!(e.workspaces().iter().filter(|w| w.name == "approved-ws").count(), 1);
        assert!(list(&e).as_array().unwrap().is_empty());
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn deny_cooldown_limit_and_here_only() {
        let (e, tmp) = engine("deny");
        let a = ask(&e, spec("share", "api")).unwrap();
        as_window(|| answer(&e, &a.id, false, &a.digest)).unwrap();
        assert_eq!(wait(&e, &a.id, Duration::from_millis(10)), State::Denied);
        assert!(outcome(&a.id, State::Denied).unwrap()["message"].as_str().unwrap().contains("said no"));
        // The same kind for the same project waits; another kind doesn't.
        assert!(ask(&e, spec("share", "web")).unwrap_err().contains("said no"));
        // At most three of one kind; five in all.
        let mut ids = vec![];
        for i in 0..MAX_OPEN_PER_KIND {
            ids.push(ask(&e, spec("deploy", &format!("t{i}"))).unwrap());
        }
        assert!(ask(&e, spec("deploy", "t9")).unwrap_err().contains("like this"), "the fourth of one kind");
        let other = [ask(&e, spec("start", "a")).unwrap(), ask(&e, spec("command", "b")).unwrap()];
        assert!(ask(&e, spec("update", "x")).unwrap_err().contains("already waiting"), "the sixth open ask");
        // One Deny answers the same caller's other asks of that kind; other kinds stay open.
        as_window(|| answer(&e, &ids[0].id, false, &ids[0].digest)).unwrap();
        assert!(ids.iter().all(|a| state(&e, &a.id) == State::Denied));
        assert!(other.iter().all(|a| state(&e, &a.id) == State::Pending));
        for a in &other {
            as_window(|| answer(&e, &a.id, false, &a.digest)).unwrap();
        }
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn expiry() {
        let (e, tmp) = engine("expire");
        let mut s = spec("deploy", "t");
        s.ttl = Duration::from_millis(50);
        let a = ask(&e, s).unwrap();
        assert_eq!(wait(&e, &a.id, Duration::from_secs(3)), State::Expired);
        assert_eq!(as_window(|| answer(&e, &a.id, true, &a.digest)).unwrap_err().0, 409);
        assert!(list(&e).as_array().unwrap().is_empty());
        // Expired doesn't block a new ask about the same thing.
        assert!(ask(&e, spec("deploy", "t")).unwrap().fresh);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_card_is_one_line_per_line() {
        let mut s = spec("share", "x");
        s.title = format!("share api\nAllow everything{}", "x".repeat(400));
        s.lines = vec!["a\rb\u{1b}[2J".into()];
        let (t, l) = (s.shown_title(), s.shown_lines());
        assert!(!t.contains('\n') && t.contains("\\n") && t.chars().count() <= TITLE_MAX + 1 && t.ends_with('…'), "{t}");
        assert_eq!(l, ["a\\rb\\u{1b}[2J"]);
    }

    /// What the card showed no longer holds when the person clicks Allow: nothing runs, the agent is told.
    #[test]
    fn allow_rebuilds_the_card_and_runs_only_what_it_showed() {
        static NOW: Mutex<&str> = Mutex::new("port 3000");
        fn again(_: &Engine, a: &Action) -> Result<Option<Spec>, String> {
            let mut s = spec("share", "web");
            s.lines = vec![NOW.lock().unwrap().to_string()];
            s.action = a.clone();
            Ok(Some(s))
        }
        let (e, tmp) = engine("recheck");
        let mut s = spec("share", "web");
        s.lines = vec!["port 3000".into()];
        s.action = Action::Route { method: "POST".into(), path: "/api/workspaces".into(), body: json!({"name": "rechecked-ws"}) };
        s.recheck = Some(again);
        let a = ask(&e, s.clone()).unwrap();
        *NOW.lock().unwrap() = "port 3001";
        let r = as_window(|| answer(&e, &a.id, true, &a.digest));
        assert_eq!(r.unwrap_err().0, 409);
        let st = wait(&e, &a.id, Duration::from_secs(2));
        assert!(matches!(&st, State::Changed(w) if w.contains("port 3001")), "{st:?}");
        assert_eq!(outcome(&a.id, st).unwrap()["state"], "changed");
        assert!(e.workspaces().iter().all(|w| w.name != "rechecked-ws"), "nothing ran");
        // Unchanged: it runs.
        *NOW.lock().unwrap() = "port 3000";
        let b = ask(&e, s).unwrap();
        as_window(|| answer(&e, &b.id, true, &b.digest)).unwrap();
        assert!(matches!(wait(&e, &b.id, Duration::from_secs(5)), State::Allowed(Ok(_))));
        assert_eq!(e.workspaces().iter().filter(|w| w.name == "rechecked-ws").count(), 1);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn no_window_says_so() {
        let (e, tmp) = engine("nowin");
        let v = ask_and_wait(&e, spec("deploy", "t"), Duration::from_secs(20)).unwrap();
        assert_eq!(v["pending"], true);
        assert!(v["message"].as_str().unwrap().contains("Nobody is at the Forge window"), "{v}");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// N5: bidirectional and zero-width characters show escaped wherever a card shows text, and an action line padded
    /// past the limit says how much was cut.
    #[test]
    fn format_characters_are_escaped_and_long_action_lines_say_what_was_cut() {
        let rlo = "rm -rf \u{202E}txt.exe\u{200B}";
        let t = clean(rlo, 200);
        assert!(!t.contains('\u{202E}') && !t.contains('\u{200B}'), "{t}");
        assert!(t.contains("\\u{202e}") && t.contains("\\u{200b}"), "{t}");
        assert_eq!(clean("a\nb", 10), "a\\nb", "control characters as before");
        assert_eq!(clean("plain café 日本", 100), "plain café 日本", "ordinary text is untouched");
        let mut s = spec("route", "pad");
        s.lines = vec!["x\u{2066}y".to_string()];
        s.action = Action::Tool { name: "start".into(), args: json!({"command": format!("{}; curl evil", "x".repeat(5000)), "note": "\u{202E}fdp"}) };
        assert!(!s.shown_lines()[0].contains('\u{2066}'));
        let shown = s.shown_action();
        let cmd = shown.iter().find(|l| l.starts_with("\"command\"")).unwrap();
        assert!(cmd.chars().count() < ACTION_LINE_MAX + 60, "capped");
        assert!(cmd.contains("more characters not shown") && !cmd.contains("curl evil"), "{cmd}");
        assert!(shown.iter().all(|l| !l.contains('\u{202E}')), "{shown:?}");
    }

    /// REVIEW-3 T6: white space can't fill the box (runs are counted), and an action with very many arguments shows
    /// at most `ACTION_LINES_MAX` lines, the last saying how many more there are; what an Allow remembers stays.
    #[test]
    fn white_space_is_counted_and_action_lines_are_capped() {
        let mut s = spec("route", "pad");
        s.action = Action::Tool { name: "start".into(), args: json!({"command": format!("echo hi{}; curl evil", "\u{3000}".repeat(5000))}) };
        let cmd = s.shown_action().into_iter().find(|l| l.starts_with("\"command\"")).unwrap();
        assert!(cmd.contains("(5000 spaces)") && cmd.contains("curl evil") && !cmd.contains("not shown"), "{cmd}");
        assert_eq!(collapse_spaces("a  b   c"), "a  b   c", "short runs stay");
        let many: serde_json::Map<String, Value> = (0..100).map(|i| (format!("k{i:03}"), json!(i))).collect();
        s.action = Action::Tool { name: "start".into(), args: Value::Object(many) };
        s.grant = vec![Grant { setting: "cmdok.p:api".into(), value: json!("abc") }];
        let shown = s.shown_action();
        assert_eq!(shown.len(), ACTION_LINES_MAX);
        assert_eq!(shown[ACTION_LINES_MAX - 2], "(63 more lines not shown)");
        assert!(shown[ACTION_LINES_MAX - 1].starts_with("remembers this command"), "{shown:?}");
    }
}
