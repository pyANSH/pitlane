//! Local HTTP API on 127.0.0.1:7420: JSON for the native UI and CLI, `/api/mcp` for Claude Code.
//! Small worker pool over tiny_http (no async runtime). Guards: loopback only, Host must be localhost (DNS
//! rebinding), browsers' cross-site requests refused (Origin). Then who is calling (the window's credential, the
//! agent token, or nothing) and the route's class decide whether it runs: `authority` holds that table, deny by
//! default. An agent's start, restart and import go through the same gates as its MCP tools; what needs the person
//! becomes an approval (`approvals`).

use crate::authority::{self, Caller, Verdict};
#[cfg(test)]
use crate::authority::RouteClass;
use crate::engine::Engine;
use crate::logs::Level;
use crate::{approvals, mcp, ports};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;
use tiny_http::{Header, Method, Request, Response, Server};

pub const PORT: u16 = 7420;

pub fn serve(engine: Engine, port: u16, token: Option<String>) -> Result<(), String> {
    // An engine that just stopped (here, or inside WSL with mirrored networking) can hold the port for a few seconds.
    let end = std::time::Instant::now() + Duration::from_secs(10);
    let server = loop {
        match Server::http(("127.0.0.1", port)) {
            Ok(s) => break std::sync::Arc::new(s),
            Err(_) if std::time::Instant::now() < end => std::thread::sleep(Duration::from_millis(250)),
            Err(e) => return Err(format!("cannot listen on 127.0.0.1:{port}: {e}")),
        }
    };
    // Earlier versions' key file (made by the window): gone. The key now comes from the engine, new each start.
    let _ = std::fs::remove_file(engine.data.join("ui.key"));
    // 3.4.0's per-run window key: never written since 3.4.1 (the window signs with its own key), a leftover goes.
    let _ = std::fs::remove_file(engine.data.join(WINDOW_KEY_FILE));
    authority::issue_agent_token(&engine)?;
    engine.api_port.store(port, std::sync::atomic::Ordering::Relaxed);
    // The share proxy never forwards to the engine's real port, whatever number it is (L9).
    if !cfg!(test) {
        crate::ext::network::proxy::own_port(port);
    }
    let mut workers = vec![];
    // Each open project shell holds one worker in its long-poll read (spec 9.5).
    for _ in 0..20 {
        let s = server.clone();
        let e = engine.clone();
        let t = token.clone();
        workers.push(std::thread::spawn(move || {
            while let Ok(rq) = s.recv() {
                // A panic outside the route (already caught there) must not take this worker with it.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(&e, rq, port, t.as_deref())));
            }
        }));
    }
    for w in workers {
        let _ = w.join();
    }
    Ok(())
}

/// How many long polls (`?wait=`, `?since=`) callers other than the person may hold at once (L3): of the 20 workers,
/// the rest stay free for the window. Past it an agent's poll answers at once (it polls again).
const AGENT_LONG_POLLS: usize = 6;
static AGENT_POLLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A long poll's place while it waits; None: an agent past `AGENT_LONG_POLLS` (it answers at once). The person always
/// gets one.
pub(crate) struct PollSlot(Option<&'static std::sync::atomic::AtomicUsize>);

impl Drop for PollSlot {
    fn drop(&mut self) {
        if let Some(c) = self.0 {
            c.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

pub(crate) fn long_poll_slot() -> Option<PollSlot> {
    poll_slot_in(&AGENT_POLLS, AGENT_LONG_POLLS)
}

fn poll_slot_in(count: &'static std::sync::atomic::AtomicUsize, max: usize) -> Option<PollSlot> {
    use std::sync::atomic::Ordering::SeqCst;
    if authority::is_person() {
        return Some(PollSlot(None));
    }
    count.try_update(SeqCst, SeqCst, |n| (n < max).then_some(n + 1)).ok().map(|_| PollSlot(Some(count)))
}

/// A panic's message (`panic!("..")` / `.unwrap()` text), for the 500 answer.
pub(crate) fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "a panic".into())
}

/// The header the window sends its key in (on every request: it is also how the engine knows a window is open).
pub const WINDOW_KEY_HEADER: &str = "X-Forge-Window";
/// A window that sent nothing for this long is gone (its state long-poll comes back at least every 25 s).
const WINDOW_GONE: Duration = Duration::from_secs(45);

/// Whether a window is open (it signed a request lately) and whether it said goodbye. The window proves itself with
/// its own signing key (`windowid`); the per-run `window.key` file of 3.3.x/3.4.0 is gone since 3.4.1.
#[derive(Default)]
pub struct WindowHold {
    /// Tests only (`test_window_here`): a plain key that counts as the window's.
    key: Option<String>,
    pub(crate) seen: Option<std::time::Instant>,
    pub(crate) released: bool,
    /// When another program held the controls while no window was open (ms), for `GET /api/window`'s notice: set when
    /// the window restarted an engine with no pin that another program had started (`windowid`, REVIEW-2 N4).
    pub(crate) taken: Option<i64>,
}

thread_local! {
    /// More of a refusal than its sentence (`blockers`), for the body of the error answer this worker sends next.
    static ERR_EXTRA: std::cell::RefCell<Option<Value>> = const { std::cell::RefCell::new(None) };
}

/// The request being served came from the person (this computer's window, or a paired computer with `full`), not
/// from another program on this computer. A thin wrapper over `authority::is_person` for the call sites that
/// existed before the authority table.
pub fn is_window_request() -> bool {
    authority::is_person()
}

/// A refusal whose answer carries more than its sentence: the fields of `extra` (an object, e.g. `{"blockers": [...]}`)
/// go into the error body next to `error`. Only what the caller may already read in the sentence (names only).
pub fn refuse_with(code: u16, msg: String, extra: Value) -> (u16, String) {
    ERR_EXTRA.with(|x| *x.borrow_mut() = extra.is_object().then_some(extra));
    (code, msg)
}

/// The error body of a refusal: `{"error": msg}` plus what `refuse_with` added during this request.
fn error_body(msg: &str, extra: Option<Value>) -> Value {
    let mut b = json!({"error": msg});
    if let Some(Value::Object(m)) = extra {
        for (k, v) in m {
            if k != "error" {
                b[k] = v;
            }
        }
    }
    b
}

/// Debug builds only: scripted runs (two engines, the CLI) share a fixed window key.
fn test_key() -> Option<String> {
    #[cfg(debug_assertions)]
    if let Ok(k) = std::env::var("FORGE_TEST_WINDOW_KEY")
        && k.len() >= 16
    {
        return Some(k);
    }
    None
}

/// Whether a plain (unsigned) `key` is the window's: a debug build's fixed scripted-run key (`FORGE_TEST_WINDOW_KEY`)
/// or the key a test set (`test_window_here`). A release build never sets either, so only signatures count there.
pub fn window_accept(e: &Engine, key: &str) -> bool {
    if key.len() < 16 || key.len() > 128 {
        return false;
    }
    let mut g = e.window.lock().unwrap();
    let ok = test_key().is_some_and(|k| crate::vault::same_secret(&k, key)) || g.key.as_deref().is_some_and(|h| crate::vault::same_secret(h, key));
    if ok {
        g.seen = Some(std::time::Instant::now());
        g.released = false;
    }
    ok
}

/// 3.4.0's per-run window key file: no longer written; a leftover one is removed at start.
pub const WINDOW_KEY_FILE: &str = "window.key";

/// An owner-only file, replaced in one step (L5): a new 0600 file beside it (Windows: the user only, before the bytes
/// go in) is written, synced and renamed over the old one, so a crash leaves the old file or the new one, never
/// neither; a link at `path` is replaced, never followed (`vault::write_private`).
pub(crate) fn write_owner_only(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::vault::write_private(path, bytes).map_err(std::io::Error::other)
}

/// A Forge window is open on this computer (it asked something in the last 45 s).
pub fn window_present(e: &Engine) -> bool {
    let g = e.window.lock().unwrap();
    !g.released && g.seen.is_some_and(|t| t.elapsed() < WINDOW_GONE)
}


/// Tests: `f` runs as a request from the window (the person).
#[cfg(test)]
pub fn as_window<T>(f: impl FnOnce() -> T) -> T {
    authority::with_caller(Caller::Window, f)
}

fn header(rq: &Request, name: &str) -> Option<String> {
    rq.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name)).map(|h| h.value.as_str().to_string())
}

fn respond(rq: Request, status: u16, body: &Value) {
    let ct = Header::from_bytes("Content-Type", "application/json").unwrap();
    let _ = rq.respond(Response::from_string(body.to_string()).with_status_code(status).with_header(ct));
}

pub(crate) fn query(url: &str) -> BTreeMap<String, String> {
    let q = url.split_once('?').map(|x| x.1).unwrap_or("");
    q.split('&')
        .filter_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (!k.is_empty()).then(|| (decode(k), decode(v)))
        })
        .collect()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                if let Ok(x) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    out.push(x);
                    i += 2;
                } else {
                    out.push(b'%');
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// How long an agent's request that needs the person waits for their click before it answers "pending".
pub const ASK_WAIT: Duration = Duration::from_secs(20);

/// What the engine knows of a request before it routes it: for the window's credential (which covers the method,
/// the path with its query and the body). The fields beyond `window` are for P2's signature check.
#[allow(dead_code)]
pub struct Parts<'a> {
    pub method: &'a Method,
    pub url: &'a str,
    pub window: Option<&'a str>,
    pub body: &'a [u8],
}

/// The window's credential is valid for this request: a signature by the pinned window (`windowid`).
fn window_verified(e: &Engine, p: &Parts) -> bool {
    crate::windowid::verify_request(e, p)
}

/// The body as the routes see it: sealed bodies of what the person typed are opened (`windowid`).
fn open_body(e: &Engine, b: Value) -> Result<Value, String> {
    crate::windowid::open_body(e, b)
}

/// Who sent the request: the window's credential, else the agent token (a setup run's own token names its run),
/// else nobody. Enforcement off (`authority::REQUIRE_TOKEN`), nobody counts as an agent, unless `FORGE_TOKEN` is set
/// (`token`), which always had to be sent.
fn identify(e: &Engine, rq: &Request, p: &Parts, token: Option<&str>) -> Caller {
    if window_verified(e, p) {
        return Caller::Window;
    }
    let bearer = header(rq, "Authorization").and_then(|h| h.strip_prefix("Bearer ").map(|x| x.trim().to_string()));
    let named = bearer.as_deref().and_then(|t| authority::token_caller(e, t, token));
    let c = match named {
        Some(c) => c,
        None if bearer.is_some() || token.is_some() || authority::enforcing(e) => Caller::Nobody,
        None => Caller::agent(),
    };
    // A setup run's session names its run in a header too: it can only narrow what the token allows.
    match (c, header(rq, "X-Forge-Setup-Run").filter(|r| !r.is_empty())) {
        (Caller::Agent { setup_run: None }, Some(run)) => Caller::Agent { setup_run: Some(run) },
        (c, _) => c,
    }
}

/// A route reached only because enforcement is off (`authority::REQUIRE_TOKEN`): said once per route and caller kind.
fn observed(c: &Caller, m: &Method, seg: &[&str]) {
    static SEEN: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let _ = c;
    let who = "an agent";
    let k = format!("{who} {m} /{}", seg.join("/"));
    if SEEN.lock().unwrap().insert(k.clone()) {
        eprintln!("[forge] observe: {k} (allowed while the authority table is not enforced)");
    }
}

fn handle(e: &Engine, mut rq: Request, port: u16, token: Option<&str>) {
    // Guards first.
    let host = header(&rq, "Host").unwrap_or_default();
    let host_ok = [format!("127.0.0.1:{port}"), format!("localhost:{port}"), format!("[::1]:{port}")].contains(&host);
    if !host_ok {
        return respond(rq, 403, &json!({"error": "bad host"}));
    }
    // Browsers: only Forge's own origin (never `null`, never a look-alike such as http://localhost.evil.com).
    if let Some(o) = header(&rq, "Origin")
        && !origin_ok(&o, port)
    {
        return respond(rq, 403, &json!({"error": "cross-site request refused"}));
    }
    // A body must say it's JSON: a page's `text/plain` or form POST (no preflight) is refused before it's read.
    let writes = !matches!(rq.method(), Method::Get | Method::Head | Method::Options);
    let has_body = rq.body_length().map_or(header(&rq, "Transfer-Encoding").is_some(), |n| n > 0);
    if writes && has_body && !header(&rq, "Content-Type").is_some_and(|c| c.to_ascii_lowercase().starts_with("application/json")) {
        return respond(rq, 415, &json!({"error": "send JSON (Content-Type: application/json)"}));
    }
    let url = rq.url().to_string();
    let path = url.split('?').next().unwrap_or("").to_string();
    let method = rq.method().clone();
    let q = query(&url);
    // One spelling per route: the class, the gates and the route all read the same segments (REVIEW-1 M5).
    let Some(seg) = segments(&path) else {
        return respond(rq, 400, &json!({"error": "a path must be one slash per segment, with no empty, dot or encoded-slash segments"}));
    };
    let mut raw = vec![];
    let _ = rq.as_reader().take(8 << 20).read_to_end(&mut raw);
    let wh = header(&rq, WINDOW_KEY_HEADER);
    let caller = identify(e, &rq, &Parts { method: &method, url: &url, window: wh.as_deref(), body: &raw }, token);
    // The engine's proof and enrolment answer before the table (they check what they need themselves).
    if crate::windowid::open_route(&method, &seg) {
        let (code, v) = crate::windowid::route(e, &method, &seg, &raw, &caller, wh.as_deref());
        return respond(rq, code, &v);
    }
    let class = authority::route_class(&method, &seg, &q);
    match authority::admit(e, &caller, class, &method, &seg) {
        Verdict::Pass => {}
        Verdict::Observed => observed(&caller, &method, &seg),
        // The CLI's own person verbs (`forge update add`, `forge update now`) become an approval in the window.
        Verdict::Refuse(403, _) if matches!(caller, Caller::Agent { setup_run: None }) && let Some(sp) = authority::askable_route(&method, &seg, &json_or_empty(&raw)) => {
            return answer_ask(rq, e, sp, &method, &url, json_or_empty(&raw));
        }
        // A window signature refused only for its time (WSL's clock lags after sleep): the window says hello again.
        Verdict::Refuse(401, msg) if crate::windowid::clock_off(wh.as_deref()) => return respond(rq, 401, &json!({"error": msg, "code": "clock"})),
        Verdict::Refuse(code, msg) => return respond(rq, code, &json!({"error": msg, "window": code == 403})),
    }
    // The window's own routes: leaving, input, whether it holds the controls.
    if let ["api", "window", ..] = seg.as_slice() {
        let (code, v) = crate::windowid::route(e, &method, &seg, &raw, &caller, wh.as_deref());
        return respond(rq, code, &v);
    }
    // A body that isn't JSON is refused, never read as `{}` (a route would run with its defaults).
    let body: Value = if String::from_utf8_lossy(&raw).trim().is_empty() {
        json!({})
    } else {
        match serde_json::from_slice(&raw) {
            Ok(v) => v,
            Err(x) => return respond(rq, 400, &json!({"error": format!("the body is not valid JSON: {x}")})),
        }
    };
    let body = match open_body(e, body) {
        Ok(b) => b,
        Err(m) => return respond(rq, 400, &json!({"error": m})),
    };
    let is_mcp = seg == ["api", "mcp"];
    if !is_mcp {
        e.touch_client();
    }
    // MCP is an agent's channel whoever sends it: the window's credential doesn't make its tools the person's.
    let caller = if is_mcp && caller == Caller::Window { Caller::agent() } else { caller };
    // An agent's start, restart and import go through the gates its MCP tools have.
    if let Caller::Agent { setup_run: None } = caller
        && let Some((tool, args)) = authority::route_tool(&method, &seg, &body)
    {
        match authority::tool_gate(e, tool, &args) {
            authority::ToolGate::Free => {}
            authority::ToolGate::Refuse(m) => return respond(rq, 403, &json!({"error": m})),
            authority::ToolGate::Ask(sp) => return answer_ask(rq, e, *sp, &method, &url, body),
        }
    }
    ERR_EXTRA.with(|x| *x.borrow_mut() = None);
    let setup_run = match &caller {
        Caller::Agent { setup_run } => setup_run.clone(),
        _ => None,
    };
    // A bug in one route answers 500 with what went wrong instead of dropping the connection ("Peer disconnected").
    let res: Result<Value, (u16, String)> = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| authority::with_caller(caller, || if is_mcp && method == Method::Post && setup_run.is_some() { Ok(mcp_batch(e, &body, setup_run.as_deref())) } else { route(e, &method, &seg, &q, &body) }))).unwrap_or_else(|p| Err((500, format!("Forge hit a bug answering /{}: {}", seg.join("/"), panic_text(&*p)))));
    let extra = ERR_EXTRA.with(|x| x.borrow_mut().take());
    match res {
        Ok(v) if is_mcp && v.is_null() => {
            let _ = rq.respond(Response::empty(202));
        }
        Ok(v) => respond(rq, 200, &v),
        Err((code, m)) => respond(rq, code, &error_body(&m, extra)),
    }
}

/// The path's segments, or None for a spelling that could read as another route: not exactly one leading slash, an
/// empty segment (`//api/mcp`, `/api//mcp`, a trailing slash), `.` or `..` (plain or encoded), a backslash, or an
/// encoded NUL. Segments are never decoded before routing, so an encoded slash stays inside its segment (the window
/// encodes ids that hold one); matching stays case-sensitive (`/API/mcp` is no route at all).
fn segments(path: &str) -> Option<Vec<&str>> {
    let rest = path.strip_prefix('/')?;
    let seg: Vec<&str> = rest.split('/').collect();
    let lower = path.to_ascii_lowercase();
    let bad = seg.iter().any(|s| s.is_empty() || *s == "." || *s == ".." || s.contains('\\')) || ["%2e", "%00"].iter().any(|x| lower.contains(x));
    (!bad).then_some(seg)
}

fn json_or_empty(raw: &[u8]) -> Value {
    serde_json::from_slice(raw).unwrap_or(json!({}))
}

/// An agent's HTTP request that needs the person: the engine keeps the exact request and asks; the answer is the
/// request's own when the person clicks within `ASK_WAIT`, else 202 with the approval to wait for.
fn answer_ask(rq: Request, e: &Engine, mut sp: approvals::Spec, m: &Method, url: &str, body: Value) {
    sp.action = approvals::Action::Route { method: m.to_string(), path: url.to_string(), body };
    match approvals::ask_and_wait(e, sp, ASK_WAIT) {
        Ok(v) if v["pending"] == true => respond(rq, 202, &v),
        Ok(v) => respond(rq, 200, &v),
        Err(m) => respond(rq, 409, &json!({"error": m})),
    }
}

/// An address `open` may hand to the desktop: http or https only.
fn web_url(u: &str) -> bool {
    let l = u.trim().to_ascii_lowercase();
    (l.starts_with("http://") || l.starts_with("https://")) && !u.chars().any(|c| c.is_control() || c == '"')
}

/// Exactly Forge's own origin on this port.
pub fn origin_ok(o: &str, port: u16) -> bool {
    [format!("http://127.0.0.1:{port}"), format!("http://localhost:{port}"), format!("http://[::1]:{port}")].iter().any(|x| x == o)
}

/// One JSON-RPC message or a batch; `setup_run`: the session belongs to that setup run.
fn mcp_batch(e: &Engine, b: &Value, setup_run: Option<&str>) -> Value {
    if let Some(arr) = b.as_array() {
        let out: Vec<Value> = arr.iter().filter_map(|x| mcp::handle_as(e, x, setup_run)).collect();
        return if out.is_empty() { Value::Null } else { json!(out) };
    }
    mcp::handle_as(e, b, setup_run).unwrap_or(Value::Null)
}

/// The live state, built now. `version` is read first: a change while it is built brings the poller straight back.
fn state_now(e: &Engine) -> Value {
    // Before the version: what the pruning removes is in this state, not the next.
    prune_stale(e, crate::logs::now_ms() as i64);
    let version = e.version();
    let pending = e.pending_secrets();
    json!({
        "version": version,
        "projects": e.views(),
        "resources": e.store.resources(None),
        "edges": e.store.edges(None),
        "links": e.store.links(),
        "groups": crate::ext::envplus::family::groups_view(e),
        "pendingSecret": pending.first(),
        "pendingSecrets": pending,
        "agentSetup": crate::ext::setup::agentsetup::summary(e),
        "workspaces": e.workspaces(),
        "activeWorkspace": e.active_workspace().map(|w| w.id),
        "found": crate::bring::found_count(e),
        "bring": crate::bring::current_job(e).filter(|j| !j.undone).map(|j| json!({"id": j.id, "done": j.done, "finished": j.finished, "summary": crate::bring::summary(&j)})),
        "bringNotice": e.store.setting("bringNotice"),
        "scanning": crate::bring::scan_view(e).is_some_and(|v| v.running),
        "envFileAsks": crate::ext::envplus::files::asks(e),
        "envFilesInFolders": crate::ext::envplus::files::in_folders_count(e),
        "envFilesOnlyInVault": crate::ext::envplus::files::only_in_vault_counts(e),
        "envFileNotice": e.store.setting("envFileNotice"),
        "update": crate::update::view_from_window(e),
        "approvals": approvals::list(e),
        // The engine's own zone (it may run in WSL or elsewhere): the window can show times in it.
        "clock": clock_view(),
    })
}

/// The engine computer's zone now: `{offset: seconds east of UTC, zone: "IST", label: "IST (UTC+05:30)"}`.
pub fn clock_view() -> Value {
    let z = crate::tz::local_now();
    json!({"offset": z.offset, "zone": z.name, "label": z.label()})
}

/// How often reading the state prunes stale asks.
const PRUNE_EVERY_MS: i64 = 5 * 60_000;
/// When each engine (its data folder) last pruned.
static PRUNED: std::sync::Mutex<BTreeMap<std::path::PathBuf, i64>> = std::sync::Mutex::new(BTreeMap::new());

/// Stale asks (values to type, files to put back) leave the list: at most once per `PRUNE_EVERY_MS` per engine.
/// Called where the state is built.
fn prune_stale(e: &Engine, now: i64) {
    {
        let mut g = PRUNED.lock().unwrap();
        let last = g.entry(e.data.clone()).or_insert(i64::MIN);
        if now.saturating_sub(*last) < PRUNE_EVERY_MS {
            return;
        }
        *last = now;
    }
    let keys = e.prune_secret_asks(now);
    let files = crate::ext::envplus::files::prune_asks(e, now);
    if keys + files > 0 {
        e.store.add_event("needs.pruned", None, None, &format!("{keys} old key asks and {files} old file asks left the list"));
    }
}

/// A built state is reused for the same version this long (every long poll wakes on one change: one build serves
/// them all). Past it a poll that timed out builds again, so what changes without a `bump` still shows.
const STATE_FRESH: Duration = Duration::from_secs(2);
/// A burst of changes rebuilds the state at most this often; the first change after a quiet moment is built at once.
const STATE_GAP: Duration = Duration::from_millis(300);

struct StateCache {
    version: u64,
    at: std::time::Instant,
    body: std::sync::Arc<Value>,
}

/// What a state request does with the last build: use it, wait a moment before building, or build now.
#[derive(Debug, PartialEq)]
enum StatePlan {
    Reuse,
    Build(Duration),
}

fn state_plan(cached: Option<(u64, Duration)>, version: u64, reuse: bool) -> StatePlan {
    match cached {
        Some((v, age)) if reuse && v == version && age < STATE_FRESH => StatePlan::Reuse,
        Some((v, age)) if reuse && v != version => StatePlan::Build(STATE_GAP.saturating_sub(age)),
        _ => StatePlan::Build(Duration::ZERO),
    }
}

/// The live state for a request. `reuse`: a long poll, which takes the last build when it is of this version and
/// waits out `STATE_GAP` before building another. One build at a time per engine (the others wait for it and use it).
fn state_shared(e: &Engine, reuse: bool) -> Value {
    type Slot = std::sync::Arc<std::sync::Mutex<Option<StateCache>>>;
    static CACHES: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, Slot>>> = std::sync::OnceLock::new();
    if !reuse {
        return state_now(e);
    }
    let slot: Slot = CACHES.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner()).entry(e.data.clone()).or_default().clone();
    let mut g = slot.lock().unwrap_or_else(|p| p.into_inner());
    match state_plan(g.as_ref().map(|c| (c.version, c.at.elapsed())), e.version(), reuse) {
        StatePlan::Reuse => return Value::clone(&g.as_ref().unwrap().body),
        // Held through the pause on purpose: everyone woken by the same burst waits here and shares the one build.
        StatePlan::Build(pause) => std::thread::sleep(pause),
    }
    let body = state_now(e);
    *g = Some(StateCache { version: body["version"].as_u64().unwrap_or(0), at: std::time::Instant::now(), body: std::sync::Arc::new(body.clone()) });
    body
}

fn bad(m: String) -> (u16, String) {
    (400, m)
}

/// The family routes of a group (`PUT /api/groups/:id`, `.../places...`, `.../switch`).
fn family_route(m: &Method, seg: &[&str]) -> bool {
    use Method::*;
    matches!((m, seg), (Put, ["api", "groups", _]) | (Get | Post, ["api", "groups", _, "places"]) | (Put | Delete, ["api", "groups", _, "places", _]) | (Post, ["api", "groups", _, "places", _, "fill"]) | (Post, ["api", "groups", _, "switch"]))
}

pub(crate) fn route(e: &Engine, m: &Method, seg: &[&str], q: &BTreeMap<String, String>, b: &Value) -> Result<Value, (u16, String)> {
    // A route of a package that is not installed is not there (its own routes and core ones it owns: /api/containers).
    if let Some(x) = crate::packages::refuse_route(e, m, seg) {
        return Err(x);
    }
    let s = |k: &str| b.get(k).and_then(|v| v.as_str()).filter(|x| !x.is_empty());
    use Method::*;
    match (m, seg) {
        (Get, ["api", "health"]) => Ok(json!({"ok": true, "version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(), "os": crate::platform::OS})),
        // The setup run comes from the caller, never from how the request reached here (REVIEW-1 M5).
        (Post, ["api", "mcp"]) => Ok(mcp_batch(e, b, if let Caller::Agent { setup_run } = authority::caller() { setup_run } else { None }.as_deref())),
        (Get, ["api", "mcp"]) => Err((405, "use POST".into())),

        // Approvals: the open ones (the window's cards), one (`?wait=<s>` waits up to 50 s for its answer), and the
        // person's answer `{allow, digest}` (only the person; `approvals::answer` checks again).
        (Get, ["api", "approvals"]) => Ok(approvals::list(e)),
        (Get, ["api", "approvals", id]) => {
            let secs = q.get("wait").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0).min(50);
            if secs > 0
                && let Some(_slot) = long_poll_slot()
            {
                approvals::wait(e, id, Duration::from_secs(secs));
            }
            let card = approvals::get(e, id).ok_or_else(|| (404, format!("no approval {id}")))?;
            let mut out = approvals::outcome(id, approvals::state(e, id)).map_err(|m| (404, m))?;
            out["approval"] = card;
            Ok(out)
        }
        (Post, ["api", "approvals", id]) => approvals::answer(e, id, b.get("allow").and_then(|v| v.as_bool()) == Some(true), s("digest").unwrap_or("")),

        // Live state: the UI polls with ?since=<version>; returns when something changed (or after 25 s).
        (Get, ["api", "state"]) => {
            let since: u64 = q.get("since").and_then(|v| v.parse().ok()).unwrap_or(0);
            let slot = if since > 0 { long_poll_slot() } else { None };
            if slot.is_some() {
                e.wait_change(since, Duration::from_secs(25));
            }
            drop(slot);
            // A plain read (no `since`) is always built now; the long polls share one build per change.
            Ok(state_shared(e, since > 0))
        }
        (Get, ["api", "settings"]) => Ok(e.settings()),
        (Get, ["api", "projects", "all"]) => Ok(json!(e.store.projects().into_iter().map(|p| json!({"envs": crate::ext::envplus::env_choices(e, &p), "id": p.id, "name": p.name, "path": p.path})).collect::<Vec<_>>())),
        (Get, ["api", "workspaces"]) => Ok(json!({"workspaces": e.workspaces(), "active": e.active_workspace().map(|w| w.id)})),
        (Post, ["api", "workspaces"]) => {
            let mut w: crate::workspace::Workspace = serde_json::from_value(b.clone()).map_err(|x| bad(x.to_string()))?;
            w.id.clear();
            e.save_workspace(w).map(|w| json!(w)).map_err(bad)
        }
        (Put, ["api", "workspaces", id]) => {
            let mut w: crate::workspace::Workspace = serde_json::from_value(b.clone()).map_err(|x| bad(x.to_string()))?;
            e.workspace(id).ok_or_else(|| (404, format!("no workspace `{id}`")))?;
            w.id = id.to_string();
            e.save_workspace(w).map(|w| json!(w)).map_err(bad)
        }
        (Delete, ["api", "workspaces", id]) => e.delete_workspace(id).map(|_| json!({"ok": true})).map_err(bad),
        (Post, ["api", "workspaces", "activate"]) => e.set_active_workspace(s("id")).map(|_| json!({"ok": true})).map_err(bad),
        (Post, ["api", "workspaces", id, "apply-git"]) => e.apply_workspace_git(id).map_err(bad),
        (Patch, ["api", "settings"]) => e.patch_settings(b).map(|_| e.settings()).map_err(bad),

        (Post, ["api", "projects"]) => e.add_project(s("path").ok_or(bad("path required".into()))?).map(|p| json!(p)).map_err(bad),
        (Delete, ["api", "projects", id]) => {
            let flag = |k: &str| q.get(k).is_some_and(|v| v == "1");
            // A worktree instance goes through its own removal (database kept and listed), from the window only.
            if crate::instances::get(e, id).is_some() {
                if !is_window_request() {
                    return Err((403, "Removing a worktree instance is the person's, in the Forge window.".into()));
                }
                if flag("dropDatabases") {
                    return Err((409, "This is a worktree instance: drop its database from its Remove dialog (type its name there).".into()));
                }
                return crate::instances::remove(e, id, crate::instances::RemoveOpts::default()).map(|v| json!({"ok": true, "instance": v}));
            }
            let env_files = if flag("restoreEnvFiles") {
                crate::engine::EnvFiles::Restore
            } else if flag("keepEnvFiles") {
                crate::engine::EnvFiles::Keep
            } else {
                crate::engine::EnvFiles::Refuse
            };
            e.remove_project_with(id, flag("dropDatabases"), env_files).map(|_| json!({"ok": true}))
        }
        (Post, ["api", "projects", id, "rescout"]) => e.rescout(id).map_err(bad),
        // Blocked: 400 with the sentence and the same `blockers` the status record has (the window's live answer may
        // name more than the stored record: `instances::public_record`).
        (Post, ["api", "projects", id, "start"]) => e.start_full(id, s("service"), s("environment"), crate::engine::StartOpts::from_json(b)).map(|r| json!({"started": r.started, "ran": r.ran})).map_err(|x| {
            if x.blockers.is_empty() { bad(x.message) } else { refuse_with(400, x.message, json!({"blockers": x.blockers})) }
        }),
        // Switch environment: `{environment, force?, confirm?, select?}` (confirm: production, from the window only).
        // `select`: nothing runs -> only picked for the next start (`selected: true`); something runs -> a real switch.
        (Post, ["api", "projects", id, "environment"]) => match s("environment") {
            None => Err(bad("`environment` is required".into())),
            Some(env) => {
                let on = |k: &str| b.get(k).and_then(|v| v.as_bool()) == Some(true);
                let opts = crate::engine::StartOpts::from_json(b);
                match if on("select") { e.select_env(id, env, opts).map_err(bad)? } else { None } {
                    Some(v) => Ok(v),
                    None if on("async") => e.switch_env_async(id, env, opts).map_err(bad),
                    None => e.switch_env(id, env, opts).map_err(bad),
                }
            }
        },
        (Get, ["api", "projects", id, "environment", "status"]) => e.project(id).map(|p| e.progress(&p.id)).map_err(|x| (404, x)),
        // Run a local environment's setup steps now (after a database copy): `{environment?}` -> `{ran, hooks,
        // environment, sentence}`; progress in `.../environment/status` (kind `hooks`). Refused (409, with `blockers`
        // when that is what stops it): not local, services running, a copy running, a start's blockers, no hooks. No MCP
        // tool (an agent's start runs them already).
        (Post, ["api", "projects", id, "environment", "hooks"]) => {
            e.run_hooks_now(id, s("environment")).map_err(|x| if x.blockers.is_empty() { (409, x.message) } else { refuse_with(409, x.message, json!({"blockers": x.blockers})) })
        }
        (Post, ["api", "projects", "stop-all"]) => Ok(e.stop_all()),
        (Post, ["api", "projects", id, "stop"]) => e.stop(id, s("service")).map(|_| json!({"ok": true})).map_err(bad),
        // Restart: the report (start's and switch's shape). Blocked or failed: an error with the sentence, as before;
        // the blockers are in GET .../environment/status (`result.blockers`), as for a start.
        (Post, ["api", "projects", id, "restart"]) => match e.restart_full(id, s("service"), crate::engine::StartOpts::from_json(b)).map_err(bad)? {
            v if v["error"].is_string() => Err(refuse_with(400, v["error"].as_str().unwrap_or_default().to_string(), json!({"blockers": v["blockers"].clone(), "note": v["note"].clone()}))),
            v => Ok(v),
        },
        (Get, ["api", "projects", id, "requirements"]) => e.requirements(id).map_err(bad),
        (Post, ["api", "projects", id, "services"]) => e
            .add_service(id, s("name").unwrap_or("app"), s("command").unwrap_or(""), s("cwd").unwrap_or("."), b.get("port").and_then(|v| v.as_u64()).map(|p| p as u16))
            .map(|x| json!(x))
            .map_err(bad),
        (Patch, ["api", "projects", id, "services", svc]) => e.update_service(id, svc, b).map(|x| json!(x)).map_err(bad),
        (Delete, ["api", "projects", id, "services", svc]) => {
            e.sup.stop(id, svc);
            e.store.delete_service(&format!("{id}:{svc}")).map_err(bad)?;
            e.bump();
            Ok(json!({"ok": true}))
        }
        // Raw for the window; redacted for every other caller.
        (Get, ["api", "projects", id, "diagnose", svc]) => e.diagnose(id, svc).map(|v| if authority::is_person_here() { v } else { mcp::redact_value(v, &crate::redact::known_secrets(e)) }).map_err(bad),
        (Post, ["api", "projects", id, "open"]) => {
            let p = e.project(id).map_err(bad)?;
            let dir = std::path::PathBuf::from(&p.path);
            let r = match s("what").unwrap_or("editor") {
                // One file of the project (by its path inside it, never outside), at a line for editors that take one.
                // The person at this computer's window only (the code page): a file chosen by an agent or a paired
                // computer is not opened on this desktop (REVIEW-3 T1).
                "editor" if s("file").is_some() && !authority::is_person_here() => return Err((403, authority::PERSON_ONLY.into())),
                "editor" if s("file").is_some() => {
                    let rel = s("file").unwrap_or("");
                    // The path that passed the check is the one handed over (T9), never `dir.join(rel)` again.
                    let target = (!rel.is_empty() && !std::path::Path::new(rel).is_absolute())
                        .then(|| dir.join(rel).canonicalize().ok().zip(dir.canonicalize().ok()))
                        .flatten()
                        .and_then(|(t, d)| t.starts_with(&d).then_some(t));
                    let Some(target) = target else {
                        return Err(bad("that file is not in the project".into()));
                    };
                    let editor = e.store.setting("editor").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "zed".into());
                    let line = b.get("line").and_then(|v| v.as_u64()).filter(|n| *n > 0);
                    let arg = match line {
                        Some(n) if matches!(editor.as_str(), "zed" | "zeditor" | "subl") => std::path::PathBuf::from(format!("{}:{n}", target.display())),
                        _ => target,
                    };
                    crate::platform::open_file_in_editor(&editor, &arg)
                }
                // The project folder in the editor (the CLI's `forge open`): a plain folder now, and no editor is an
                // error, never the OS opener (REVIEW-4 V2).
                "editor" => crate::platform::open_in_editor(e.store.setting("editor").and_then(|v| v.as_str().map(String::from)).as_deref().unwrap_or("zed"), &dir),
                // A terminal is a shell: the person's.
                "terminal" if !authority::is_person() => return Err((403, authority::PERSON_ONLY.into())),
                "terminal" => crate::platform::open_terminal(&dir),
                // The file manager runs a path's default action: the person at this computer's window only, and only
                // a plain folder (REVIEW-4 V2).
                "folder" if !authority::is_person_here() => return Err((403, authority::PERSON_ONLY.into())),
                "folder" => crate::platform::open_folder(&dir),
                // Web pages only: never a file, a program or another scheme handed to the desktop.
                "url" => match s("url").filter(|u| web_url(u)) {
                    Some(u) => crate::platform::open(u),
                    None => return Err(bad("only http:// and https:// addresses open".into())),
                },
                w => return Err(bad(format!("can't open {w}"))),
            };
            r.map(|_| json!({"ok": true})).map_err(|x| bad(x.to_string()))
        }
        (Put, ["api", "projects", id, "group"]) => e.store.update_project_field(id, "group_id", s("groupId")).map(|_| { e.bump(); json!({"ok": true}) }).map_err(bad),

        // env: names only out; values only in
        (Get, ["api", "projects", id, "env"]) => {
            let p = e.project(id).map_err(bad)?;
            // A worktree instance's own values live in `instance:<id>`.
            let owner = e.vault_owner(&p.id);
            let env = q.get("env").map(String::as_str).unwrap_or("dev");
            // The project's own environments (the switcher's list), not the built-in trio every project gets.
            Ok(json!({"env": env, "envs": crate::ext::envplus::layers::env_slugs(e, &p), "names": e.vault.names(&owner, env).map_err(bad)?}))
        }
        // The names (and lengths) a project has in an environment, never values; a worktree instance's effective
        // names with where each comes from (the `env_names` tool's answer, without being an MCP client).
        (Get, ["api", "projects", id, "env", "names"]) => mcp::env_names(e, id, q.get("environment").or(q.get("env")).map(String::as_str)).map_err(bad),
        (Put, ["api", "projects", id, "env", name]) => {
            let pid = e.project(id).map_err(bad)?.id;
            let owner = e.vault_owner(&pid);
            let env = s("env").unwrap_or("dev");
            let value = b.get("value").and_then(|v| v.as_str()).unwrap_or("");
            crate::ext::envplus::layers::change_owner(e, &owner, &pid, env, &format!("{name} set in Forge"), || e.vault.set(&owner, env, name, value)).map_err(bad)?;
            e.secret_given(&pid, name);
            e.bump();
            Ok(json!({"ok": true}))
        }
        (Delete, ["api", "projects", id, "env", name]) => {
            let pid = e.project(id).map_err(bad)?.id;
            let owner = e.vault_owner(&pid);
            let env = q.get("env").map(String::as_str).unwrap_or("dev");
            crate::ext::envplus::layers::change_owner(e, &owner, &pid, env, &format!("{name} removed in Forge"), || e.vault.remove(&owner, env, name)).map_err(bad)?;
            e.bump();
            Ok(json!({"ok": true}))
        }
        // "Not now" on a project's key asks (the window's Projects page). A project already gone still clears its asks.
        (Delete, ["api", "projects", id, "asks"]) => {
            let pid = e.project(id).map(|p| p.id).unwrap_or_else(|_| id.to_string());
            Ok(json!({"removed": e.dismiss_secret_asks(&pid)}))
        }
        // No `env`: each file's values go where its name says (`.env.production` -> prod), like a move.
        (Post, ["api", "projects", id, "env", "import"]) => mcp::call(e, "import_env", &json!({"projectId": id, "env": s("env")})).map_err(bad),
        (Post, ["api", "projects", id, "env", "paste"]) => {
            let pid = e.project(id).map_err(bad)?.id;
            let owner = e.vault_owner(&pid);
            let env = s("env").unwrap_or("dev");
            let rows = crate::vault::parse_dotenv(s("text").unwrap_or(""));
            let n = rows.len();
            crate::ext::envplus::layers::change_owner(e, &owner, &pid, env, &format!("{n} pasted in Forge"), || {
                for (k, v) in &rows {
                    e.vault.set(&owner, env, k, v)?;
                }
                Ok(())
            })
            .map_err(bad)?;
            e.bump();
            Ok(json!({"imported": n}))
        }

        (Post, ["api", "edges"]) => crate::engine::ConnectOpts::from_json(b)
            .and_then(|o| e.connect_with(s("projectId").unwrap_or(""), s("service").unwrap_or(""), s("target").unwrap_or(""), s("envName"), &o))
            .map(|x| json!(x))
            .map_err(bad),
        (Delete, ["api", "edges", id]) => e.disconnect(&decode(id), q.get("drop").is_some_and(|v| v == "1")).map(|_| json!({"ok": true})).map_err(bad),
        (Post, ["api", "links"]) => e
            .link_in(s("fromProjectId").unwrap_or(""), s("fromService").unwrap_or(""), s("toProjectId").unwrap_or(""), s("toService").unwrap_or(""), s("envName"), s("path").unwrap_or(""), b.get("envs").map(crate::deps::envs_from_json).unwrap_or_default())
            .map(|x| json!(x))
            .map_err(bad),
        (Delete, ["api", "links", id]) => e.store.delete_link(&decode(id)).map(|_| { e.bump(); json!({"ok": true}) }).map_err(bad),
        (Post, ["api", "groups"]) => {
            let ps: Vec<String> = b.get("projects").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            e.create_group(s("name").unwrap_or("group"), &ps).map(|g| json!(g)).map_err(bad)
        }
        (Delete, ["api", "groups", id]) => e.store.delete_group(id).map(|_| { e.bump(); json!({"ok": true}) }).map_err(bad),
        (Post, ["api", "groups", id, action @ ("start" | "stop")]) => mcp::call(e, if *action == "start" { "start_group" } else { "stop_group" }, &json!({"groupId": id})).map_err(bad),
        // Parent projects and the family's places (docs/PARENT-PROJECTS.md, "Engine contract").
        (Get, ["api", "groups"]) => Ok(json!(crate::ext::envplus::family::groups_view(e))),
        (_, ["api", "groups", id, ..]) if family_route(m, seg) => {
            use crate::ext::envplus::family;
            let g = family::group(e, &decode(id)).map_err(|x| (404, x))?;
            match (m, &seg[3..]) {
                // A parent change is the person's at this computer's window; a new name is any person's.
                (Put, []) => {
                    if b.get("parent").is_some() {
                        authority::require_person_here("change a group's parent").map_err(|x| (403, x))?;
                    }
                    family::update_group(e, &g.id, b).map_err(bad)
                }
                (Get, ["places"]) => Ok(family::places(e, &g)),
                (Post, ["places"]) => family::add_place(e, &g, s("name").unwrap_or(""), s("safety"), s("base")).map_err(bad),
                (Put, ["places", slug]) => family::rename_place(e, &g, &decode(slug), s("name").unwrap_or("")).map_err(bad),
                (Delete, ["places", slug]) => {
                    authority::require_person_here("delete a place for the whole family").map_err(|x| (403, x))?;
                    family::delete_place(e, &g, &decode(slug), q.get("confirm").map(String::as_str).unwrap_or("")).map_err(bad)
                }
                (Post, ["places", slug, "fill"]) => family::fill_place(e, &g, &decode(slug)).map_err(bad),
                (Post, ["switch"]) => match s("env").or(s("environment")) {
                    None => Err(bad("`env` is required".into())),
                    Some(env) => family::switch(e, &g, env, crate::engine::StartOpts::from_json(b)).map_err(bad),
                },
                _ => Err((404, "not found".into())),
            }
        }

        (Get, ["api", "logs"]) => {
            let level = crate::logs::parse_level(q.get("level").map(String::as_str));
            let limit: usize = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(500).min(5000);
            let project = q.get("project").map(String::as_str).filter(|x| !x.is_empty());
            let service = q.get("service").map(String::as_str).filter(|x| !x.is_empty());
            // `projects=a,b,c`: several projects at once (a group's combined logs), each line with its `project`.
            let many: Vec<&str> = q.get("projects").map(|v| v.split(',').map(str::trim).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
            let wanted = |p: &str| many.is_empty() || many.contains(&p);
            let text = q.get("q").map(String::as_str).unwrap_or("");
            // `regex=1` (or `q=/pattern/`): a regular expression, case-insensitive. A bad one is a 400 in plain words.
            let regex = matches!(q.get("regex").map(String::as_str), Some("1" | "true" | "yes"));
            let matcher = crate::logs::Matcher::new(text, regex).map_err(bad)?;
            // `since` / `until`: 5m, 1h, 1d (back from now) or ms since epoch.
            let until = q.get("until").map(|v| mcp::parse_since(v)).unwrap_or(u64::MAX);
            // Raw lines go to the window only. Everyone else gets redacted lines, and `q` matches the redacted text
            // (so a search can't be used to guess a value one character at a time).
            let raw = authority::is_person_here();
            let sec = if raw { vec![] } else { crate::redact::known_secrets(e) };
            let view = |t: &str| if raw { t.to_string() } else { crate::redact::redact(t, &sec) };
            // `after=<cursor>`: only what is new since the reply that gave that cursor (docs: "Logs cursor contract").
            // Without it the reply is the plain array, as ever.
            let after: Option<u64> = q.get("after").map(|v| v.parse().unwrap_or(0));
            let plain = matcher.is_any() && level == Level::Info && !q.contains_key("since") && !q.contains_key("until");
            let since_given = q.get("since").map(|v| mcp::parse_since(v));
            let filter = crate::logs::Filter { matcher, min: level, since: since_given.unwrap_or(0), until };
            let mut gap = false;
            let mut reset = false;
            let cursor;
            let delta = after.map(|c| e.logs.after(project, service, c)).filter(|d| !d.reset);
            let mut lines = if let Some(d) = delta {
                (cursor, gap) = (d.cursor, d.gap);
                let mut v = d.lines;
                v.retain_mut(|l| {
                    if !filter.keeps(l.ts, l.level) || !wanted(&l.project) {
                        return false;
                    }
                    l.text = view(&l.text);
                    filter.matcher.is_match(&l.text)
                });
                v
            } else if !many.is_empty() && plain {
                reset = true;
                let (mut v, c) = e.logs.tail_mark_in(&many, service, limit);
                cursor = c;
                for l in v.iter_mut() {
                    l.text = view(&l.text);
                }
                v
            } else if let Some(pr) = project.filter(|_| plain) {
                reset = true;
                let (mut v, c) = e.logs.tail_mark(pr, service, limit);
                cursor = c;
                for l in v.iter_mut() {
                    l.text = view(&l.text);
                }
                v
            } else {
                reset = true;
                // Lines up to the mark come from the files, later ones from memory on the next call: none twice.
                let (c, mark) = e.logs.mark();
                cursor = c;
                let mut f = filter.clone();
                f.since = since_given.unwrap_or_else(|| mcp::parse_since("1d"));
                if after.is_some() {
                    f.until = f.until.min(mark);
                }
                // One project's files, the group's, or every project's.
                let scope: Option<Vec<&str>> = match project {
                    Some(p) => Some(vec![p]),
                    None if !many.is_empty() => Some(many.clone()),
                    None => None,
                };
                e.logs.search_as(scope.as_deref(), service, &f, limit, &view)
            };
            let n = lines.len();
            let lines = lines.split_off(n.saturating_sub(limit));
            match after {
                Some(_) => Ok(json!({"lines": lines, "cursor": cursor, "reset": reset, "gap": gap || (!reset && n > limit)})),
                None => Ok(json!(lines)),
            }
        }
        (Get, ["api", "canvas", "layout", scope]) => {
            let (direction, positions) = e.store.layout(scope);
            Ok(json!({"direction": direction, "positions": positions}))
        }
        (Put, ["api", "canvas", "layout", scope]) => e
            .store
            .save_layout(scope, s("direction").unwrap_or("RIGHT"), b.get("positions").unwrap_or(&json!({})))
            .map(|_| json!({"ok": true}))
            .map_err(bad),
        (Get, ["api", "events"]) => Ok(json!(e.store.events(q.get("project").map(String::as_str), q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(200)))),
        (Get, ["api", "ports"]) => {
            let ours: BTreeMap<u16, (String, String)> = e.store.services(None).into_iter().filter_map(|s| s.port.map(|p| (p, (s.project_id, s.name)))).collect();
            Ok(ports::classify(ports::listeners(), &ours))
        }
        (Post, ["api", "processes", pid, "kill"]) => ports::kill(pid.parse().map_err(|_| bad("bad pid".into()))?).map(|_| json!({"ok": true})).map_err(bad),
        (Get, ["api", "containers"]) => Ok(json!({"engine": crate::containers::engine(), "containers": e.containers.status()})),
        (Post, ["api", "containers", kind, "start"]) => e.containers.ensure(kind).map(|_| { e.bump(); json!({"ok": true}) }).map_err(bad),
        (Post, ["api", "containers", kind, "stop"]) => e.containers.stop(kind).map(|_| { e.bump(); json!({"ok": true}) }).map_err(bad),
        (Post, ["api", "autolink"]) => {
            let (added, found) = e.autolink_sweep_with(&[]);
            Ok(json!({"added": added, "found": found}))
        }
        // Excerpts are project code, which may hold a value: redacted for anyone but the person (M9), as `code_search`.
        (Get, ["api", "code", "search"]) => {
            let mut r = crate::codeindex::search(&e.store, q.get("q").map(String::as_str).unwrap_or(""), q.get("project").map(String::as_str), 20, false).map_err(bad)?;
            if !authority::is_person()
                && let Some(rs) = r["results"].as_array_mut()
            {
                let sec = crate::redact::known_secrets(e);
                for x in rs {
                    x["excerpt"] = json!(crate::redact::redact(x["excerpt"].as_str().unwrap_or(""), &sec));
                }
            }
            Ok(r)
        }
        // The code page: a file's symbols, and a re-index now (what `code_outline` and `code_index` do).
        (Get, ["api", "code", "outline"]) => {
            let p = e.project(q.get("project").map(String::as_str).unwrap_or("")).map_err(bad)?;
            crate::codeindex::outline(&e.store, &p.id, q.get("path").map(String::as_str).filter(|x| !x.is_empty())).map_err(bad)
        }
        // The person's "Start Docker" (a start blocked because Docker isn't answering): opens Docker Desktop, or a
        // terminal with the command in view. The person at this computer only (authority: PersonHere).
        (Post, ["api", "docker", "start"]) => crate::containers::start_docker(&e.data).map_err(bad),
        (Post, ["api", "code", "index"]) => {
            let p = e.project(s("projectId").unwrap_or("")).map_err(bad)?;
            let full = b.get("full").and_then(|v| v.as_bool()).unwrap_or(false);
            crate::codeindex::index(&e.store, &p, full).map(|r| json!(r)).map_err(bad)
        }
        (Post, ["api", "shutdown"]) => {
            let e2 = e.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                e2.shutdown();
                std::process::exit(0);
            });
            Ok(json!({"ok": true}))
        }
        _ => crate::deps::route(e, m, seg, b).or_else(|| crate::bring::route(e, m, seg, q, b)).or_else(|| crate::update::route(e, m, seg, b)).or_else(|| crate::instances::route(e, m, seg, q, b)).or_else(|| crate::ext::route(e, m, seg, q, b)).or_else(|| crate::setupfile::route(e, m, seg, b)).or_else(|| crate::health::route(e, m, seg, q, b)).or_else(|| crate::vaultbackup::route(e, m, seg, b)).unwrap_or_else(|| Err((404, "not found".into()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoding() {
        assert_eq!(decode("a%20b+c"), "a b c");
        assert_eq!(decode("p%3As%3EX"), "p:s>X");
        assert_eq!(query("/x?q=hi%21&n=1")["q"], "hi!");
    }
    #[test]
    fn only_forges_own_origin() {
        assert!(origin_ok("http://127.0.0.1:7487", 7487) && origin_ok("http://localhost:7487", 7487));
        for o in ["null", "http://localhost.evil.com", "http://localhost:7487.evil.com", "http://127.0.0.1:9999", "https://evil.com", "http://localhost"] {
            assert!(!origin_ok(o, 7487), "{o}");
        }
    }
}

#[cfg(test)]
mod window_key_tests {
    use super::*;

    fn engine(tag: &str) -> (Engine, std::path::PathBuf) {
        let tmp = std::env::temp_dir().join(format!("forge-wkey-{tag}-{}", crate::vault::random_hex(4)));
        (Engine::open(tmp.join("d")).unwrap(), tmp)
    }

    #[test]
    fn no_window_key_file_and_no_plain_key_is_the_windows() {
        let (e, tmp) = engine("accept");
        // No plain key counts in a release run: only the window's signatures (`windowid`).
        assert!(!window_accept(&e, "some-other-program-0123456789"));
        assert!(!window_present(&e));
        // A leftover 3.4.0 file is removed when the engine serves, and none is written.
        std::fs::write(e.data.join(WINDOW_KEY_FILE), "old-key-from-3.4.0-0123456789").unwrap();
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let e2 = e.clone();
        std::thread::spawn(move || serve(e2, port, None));
        let end = std::time::Instant::now() + Duration::from_secs(10);
        while e.data.join(WINDOW_KEY_FILE).exists() && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!e.data.join(WINDOW_KEY_FILE).exists());
        assert!(!window_accept(&e, "old-key-from-3.4.0-0123456789"));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}

/// The authority table over real HTTP (a test engine on its own port; never the live one).
#[cfg(test)]
mod authority_tests {
    use super::*;

    /// Routes named in the audit (R1, R3, R6, R7, R11, R13, 1-M5) and their neighbours: none is an agent's.
    const SENSITIVE: &[(&str, &str)] = &[
        // R1: values out to a file.
        ("POST", "/api/projects/p/env/export"),
        // R3: the person's approvals, accepts, launchers, kill and shutdown.
        ("POST", "/api/plans/x/accept"),
        ("POST", "/api/plans/x/reject"),
        ("POST", "/api/checks/x/approve"),
        ("PATCH", "/api/tasks/x"),
        ("POST", "/api/tasks/x/finish"),
        ("POST", "/api/tasks/x/abandon"),
        ("POST", "/api/objectives/x/tasks"),
        ("POST", "/api/projects/p/manifest/apply"),
        ("POST", "/api/blueprints/x/accept"),
        ("POST", "/api/blueprints/x/scaffold"),
        ("POST", "/api/setup/agent-setup"),
        ("POST", "/api/setup/agent-install"),
        ("POST", "/api/projects/p/agent-fix"),
        ("POST", "/api/projects/p/agent-map"),
        ("POST", "/api/projects/p/agent-install"),
        ("POST", "/api/agents/sessions"),
        ("POST", "/api/agents/sessions/x/merge"),
        ("POST", "/api/snapshots/x/restore"),
        ("POST", "/api/restores/x/accept"),
        ("POST", "/api/projects/p/checkpoints/restore"),
        ("POST", "/api/processes/1/kill"),
        ("POST", "/api/shutdown"),
        ("DELETE", "/api/projects/p?dropDatabases=1"),
        ("DELETE", "/api/projects/p?restoreEnvFiles=1"),
        // R6: values written, copied, deleted, imported.
        ("POST", "/api/projects/p/env/copy"),
        ("PUT", "/api/projects/p/env/API_KEY"),
        ("DELETE", "/api/projects/p/env/API_KEY"),
        ("POST", "/api/projects/p/env/paste"),
        ("POST", "/api/projects/p/env/import"),
        ("PUT", "/api/projects/p/env/layers/API_KEY"),
        ("PUT", "/api/groups/g/env/API_KEY"),
        ("POST", "/api/projects/p/env/versions/1/restore"),
        ("POST", "/api/projects/p/env/files/restore"),
        ("POST", "/api/projects/p/env/files/forget"),
        ("POST", "/api/env-files/orphans/1/put-back"),
        // "Not now" on the keys an agent asked for.
        ("DELETE", "/api/projects/p/asks"),
        // R7: settings.
        ("PATCH", "/api/settings"),
        // R11: shares and the internal-only lock.
        ("PUT", "/api/services/x/internal-only"),
        ("POST", "/api/services/x/share"),
        ("POST", "/api/shares/batch"),
        ("POST", "/api/shares/x/people/y/reveal"),
        // R13: snapshot restore (above) and database browser and copy.
        ("POST", "/api/databases/postgres/db/query"),
        ("POST", "/api/projects/p/database-copy/start"),
        // R10, R4, R2: deploys, commands, updates.
        ("POST", "/api/projects/p/deploys"),
        ("POST", "/api/projects/p/rollback"),
        ("POST", "/api/projects/p/services"),
        ("PATCH", "/api/projects/p/services/web"),
        ("PUT", "/api/projects/p/mcp"),
        ("POST", "/api/update/install"),
        // Shells, backups, pairing, answering an approval.
        ("POST", "/api/shells"),
        ("POST", "/api/backup/save"),
        ("POST", "/api/remote/forget-all"),
        ("POST", "/api/approvals/ap_x"),
        ("POST", "/api/docker/reclaim"),
        ("POST", "/api/projects/p/environment"),
    ];

    fn engine(tag: &str) -> (Engine, std::path::PathBuf, u16) {
        let tmp = std::env::temp_dir().join(format!("forge-authz-{tag}-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        // A free port can be taken by another test's engine between the pick and the bind: only a port where this
        // engine answers (its own data folder, through its own agent token) counts.
        for _ in 0..5 {
            let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
            let e2 = e.clone();
            std::thread::spawn(move || serve(e2, port, None));
            let end = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < end {
                if let Some(t) = authority::agent_token(&e) {
                    let (st, v) = send(port, "GET", "/api/settings", None, Some(&t), None);
                    if st == 200 && v["dataDir"].as_str() == Some(&*e.data.to_string_lossy()) {
                        return (e, tmp, port);
                    }
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        panic!("no engine")
    }

    /// One request: (status, JSON body or Null). `body`: raw text sent as JSON.
    fn send(port: u16, m: &str, path: &str, body: Option<&str>, bearer: Option<&str>, window: Option<&str>) -> (u16, Value) {
        let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(30))).http_status_as_error(false).build().into();
        let url = format!("http://127.0.0.1:{port}{path}");
        let mut rq = ureq::http::Request::builder().method(m).uri(&url).header("Content-Type", "application/json");
        if let Some(t) = bearer {
            rq = rq.header("Authorization", format!("Bearer {t}"));
        }
        if let Some(k) = window {
            rq = rq.header(WINDOW_KEY_HEADER, k);
        }
        let r = agent.run(rq.body(body.unwrap_or("").to_string()).unwrap());
        match r {
            Ok(mut r) => (r.status().as_u16(), r.body_mut().read_json().unwrap_or(Value::Null)),
            // Not listening (yet): status 0.
            Err(_) => (0, Value::Null),
        }
    }

    /// The window's header for one request (signed by a test window key the engine pins).
    fn sign(e: &Engine, m: &str, path: &str, body: &str) -> String {
        crate::windowid::test_sign(e, m, path, body.as_bytes())
    }

    fn class_of(m: &str, path: &str) -> RouteClass {
        let meth: Method = m.parse().unwrap();
        let p = path.split('?').next().unwrap();
        let seg: Vec<&str> = p.trim_start_matches('/').split('/').collect();
        authority::route_class(&meth, &seg, &query(path))
    }

    #[test]
    fn sensitive_routes_need_the_window() {
        assert!(SENSITIVE.len() >= 40, "{}", SENSITIVE.len());
        // Before anything is sent: none of them is open to an agent (a wrong class here must not run `shutdown`).
        for (m, p) in SENSITIVE {
            let c = class_of(m, p);
            assert!(matches!(c, RouteClass::Person | RouteClass::PersonHere), "{m} {p} is {c:?}");
        }
        let (e, tmp, port) = engine("sensitive");
        authority::enforce_for_test(&e);
        for (m, p) in SENSITIVE {
            let seg: Vec<&str> = p.split('?').next().unwrap().trim_start_matches('/').split('/').collect();
            assert_eq!(authority::admit(&e, &Caller::Window, class_of(m, p), &m.parse().unwrap(), &seg), Verdict::Pass, "{m} {p}");
        }
        let token = authority::agent_token(&e).unwrap();
        assert_eq!(std::fs::read_to_string(authority::agent_token_path(&e.data)).unwrap(), token);
        for (m, p) in SENSITIVE {
            let (st, v) = send(port, m, p, Some("{}"), None, None);
            assert_eq!(st, 401, "{m} {p} without a token: {v}");
            let (st, v) = send(port, m, p, Some("{}"), Some(&token), None);
            assert_eq!(st, 403, "{m} {p} with the agent token: {v}");
            assert_eq!(v["window"], true);
            // A made-up token is nobody.
            assert_eq!(send(port, m, p, Some("{}"), Some("not-the-token-0123456789"), None).0, 401);
        }
        // The window passes the gate (harmless ones run: the route itself answers).
        for (m, p) in [("POST", "/api/plans/nope/accept"), ("POST", "/api/checks/nope/approve"), ("PUT", "/api/services/nope/internal-only"), ("PATCH", "/api/settings"), ("POST", "/api/approvals/ap_nope")] {
            let (st, v) = send(port, m, p, Some("{}"), None, Some(&sign(&e, m, p, "{}")));
            assert!(st != 401 && st != 403, "{m} {p} as the window: {st} {v}");
        }
        // Agent routes with the token; health for anyone.
        assert_eq!(send(port, "GET", "/api/state", None, Some(&token), None).0, 200);
        assert_eq!(send(port, "GET", "/api/state", None, None, None).0, 401);
        assert_eq!(send(port, "GET", "/api/health", None, None, None).0, 200);
        // An invented route is the person's.
        assert_eq!(class_of("POST", "/api/does-not-exist/accept"), RouteClass::Person);
        assert_eq!(send(port, "POST", "/api/does-not-exist/accept", Some("{}"), Some(&token), None).0, 403);
        // A setup run's token reaches MCP only.
        let st = authority::issue_setup_token(&e, "run-1");
        assert_eq!(send(port, "GET", "/api/state", None, Some(&st), None).0, 403);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn family_routes_window_only_ones_refuse_agents_and_plain_calls() {
        let (e, tmp, port) = engine("family");
        authority::enforce_for_test(&e);
        for d in ["storefront", "storefront/api", "storefront/web"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
            e.add_project_with(&tmp.join(d).to_string_lossy(), crate::engine::AddOpts { group: None, index: false }).unwrap();
        }
        e.create_group("storefront", &["api".into(), "web".into()]).unwrap();
        let token = authority::agent_token(&e).unwrap();
        // Classes: reads for agents; the delete at this computer's window only; the rest the person's.
        assert_eq!(class_of("GET", "/api/groups"), RouteClass::Agent);
        assert_eq!(class_of("GET", "/api/groups/storefront/places"), RouteClass::Agent);
        assert_eq!(class_of("DELETE", "/api/groups/storefront/places/qa?confirm=QA"), RouteClass::PersonHere);
        for (m, p) in [("PUT", "/api/groups/storefront"), ("POST", "/api/groups/storefront/places"), ("PUT", "/api/groups/storefront/places/qa"), ("POST", "/api/groups/storefront/places/qa/fill"), ("POST", "/api/groups/storefront/switch")] {
            assert_eq!(class_of(m, p), RouteClass::Person, "{m} {p}");
            assert_eq!(send(port, m, p, Some(r#"{"name": "QA", "env": "dev", "parent": null}"#), Some(&token), None).0, 403, "{m} {p} as an agent");
            assert_eq!(send(port, m, p, Some("{}"), None, None).0, 401, "{m} {p} without a credential");
        }
        let del = "/api/groups/storefront/places/qa?confirm=QA";
        assert_eq!(send(port, "DELETE", del, None, Some(&token), None).0, 403);
        assert_eq!(send(port, "DELETE", del, None, None, None).0, 401);
        // Agents read.
        let (st, v) = send(port, "GET", "/api/groups", None, Some(&token), None);
        assert_eq!((st, v[0]["parent"].as_str(), v[0]["place"].as_str()), (200, Some("storefront"), Some("dev")), "{v}");
        assert_eq!(v[0]["members"], json!(["storefront", "api", "web"]));
        let st = send(port, "GET", "/api/groups/storefront/places", None, Some(&token), None);
        assert_eq!(st.0, 200, "{}", st.1);
        // The window: add, rename, fill, switch, delete with the name typed, change the parent.
        let w = |m: &str, p: &str, b: &str| send(port, m, p, if b.is_empty() { None } else { Some(b) }, None, Some(&sign(&e, m, p, b)));
        let (st, v) = w("POST", "/api/groups/storefront/places", r#"{"name": "QA", "safety": "local"}"#);
        assert_eq!((st, v["slug"].as_str()), (200, Some("qa")), "{v}");
        assert_eq!(w("PUT", "/api/groups/storefront/places/qa", r#"{"name": "Quality"}"#).0, 200);
        assert_eq!(w("POST", "/api/groups/storefront/places/qa/fill", "{}").0, 200);
        let (st, v) = w("POST", "/api/groups/storefront/switch", r#"{"env": "qa"}"#);
        assert_eq!((st, v["place"].as_str()), (200, Some("qa")), "{v}");
        let (st, v) = w("DELETE", "/api/groups/storefront/places/qa?confirm=Quality", "");
        assert_eq!(st, 400, "the family runs there: {v}");
        w("POST", "/api/groups/storefront/switch", r#"{"env": "dev"}"#);
        assert_eq!(w("DELETE", "/api/groups/storefront/places/qa?confirm=wrong", "").0, 400);
        assert_eq!(w("DELETE", "/api/groups/storefront/places/qa?confirm=Quality", "").0, 200);
        let (st, v) = w("PUT", "/api/groups/storefront", r#"{"parent": null}"#);
        assert_eq!((st, &v["parent"]), (200, &Value::Null), "{v}");
        // The old start/stop route still answers only to start and stop.
        assert_eq!(w("POST", "/api/groups/storefront/nope", "{}").0, 404);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn observe_mode_keeps_what_was_closed_closed() {
        let (e, tmp, port) = engine("observe");
        // R33: a body that isn't JSON is refused, not read as `{}`.
        let (st, v) = send(port, "PATCH", "/api/settings", Some("{not json"), None, Some(&sign(&e, "PATCH", "/api/settings", "{not json")));
        assert_eq!(st, 400, "{v}");
        if authority::REQUIRE_TOKEN {
            // Enforcing: there is no observe mode.
            assert_eq!(send(port, "GET", "/api/state", None, None, None).0, 401);
            e.shutdown();
            let _ = std::fs::remove_dir_all(tmp);
            return;
        }
        // No credential: an agent while enforcement is off.
        assert_eq!(send(port, "GET", "/api/state", None, None, None).0, 200);
        assert!(send(port, "GET", "/api/state", None, None, None).1["approvals"].is_array());
        // A Person route passes (observed), the route answers itself.
        assert_eq!(send(port, "POST", "/api/plans/nope/accept", Some("{}"), None, None).0, 404);
        // What the window held before, and every PersonHere route, stay refused.
        for (m, p) in [("POST", "/api/projects/p/env/export"), ("POST", "/api/projects/p/env/files/restore"), ("POST", "/api/backup/save"), ("POST", "/api/shells"), ("POST", "/api/agents/sessions"), ("POST", "/api/update/install")] {
            assert_eq!(send(port, m, p, Some("{}"), None, None).0, 403, "{m} {p}");
        }
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// One request written by hand, so the path goes out exactly as spelled: the status.
    fn raw_status(port: u16, m: &str, path: &str, bearer: &str, body: &str) -> u16 {
        use std::io::Write;
        let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = c.set_read_timeout(Some(Duration::from_secs(20)));
        let rq = format!("{m} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {bearer}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        c.write_all(rq.as_bytes()).unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out);
        out.split_whitespace().nth(1).and_then(|x| x.parse().ok()).unwrap_or(0)
    }

    #[test]
    fn a_path_has_one_spelling() {
        assert_eq!(segments("/api/mcp"), Some(vec!["api", "mcp"]));
        assert_eq!(segments("/api/git/profiles/team%2Fwork"), Some(vec!["api", "git", "profiles", "team%2Fwork"]), "an encoded slash stays in its segment");
        for p in ["//api/mcp", "/api//mcp", "/api/mcp/", "api/mcp", "/api/./mcp", "/api/../api/mcp", "/api/%2e%2e/mcp", "/api/%2E/mcp", "/api\\mcp", "/api/mcp%00", ""] {
            assert_eq!(segments(p), None, "{p}");
        }
        let (e, tmp, port) = engine("paths");
        let agent = authority::agent_token(&e).unwrap();
        let setup = authority::issue_setup_token(&e, "run-1");
        let rpc = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        // M5: a setup run's token can't step around its tool fence with another spelling of /api/mcp.
        for p in ["//api/mcp", "/api//mcp", "/api/mcp/", "/api/./mcp", "/api/%2e/mcp"] {
            assert_eq!(raw_status(port, "POST", p, &setup, rpc), 400, "{p}");
            assert_eq!(raw_status(port, "POST", p, &agent, rpc), 400, "{p}");
        }
        assert_eq!(raw_status(port, "POST", "/api/mcp", &agent, rpc), 200);
        assert_eq!(raw_status(port, "GET", "//api/settings", &agent, ""), 400);
        assert_eq!(raw_status(port, "GET", "/api/settings", &agent, ""), 200);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn code_search_excerpts_are_redacted_for_agents() {
        let (e, tmp, port) = engine("codesearch");
        let dir = tmp.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let p = e.add_project(&dir.to_string_lossy()).unwrap();
        e.vault.set(&e.vault_owner(&p.id), "dev", "API_KEY", "CodeCanaryValue4471").unwrap();
        e.store
            .with(|c| c.execute("INSERT INTO code_chunks(content,symbol,project_id,path,start_line,end_line) VALUES(?,?,?,?,?,?)", rusqlite::params!["cfg\nconst zebrafish = \"CodeCanaryValue4471\";", "cfg", p.id, "src/cfg.rs", 1, 2]))
            .unwrap();
        let agent = authority::agent_token(&e).unwrap();
        let (st, v) = send(port, "GET", "/api/code/search?q=zebrafish", None, Some(&agent), None);
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["results"].as_array().map(Vec::len), Some(1), "{v}");
        assert!(!v.to_string().contains("CodeCanaryValue4471"), "{v}");
        let path = "/api/code/search?q=zebrafish";
        let (st, v) = send(port, "GET", path, None, None, Some(&sign(&e, "GET", path, "")));
        assert_eq!(st, 200, "{v}");
        assert!(v.to_string().contains("CodeCanaryValue4471"), "the person sees their own code: {v}");
        assert!(v.to_string().contains("CodeCanaryValue4471"), "{v}");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn an_agent_cannot_answer_an_approval_over_http() {
        let (e, tmp, port) = engine("answer");
        let token = authority::agent_token(&e).unwrap();
        let mut sp = approvals::Spec::new("deploy", "deploy shop to prod");
        sp.project = Some("shop".into());
        let a = approvals::ask(&e, sp).unwrap();
        let body = json!({"allow": true, "digest": a.digest}).to_string();
        // Observe mode: the route is reached, `approvals::answer` refuses the agent itself. Enforcing: the route table
        // refuses the agent (403) and a caller without a credential (401).
        assert_eq!(send(port, "POST", &format!("/api/approvals/{}", a.id), Some(&body), Some(&token), None).0, 403);
        assert_eq!(send(port, "POST", &format!("/api/approvals/{}", a.id), Some(&body), None, None).0, if authority::REQUIRE_TOKEN { 401 } else { 403 });
        authority::enforce_for_test(&e);
        assert_eq!(send(port, "POST", &format!("/api/approvals/{}", a.id), Some(&body), Some(&token), None).0, 403);
        // The agent can read it (and wait on it).
        let (st, v) = send(port, "GET", &format!("/api/approvals/{}", a.id), None, Some(&token), None);
        assert_eq!((st, v["state"].as_str()), (200, Some("pending")), "{v}");
        // The window answers it.
        let path = format!("/api/approvals/{}", a.id);
        let (st, v) = send(port, "POST", &path, Some(&body), None, Some(&sign(&e, "POST", &path, &body)));
        assert_eq!(st, 200, "{v}");
        assert!(matches!(approvals::wait(&e, &a.id, Duration::from_secs(5)), approvals::State::Allowed(Ok(_))));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_clis_person_verbs_ask_the_window() {
        let (e, tmp, port) = engine("askable");
        authority::enforce_for_test(&e);
        let token = authority::agent_token(&e).unwrap();
        let (st, v) = send(port, "POST", "/api/update/add", Some(r#"{"dir": "/nowhere"}"#), Some(&token), None);
        assert_eq!((st, v["pending"].as_bool()), (202, Some(true)), "{v}");
        assert!(v["message"].as_str().unwrap().contains("Nobody is at the Forge window"));
        let list = approvals::list(&e);
        assert_eq!(list[0]["title"], "add the update in /nowhere", "{list}");
        // Checking now asks too, here only.
        let (st, v) = send(port, "POST", "/api/update/check", Some("{}"), Some(&token), None);
        assert_eq!(st, 202, "{v}");
        assert!(approvals::list(&e).as_array().unwrap().iter().any(|a| a["hereOnly"] == true));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn logs_are_raw_for_the_window_only() {
        let (e, tmp, port) = engine("logs");
        let proj = tmp.join("app1");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("main.py"), "print('hi')").unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        let canary = "CanaryLogValue7f3k9q";
        e.vault.set(&e.vault_owner(&p.id), "dev", "API_KEY", canary).unwrap();
        e.logs.push(&p.id, "app", &format!("connecting with {canary}"), false);
        let token = authority::agent_token(&e).unwrap();
        let path = format!("/api/logs?project={}&service=app", p.id);
        let agent = send(port, "GET", &path, None, Some(&token), None).1.to_string();
        assert!(agent.contains("[API_KEY]") && !agent.contains(canary), "{agent}");
        let window = send(port, "GET", &path, None, None, Some(&sign(&e, "GET", &path, ""))).1.to_string();
        assert!(window.contains(canary), "{window}");
        // A search matches the redacted text: a prefix of the value finds nothing for an agent.
        let q = format!("/api/logs?project={}&q=CanaryLog&since=1d", p.id);
        assert_eq!(send(port, "GET", &q, None, Some(&token), None).1, json!([]));
        assert_eq!(send(port, "GET", &q, None, None, Some(&sign(&e, "GET", &q, ""))).1.as_array().map(|a| a.len()), Some(1));
        let q = format!("/api/logs?project={}&q=API_KEY&since=1d", p.id);
        assert_eq!(send(port, "GET", &q, None, Some(&token), None).1.as_array().map(|a| a.len()), Some(1));
        // A cursor: the first call is the tail and a cursor, the next ones only what is new (redacted for an agent).
        let first = send(port, "GET", &format!("{path}&after=0"), None, Some(&token), None).1;
        assert_eq!((first["lines"].as_array().map(|a| a.len()), &first["reset"], &first["gap"]), (Some(1), &json!(true), &json!(false)), "{first}");
        let cur = first["cursor"].as_u64().unwrap();
        e.logs.push(&p.id, "app", &format!("again with {canary}"), false);
        e.logs.push(&p.id, "other", "another service", false);
        let next = send(port, "GET", &format!("{path}&after={cur}"), None, Some(&token), None).1;
        assert_eq!(next["lines"].as_array().map(|a| a.len()), Some(1), "{next}");
        assert_eq!(next["reset"], false);
        assert!(next["lines"][0]["seq"].as_u64().unwrap() > cur);
        let t = next.to_string();
        assert!(t.contains("again with [API_KEY]") && !t.contains(canary), "{t}");
        let cur2 = next["cursor"].as_u64().unwrap();
        let none = send(port, "GET", &format!("{path}&after={cur2}"), None, Some(&token), None).1;
        assert_eq!((none["lines"].as_array().map(|a| a.len()), none["cursor"].as_u64()), (Some(0), Some(cur2)));
        // With a filter: the first call searches the files, later ones filter what is new; the cursor moves either way.
        let f = format!("/api/logs?project={}&q=API_KEY&since=1d", p.id);
        let first = send(port, "GET", &format!("{f}&after=0"), None, Some(&token), None).1;
        assert_eq!(first["lines"].as_array().map(|a| a.len()), Some(2), "{first}");
        let cur = first["cursor"].as_u64().unwrap();
        e.logs.push(&p.id, "app", "nothing to see", false);
        e.logs.push(&p.id, "app", &format!("Error: {canary} refused"), true);
        let next = send(port, "GET", &format!("{f}&after={cur}"), None, Some(&token), None).1;
        assert_eq!(next["lines"].as_array().map(|a| a.len()), Some(1), "{next}");
        assert!(next["cursor"].as_u64().unwrap() >= cur + 2);
        assert_eq!(send(port, "GET", &format!("{f}&after={cur}&level=error&q=canarylog"), None, Some(&token), None).1["lines"], json!([]), "a hidden value can't be probed");
        // A cursor that isn't this engine's: the tail again.
        let wild = send(port, "GET", &format!("{path}&after={}", u64::MAX / 2), None, Some(&token), None).1;
        assert_eq!((wild["reset"].as_bool(), wild["lines"].as_array().map(|a| a.len())), (Some(true), Some(4)), "{wild}");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_groups_logs_come_as_one_stream_tagged_with_each_project() {
        let (e, tmp, port) = engine("grouplogs");
        e.logs.push("web", "ui", "web one", false);
        e.logs.push("api", "server", "api one", true);
        e.logs.push("other", "x", "not in the group", false);
        e.logs.push("web", "ui", "web two", false);
        let path = "/api/logs?projects=web,api&limit=500";
        let first = send(port, "GET", &format!("{path}&after=0"), None, None, Some(&sign(&e, "GET", &format!("{path}&after=0"), ""))).1;
        let texts: Vec<&str> = first["lines"].as_array().unwrap().iter().map(|l| l["text"].as_str().unwrap()).collect();
        assert_eq!(texts, ["web one", "api one", "web two"], "{first}");
        assert_eq!(first["lines"][1]["project"], "api");
        assert_eq!(first["reset"], true);
        // What is new, from every project of the list and no other.
        let cur = first["cursor"].as_u64().unwrap();
        e.logs.push("other", "x", "still not", false);
        e.logs.push("api", "server", "api two", false);
        let p = format!("{path}&after={cur}");
        let next = send(port, "GET", &p, None, None, Some(&sign(&e, "GET", &p, ""))).1;
        let texts: Vec<&str> = next["lines"].as_array().unwrap().iter().map(|l| l["text"].as_str().unwrap()).collect();
        assert_eq!((texts, next["reset"].as_bool()), (vec!["api two"], Some(false)), "{next}");
        // One service of the list.
        let p = format!("{path}&service=ui&after=0");
        let ui = send(port, "GET", &p, None, None, Some(&sign(&e, "GET", &p, ""))).1;
        assert_eq!(ui["lines"].as_array().map(|a| a.len()), Some(2), "{ui}");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_state_says_the_engines_time_zone() {
        let c = clock_view();
        let z = crate::tz::local_now();
        assert_eq!(c["offset"], z.offset);
        assert_eq!(c["zone"], z.name);
        assert!(c["label"].as_str().is_some_and(|l| l.contains("UTC") || !l.is_empty()));
        // The window reads it back as the engine's zone.
        #[cfg(feature = "ui")]
        assert_eq!(crate::ui::St::parse(&json!({"version": 1, "clock": c})).clock, Some(z));
    }

    #[test]
    fn logs_take_a_query_a_pattern_a_level_and_a_time_window() {
        let (e, tmp, port) = engine("logquery");
        e.logs.push("web", "ui", "GET /users 200 12ms", false);
        e.logs.push("web", "ui", "warning: slow 900ms", false);
        e.logs.push("web", "api", "Error: job 42 failed", true);
        e.logs.push("api", "server", "GET /orders 500 3ms", false);
        let get = |p: &str| send(port, "GET", p, None, None, Some(&sign(&e, "GET", p, "")));
        let texts = |v: &Value| v.as_array().map(|a| a.iter().map(|l| l["text"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>()).unwrap_or_default();
        // Plain text, case-insensitive.
        assert_eq!(texts(&get("/api/logs?project=web&q=SLOW&since=1d").1), ["warning: slow 900ms"]);
        // A regex by the toggle or by /pattern/, also case-insensitive.
        assert_eq!(texts(&get("/api/logs?project=web&q=%5Cd%2Bms&regex=1&since=1d").1).len(), 2);
        assert_eq!(texts(&get("/api/logs?project=web&q=%2Fjob%20%5Cd%2B%2F").1), ["Error: job 42 failed"]);
        // Level, a service, a group.
        assert_eq!(texts(&get("/api/logs?project=web&level=warn&since=1d").1).len(), 2);
        assert_eq!(texts(&get("/api/logs?project=web&service=api&since=1h").1), ["Error: job 42 failed"]);
        assert_eq!(texts(&get("/api/logs?projects=web,api&q=%5EGET&regex=true&since=1d").1), ["GET /users 200 12ms", "GET /orders 500 3ms"]);
        // A time window: until an hour ago there is nothing; since a time in ms from a minute ago everything.
        assert!(texts(&get("/api/logs?project=web&until=1h&since=1d").1).is_empty());
        let since = crate::logs::now_ms() - 60_000;
        assert_eq!(texts(&get(&format!("/api/logs?project=web&since={since}")).1).len(), 3);
        // A bad pattern is a 400 that says why, never a crash.
        let (status, body) = get("/api/logs?project=web&q=(unclosed&regex=1");
        assert_eq!(status, 400, "{body}");
        assert!(body.to_string().contains("Not a valid pattern"), "{body}");
        // The live cursor with a query: only new lines that match.
        let first = get("/api/logs?project=web&q=boom&after=0").1;
        let cur = first["cursor"].as_u64().unwrap();
        e.logs.push("web", "ui", "quiet", false);
        e.logs.push("web", "ui", "BOOM went the server", true);
        let next = get(&format!("/api/logs?project=web&q=boom&after={cur}")).1;
        assert_eq!(texts(&next["lines"]), ["BOOM went the server"], "{next}");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn long_polls_share_one_state_build_per_change() {
        let ms = Duration::from_millis;
        // The same version, built a moment ago: every poll woken by that change uses it.
        assert_eq!(state_plan(Some((7, ms(50))), 7, true), StatePlan::Reuse);
        // A poll that timed out long after: built again (what changed without a bump shows).
        assert_eq!(state_plan(Some((7, STATE_FRESH)), 7, true), StatePlan::Build(Duration::ZERO));
        // Another change right after a build waits out the gap; after a quiet moment it is built at once.
        assert_eq!(state_plan(Some((7, ms(100))), 8, true), StatePlan::Build(ms(200)));
        assert_eq!(state_plan(Some((7, ms(900))), 8, true), StatePlan::Build(Duration::ZERO));
        assert_eq!(state_plan(None, 8, true), StatePlan::Build(Duration::ZERO));
        // A plain read never uses the cache.
        assert_eq!(state_plan(Some((7, ms(50))), 7, false), StatePlan::Build(Duration::ZERO));

        let (e, tmp, _port) = engine("statecache");
        let a = state_shared(&e, true);
        e.store.set_setting("bringNotice", &json!("changed without a bump")).unwrap();
        assert_eq!(state_shared(&e, true), a, "same version: the one build");
        assert_eq!(state_shared(&e, false)["bringNotice"], "changed without a bump", "a plain read is built now");
        e.bump();
        let b = state_shared(&e, true);
        assert_eq!(b["bringNotice"], "changed without a bump");
        assert!(b["version"].as_u64() > a["version"].as_u64());
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn open_takes_web_addresses_only() {
        for u in ["http://localhost:3000", "https://example.com/x?y=1", "HTTPS://EXAMPLE.COM"] {
            assert!(web_url(u), "{u}");
        }
        for u in ["file:///etc/passwd", "C:\\Windows\\System32\\calc.exe", "javascript:alert(1)", "ms-settings:", "\\\\host\\share", "http://x\"y", "ftp://x"] {
            assert!(!web_url(u), "{u}");
        }
    }
}

/// L3 and L5.
#[cfg(test)]
mod poll_and_file_tests {
    use super::*;

    /// L3: agents hold at most `AGENT_LONG_POLLS` long polls; past it they answer at once. The person always waits.
    #[test]
    fn agents_cannot_hold_every_worker_in_long_polls() {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let held: Vec<PollSlot> = (0..AGENT_LONG_POLLS).map(|_| poll_slot_in(&COUNT, AGENT_LONG_POLLS).unwrap()).collect();
        assert!(poll_slot_in(&COUNT, AGENT_LONG_POLLS).is_none(), "past the cap an agent's poll answers at once");
        assert!(authority::with_caller(Caller::Window, || poll_slot_in(&COUNT, AGENT_LONG_POLLS)).is_some(), "the window always waits");
        drop(held);
        assert!(poll_slot_in(&COUNT, AGENT_LONG_POLLS).is_some(), "places come back");
    }

    /// L5: the file is replaced in one step (never removed first), owner-only, and a link in its place is replaced,
    /// not followed.
    #[test]
    fn owner_only_files_are_replaced_by_rename() {
        let d = std::env::temp_dir().join(format!("forge-owner-only-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("blob");
        write_owner_only(&f, b"one").unwrap();
        write_owner_only(&f, b"two").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
            let other = d.join("other");
            std::fs::write(&other, b"keep").unwrap();
            let link = d.join("link");
            std::os::unix::fs::symlink(&other, &link).unwrap();
            write_owner_only(&link, b"new").unwrap();
            assert_eq!(std::fs::read(&other).unwrap(), b"keep", "the link's target is untouched");
            assert!(!std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        }
        assert_eq!(std::fs::read_dir(&d).unwrap().filter(|x| x.as_ref().unwrap().file_name().to_string_lossy().ends_with(".tmp")).count(), 0, "no temp file left");
        let _ = std::fs::remove_dir_all(d);
    }
}

/// REVIEW-3 T1 and T9.
#[cfg(test)]
mod open_file_tests {
    use super::*;

    /// A file opens for the person at this computer's window only, in their editor or not at all: never the OS
    /// opener, which runs a file. A path outside the project is refused.
    #[test]
    fn only_the_window_opens_a_file_and_never_with_the_os_opener() {
        let tmp = std::env::temp_dir().join(format!("forge-openfile-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        let dir = tmp.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.cmd"), "echo hi").unwrap();
        std::fs::write(tmp.join("outside.txt"), "x").unwrap();
        let p = e.add_project(&dir.to_string_lossy()).unwrap();
        e.store.set_setting("editor", &json!("forge-no-such-editor-t1")).unwrap();
        let seg = ["api", "projects", p.id.as_str(), "open"];
        let call = |c: Caller, b: Value| authority::with_caller(c, || route(&e, &Method::Post, &seg, &BTreeMap::new(), &b));
        let file = json!({"what": "editor", "file": "run.cmd"});
        for c in [Caller::agent(), Caller::Nobody] {
            assert_eq!(call(c.clone(), file.clone()).unwrap_err().0, 403, "{c:?}");
        }
        let (st, msg) = call(Caller::Window, file).unwrap_err();
        assert_eq!(st, 400);
        assert!(msg.contains("can't find your editor"), "no editor is an error, not the OS opener: {msg}");
        let (st, _) = call(Caller::Window, json!({"what": "editor", "file": "../outside.txt"})).unwrap_err();
        assert_eq!(st, 400);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// REVIEW-4 V2: `folder` is the window's only; a stored path that is no longer a plain folder never reaches the
    /// desktop's opener, and the editor form with no editor is an error, not the opener.
    #[test]
    fn folder_and_editor_forms_never_hand_a_non_folder_to_the_os_opener() {
        let tmp = std::env::temp_dir().join(format!("forge-openfolder-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        let dir = tmp.join("proj");
        std::fs::create_dir_all(&dir).unwrap();
        let p = e.add_project(&dir.to_string_lossy()).unwrap();
        e.store.set_setting("editor", &json!("forge-no-such-editor-v2")).unwrap();
        let seg = ["api", "projects", p.id.as_str(), "open"];
        let call = |c: Caller, b: Value| authority::with_caller(c, || route(&e, &Method::Post, &seg, &BTreeMap::new(), &b));
        for c in [Caller::agent(), Caller::Nobody] {
            assert_eq!(call(c.clone(), json!({"what": "folder"})).unwrap_err().0, 403, "{c:?}");
        }
        // The folder became a file of the same name.
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, "echo hi").unwrap();
        let (st, msg) = call(Caller::Window, json!({"what": "folder"})).unwrap_err();
        assert_eq!(st, 400);
        assert!(msg.contains("plain folder"), "{msg}");
        for c in [Caller::Window, Caller::agent()] {
            let (st, msg) = call(c, json!({"what": "editor"})).unwrap_err();
            assert_eq!(st, 400);
            assert!(msg.contains("plain folder"), "{msg}");
        }
        // A folder again, but no editor: an error naming it.
        std::fs::remove_file(&dir).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let (st, msg) = call(Caller::agent(), json!({"what": "editor"})).unwrap_err();
        assert_eq!(st, 400);
        assert!(msg.contains("can't find your editor"), "{msg}");
        // A link to a folder is not a plain folder either.
        #[cfg(unix)]
        {
            let real = tmp.join("real");
            std::fs::create_dir_all(&real).unwrap();
            let link = tmp.join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(crate::platform::plain_folder(&link).is_err());
            assert!(crate::platform::plain_folder(&real).is_ok());
        }
        assert!(crate::platform::package_component(std::path::Path::new("/Users/a/projects/Tool.app")));
        assert!(crate::platform::package_component(std::path::Path::new("/Users/a/x.command/sub")));
        assert!(!crate::platform::package_component(std::path::Path::new("/Users/a/projects/shop")));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
