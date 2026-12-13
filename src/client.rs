//! Talking to the Forge daemon, and starting it when it isn't running (the on-demand part: nothing runs until the
//! UI, the CLI or Claude asks for it).
//!
//! Two kinds of client (docs/audit/FIX-PLAN.md 1.3, 1.4):
//! - **Agents** (`forge mcp`, the CLI, the hooks, the relay) send the agent token from the engine's data folder.
//! - **The window** signs every request with its own key (`windowid`), after checking the engine is the engine: it
//!   learns the engine's identity over a channel it controls (the spawn pipe, or `forge engine-id`), and whatever
//!   answers on the port must prove it holds that identity (`POST /api/window/hello`). A fake server on the port gets
//!   a hello and nothing else. What the window sends in a body is sealed to that engine run.
//!
//! `alive` and `is_forge` are liveness checks only: they decide nothing about trust.

use crate::windowid::{self, EngineId, HelloAsk, PinState, Session, WindowKey};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Client {
    base: String,
    port: u16,
    /// `FORGE_TOKEN`, from setups that set one (the engine still accepts it).
    env_token: Option<String>,
    /// `FORGE_SETUP_TOKEN`: an agent setup session's own token (its run's tools only), sent instead of the agent token.
    setup_token: Option<String>,
    /// The agent token (`authority::agent_token_path`): None until read, then what was read. Read again after a 401
    /// (the engine restarted with a new one).
    token: Arc<RwLock<Option<Option<String>>>>,
    /// The window's side: its key and its link to the engine. None for the CLI and agents.
    window: Option<Arc<WindowSide>>,
    agent: ureq::Agent,
}

struct WindowSide {
    /// None: no key could be made or read (or a debug run's fixed test key, `FORGE_TEST_WINDOW_KEY`).
    key: RwLock<Option<Arc<WindowKey>>>,
    /// Why there is no key: its file is there but can't be read. The window asks instead of making a new one.
    key_err: Mutex<Option<String>>,
    link: Mutex<Link>,
    /// One engine restart for enrolment at a time.
    restart: Mutex<()>,
    /// The window restarted an idle engine it couldn't enrol with by itself once already (never twice in a run).
    auto_restarted: std::sync::atomic::AtomicBool,
}

impl WindowSide {
    fn key(&self) -> Option<Arc<WindowKey>> {
        self.key.read().unwrap().clone()
    }
}

#[derive(Default)]
struct Link {
    /// The identity the engine this window started printed on its pipe: tried first by the next hello.
    announced: Option<EngineId>,
    /// The enrol secret that engine printed with it (its run, the secret): what a first enrolment needs.
    enrol: Option<(String, String)>,
    engine: Option<EngineId>,
    session: Option<Session>,
    /// How far the engine's clock is ahead of this one (ms), from its last hello: requests are signed on its clock.
    offset: i64,
    trust: Trust,
    /// When the last attempt ended badly: a bad state is not tried again for a few seconds.
    failed_at: Option<Instant>,
    /// Tests: the engine's identity, as a channel the window controls would give it.
    #[cfg(test)]
    given: Option<EngineId>,
    /// Tests: what the engine's local socket answers when asked again (with `pinned` and `busy`).
    #[cfg(test)]
    socket: Option<EngineId>,
}

/// Whether the window trusts what answers on its port, for the window's banners (P3).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Trust {
    /// Not checked yet (or the engine isn't running).
    #[default]
    Unknown,
    /// The engine proved itself and trusts this window.
    Ok,
    /// The engine is the engine, but another window's key is pinned: "Take back".
    OtherWindow,
    /// Something answers on the port that is not the engine: the window sends it nothing.
    Impostor { port: u16 },
    /// The engine's identity couldn't be read (why).
    NoProof(String),
    /// The engine trusts no window yet, and another program started it (so this window has no enrol secret): a
    /// restart from here enrols. `busy` apps and deploys run, which a restart stops (with none, the window restarts
    /// by itself). None: the engine's answer couldn't be confirmed (an older engine, or one not signed by the engine
    /// that answered the hello, REVIEW-2 N4): the person decides, the window does nothing by itself.
    Unpinned { busy: Option<u32> },
    /// The window's key file is there but can't be read (why): Try again, or make a new key.
    NoKey(String),
    /// The window can't confirm where it agreed the engine runs (`runtime::Location::Unconfirmed`): it trusts no
    /// engine until the person answers.
    Unplaced,
}

impl Trust {
    /// The window's sentence for a state that isn't fine.
    pub fn sentence(&self) -> Option<String> {
        match self {
            Trust::OtherWindow => Some(windowid::OTHER_WINDOW.into()),
            Trust::Impostor { port } => Some(format!("Something else is answering as Forge on port {port}. Forge sent it nothing.")),
            Trust::NoProof(why) => Some(format!("Forge can't check which engine is answering: {why}")),
            Trust::Unpinned { busy } => Some(format!(
                "Forge's engine was started by another program and trusts no window yet. Restart it from this window to trust this window{}.",
                match busy {
                    Some(0) => String::new(),
                    Some(1) => " (the 1 running app stops)".into(),
                    Some(n) => format!(" (the {n} running apps stop)"),
                    None => " (Forge can't confirm whether apps run: any that do stop)".into(),
                }
            )),
            Trust::NoKey(why) => Some(why.clone()),
            Trust::Unplaced => Some("Forge can't confirm where its engine runs: answer the question in the window first.".into()),
            _ => None,
        }
    }

    fn refusal(&self) -> Refusal {
        let (status, code) = match self {
            Trust::OtherWindow => (403, "other-window"),
            Trust::Impostor { .. } => (421, "impostor"),
            Trust::Unpinned { .. } => (403, "needs-restart"),
            Trust::NoKey(_) => (503, "no-key"),
            Trust::Unplaced => (503, "unplaced"),
            _ => (503, "no-proof"),
        };
        let error = self.sentence().unwrap_or_else(|| "Forge's window isn't connected to its engine yet.".into());
        Refusal { status, error: error.clone(), body: json!({"error": error, "code": code, "window": true}) }
    }
}

/// How one request is sent.
enum Cred {
    None,
    Signed { run: String, session: Option<Session>, offset: i64 },
    /// A debug build's scripted run: its fixed plain key (`FORGE_TEST_WINDOW_KEY`).
    TestKey(String),
}

const HELLO: &str = "/api/window/hello";
/// A hello whose engine clock moved this far from the offset used is said again on the engine's clock.
const CLOCK_RETRY_MS: i64 = 10_000;
const ENROLL: &str = "/api/window/enroll";

fn mk(t: u64) -> ureq::Agent {
    ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(t))).http_status_as_error(false).build().into()
}

/// The identity channel's signed `pinned` and `busy` for `id`, verified with the run key a hello on the port `id`
/// names just proved (as `link` does), on the engine's clock that hello gave. None: nothing there proves the key (a
/// program that answers the channel made its own), or the state is unsigned or stale (REVIEW-3 T3).
#[cfg(feature = "ui")]
pub fn proven_state(id: &EngineId) -> Option<(bool, u32)> {
    let c = Client::new(id.port);
    let ask = HelloAsk::new();
    let body = serde_json::to_vec(&ask.body()).unwrap_or_default();
    let sent = windowid::now_ms();
    let v = finish_full(c.raw(&mk(5), "POST", HELLO, Some(&body), "", "")).ok()?;
    let hl = ask.check_sent(id, &v, sent).ok()?;
    id.verified_state(&id.key, windowid::now_ms() + hl.offset)
}

impl Client {
    pub fn new(port: u16) -> Self {
        Client {
            base: format!("http://127.0.0.1:{port}"),
            port,
            env_token: std::env::var("FORGE_TOKEN").ok().filter(|t| !t.is_empty()),
            setup_token: std::env::var("FORGE_SETUP_TOKEN").ok().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()),
            token: Default::default(),
            window: None,
            agent: mk(120),
        }
    }

    /// The client of the Forge window: it signs as the window (the person). Only the window process gets one
    /// (`windowid::mark_window_process`); anywhere else (a CLI verb) it stays an agent's client.
    #[cfg(any(feature = "ui", test))]
    pub fn window(mut self) -> Self {
        let test_key = test_window_key().is_some();
        if !windowid::is_window_process() && !test_key {
            return self;
        }
        let (key, key_err) = match test_key {
            true => (None, None),
            false => match windowid::window_key() {
                Ok(k) => (Some(Arc::new(k)), None),
                Err(m) => {
                    eprintln!("[forge] the window's key: {m}");
                    (None, Some(m))
                }
            },
        };
        self.window = Some(Arc::new(WindowSide { key: RwLock::new(key), key_err: Mutex::new(key_err), link: Default::default(), restart: Default::default(), auto_restarted: Default::default() }));
        self
    }

    /// Tests: this window client's engine identity, as `forge engine-id` would give it.
    #[cfg(test)]
    pub fn with_engine(self, id: EngineId) -> Self {
        if let Some(w) = &self.window {
            w.link.lock().unwrap().given = Some(id);
        }
        self
    }

    /// Tests: this window started the engine: its identity and enrol secret, as its spawn pipe gives them.
    #[cfg(test)]
    pub fn with_announced(self, a: windowid::Announced) -> Self {
        if let Some(w) = &self.window {
            let mut l = w.link.lock().unwrap();
            l.enrol = a.enrol.map(|s| (a.id.run.clone(), s));
            l.given = Some(a.id);
        }
        self
    }

    /// Tests: the window's idea of the engine's clock (ms ahead of this one), as a stale hello left it.
    #[cfg(test)]
    pub fn with_offset(self, ms: i64) -> Self {
        if let Some(w) = &self.window {
            w.link.lock().unwrap().offset = ms;
        }
        self
    }

    /// Tests: what the engine's local socket answers when the window asks it again.
    #[cfg(test)]
    pub fn with_socket(self, id: EngineId) -> Self {
        if let Some(w) = &self.window {
            w.link.lock().unwrap().socket = Some(id);
        }
        self
    }

    /// Tests: the agent token to send.
    #[cfg(test)]
    pub fn with_token(self, t: &str) -> Self {
        *self.token.write().unwrap() = Some(Some(t.to_string()));
        self
    }

    pub fn is_window(&self) -> bool {
        self.window.is_some()
    }

    /// Whether the window trusts what answers (Unknown for other clients).
    #[cfg(any(feature = "ui", test))]
    pub fn trust(&self) -> Trust {
        self.window.as_ref().map(|w| w.link.lock().unwrap().trust.clone()).unwrap_or_default()
    }

    /// Checks the engine again now (a banner's Try again), and returns the result.
    #[cfg(feature = "ui")]
    pub fn check_trust(&self) -> Trust {
        if let Some(w) = &self.window {
            w.link.lock().unwrap().failed_at = None;
            let _ = self.link(w, true);
        }
        self.trust()
    }

    /// The window's Take back (and its Restart for an engine another program started): stops the engine, forgets
    /// the window it trusts, starts it again from here (so this window reads its enrol secret on the spawn pipe) and
    /// enrols this window.
    #[cfg(feature = "ui")]
    pub fn take_back(&self) -> Result<(), String> {
        let Some(w) = &self.window else { return Err("Only the Forge window can take back the controls.".into()) };
        self.restart_and_enrol(w)
    }

    /// The answer when the window's key file can't be read: read it again, or (`start_over`) keep it aside and make
    /// a new key (the engine then trusts a different window, and Take back makes it this one).
    #[cfg(feature = "ui")]
    pub fn key_again(&self, start_over: bool) -> Result<(), String> {
        let Some(w) = &self.window else { return Err("Only the Forge window has a key.".into()) };
        let k = if start_over { windowid::new_window_key()? } else { windowid::window_key()? };
        *w.key.write().unwrap() = Some(Arc::new(k));
        *w.key_err.lock().unwrap() = None;
        {
            let mut l = w.link.lock().unwrap();
            l.trust = Trust::Unknown;
            l.failed_at = None;
        }
        let _ = self.link(w, true);
        Ok(())
    }

    fn restart_and_enrol(&self, w: &WindowSide) -> Result<(), String> {
        // Tests never stop an engine on this computer's data folder.
        if cfg!(test) {
            return Err("tests don't restart engines".into());
        }
        let _one = w.restart.lock().unwrap();
        // Another click (or the window by itself) did it meanwhile.
        if w.link.lock().unwrap().trust == Trust::Ok {
            return Ok(());
        }
        match crate::runtime::wsl_target() {
            Some(t) => crate::runtime::wsl_window_reset(&t)?,
            None => {
                windowid::reset(&crate::platform::data_dir(), true)?;
            }
        }
        {
            let mut l = w.link.lock().unwrap();
            l.trust = Trust::Unknown;
            l.failed_at = None;
            l.session = None;
            l.enrol = None;
            l.announced = None;
        }
        self.ensure(self.port)?;
        self.link(w, true).map(|_| ()).map_err(|r| r.error)
    }

    /// The `Authorization` header: a setup session's own token (`FORGE_SETUP_TOKEN`), else the agent token (read from the engine's data folder; inside WSL only once a request
    /// was refused, as reading it there starts `wsl.exe`), else `FORGE_TOKEN`. The window signs instead.
    fn auth(&self) -> String {
        if self.window.is_none()
            && let Some(t) = &self.setup_token
        {
            return format!("Bearer {t}");
        }
        let mut t = None;
        if self.window.is_none() {
            let known = self.token.read().unwrap().clone();
            t = match known {
                Some(t) => t,
                None if crate::runtime::wsl_target().is_none() => self.reload_token(),
                None => None,
            };
        }
        t.or_else(|| self.env_token.clone()).map(|t| format!("Bearer {t}")).unwrap_or_default()
    }

    fn reload_token(&self) -> Option<String> {
        let t = load_agent_token();
        *self.token.write().unwrap() = Some(t.clone());
        t
    }

    /// One request, sent with this client's credential. A refusal that says the credential is stale (the engine
    /// restarted: a new agent token, a new run) refreshes it and sends once more.
    fn call(&self, agent: &ureq::Agent, method: &str, path: &str, body: Option<&Value>) -> Result<Value, Refusal> {
        let first = self.call_once(agent, method, path, body, false);
        let Err(r) = &first else { return first };
        let stale = match &self.window {
            None => r.status == 401,
            Some(_) => r.status == 401 || (r.status == 403 && r.body["window"] == true && r.body["code"].is_null()) || (r.status == 400 && r.error.starts_with(windowid::SEALED_ELSEWHERE)),
        };
        if !stale {
            return first;
        }
        if self.window.is_none() {
            self.reload_token();
        }
        self.call_once(agent, method, path, body, true)
    }

    fn call_once(&self, agent: &ureq::Agent, method: &str, path: &str, body: Option<&Value>, fresh: bool) -> Result<Value, Refusal> {
        let cred = match &self.window {
            Some(w) => self.link(w, fresh)?,
            None => Cred::None,
        };
        let writes = matches!(method, "POST" | "PUT" | "PATCH");
        let mut bytes = writes.then(|| serde_json::to_vec(body.unwrap_or(&Value::Null)).unwrap_or_default());
        if let (Cred::Signed { run, session: Some(s), .. }, Some(b)) = (&cred, &bytes) {
            bytes = Some(serde_json::to_vec(&windowid::seal(s, run, b)).unwrap_or_default());
        }
        let header = match &cred {
            Cred::None => String::new(),
            Cred::TestKey(k) => k.clone(),
            Cred::Signed { run, offset, .. } => match self.window.as_ref().and_then(|w| w.key()) {
                Some(k) => k.header_offset(run, method, path, bytes.as_deref().unwrap_or(b""), *offset),
                None => String::new(),
            },
        };
        finish_full(self.raw(agent, method, path, bytes.as_deref(), &header, &self.auth()))
    }

    fn raw(&self, agent: &ureq::Agent, method: &str, path: &str, body: Option<&[u8]>, window: &str, auth: &str) -> Result<ureq::http::Response<ureq::Body>, ureq::Error> {
        let url = format!("{}{path}", self.base);
        let h = windowid::HEADER;
        let with = |rq: ureq::RequestBuilder<ureq::typestate::WithBody>| rq.header("Authorization", auth).header(h, window).header("Content-Type", "application/json").send(body.unwrap_or(b"{}"));
        match method {
            "POST" => with(agent.post(&url)),
            "PUT" => with(agent.put(&url)),
            "PATCH" => with(agent.patch(&url)),
            "DELETE" => agent.delete(&url).header("Authorization", auth).header(h, window).call(),
            _ => agent.get(&url).header("Authorization", auth).header(h, window).call(),
        }
    }

    /// The window's credential for the next request: checks the engine first when that hasn't been done (or `fresh`).
    /// An idle engine another program started (no pin, no enrol secret here) is restarted from here once, by itself.
    fn link(&self, w: &WindowSide, fresh: bool) -> Result<Cred, Refusal> {
        if let Some(k) = test_window_key() {
            return Ok(Cred::TestKey(k));
        }
        let r = {
            let mut l = w.link.lock().unwrap();
            if !fresh && l.trust == Trust::Ok {
                return Ok(Cred::Signed { run: l.engine.as_ref().map(|i| i.run.clone()).unwrap_or_default(), session: l.session.clone(), offset: l.offset });
            }
            if let Some(t) = l.failed_at
                && t.elapsed() < Duration::from_secs(3)
                && l.trust != Trust::Unknown
            {
                return Err(l.trust.refusal());
            }
            let r = self.establish(w, &mut l);
            l.failed_at = match (&r, &l.trust) {
                (Err(_), Trust::OtherWindow | Trust::Impostor { .. } | Trust::NoProof(_) | Trust::Unpinned { .. } | Trust::NoKey(_) | Trust::Unplaced) => Some(Instant::now()),
                _ => None,
            };
            r
        };
        // Only on a signed, fresh "no pin, nothing runs" from the engine that passed the hello (N4).
        let idle_unpinned = r.is_err() && w.link.lock().unwrap().trust == (Trust::Unpinned { busy: Some(0) });
        if idle_unpinned && !update_settling() && !w.auto_restarted.swap(true, std::sync::atomic::Ordering::SeqCst) {
            eprintln!("[forge] the engine trusts no window and another program started it: restarting it from this window");
            if self.restart_and_enrol(w).is_ok() {
                let r = self.link(w, false);
                // Recorded in the engine's events, and shown by the window's "another program took the controls"
                // notice (N4): a pin cleared behind the window's back is not repaired silently.
                if r.is_ok() {
                    let _ = self.send("POST", "/api/window/repaired", &json!({}));
                }
                return r;
            }
        }
        r
    }

    fn establish(&self, w: &WindowSide, l: &mut Link) -> Result<Cred, Refusal> {
        l.session = None;
        // Where the engine runs isn't confirmed (the window's place record can't be read): no engine is trusted.
        if matches!(crate::runtime::location(), crate::runtime::Location::Unconfirmed { .. }) {
            l.trust = Trust::Unplaced;
            return Err(l.trust.refusal());
        }
        let Some(key) = w.key() else {
            if let Some(why) = w.key_err.lock().unwrap().clone() {
                l.trust = Trust::NoKey(why);
                return Err(l.trust.refusal());
            }
            l.trust = Trust::NoProof("the window has no key of its own".into());
            return Err(l.trust.refusal());
        };
        // Candidates in order: what this window's own engine printed on its pipe, then the identity channel.
        let mut candidates: Vec<EngineId> = l.announced.take().into_iter().collect();
        #[allow(unused_mut)]
        let mut asked_channel = false;
        // Tests that name the engine use that name only.
        #[cfg(test)]
        if let Some(id) = l.given.clone() {
            candidates.push(id);
            asked_channel = true;
        }
        let mut last = None;
        loop {
            let id = match candidates.pop() {
                Some(id) => id,
                None if !asked_channel => {
                    asked_channel = true;
                    match self.engine_identity() {
                        // Tests without a given identity take what the port claims, as if this window started that
                        // engine: its enrol secret comes along.
                        #[cfg(test)]
                        Ok(id) => {
                            if let Some(sec) = windowid::test_secret_of(&id.run) {
                                l.enrol = Some((id.run.clone(), sec));
                            }
                            id
                        }
                        #[cfg(not(test))]
                        Ok(id) => id,
                        Err(why) if last.is_none() => {
                            l.trust = Trust::NoProof(why);
                            return Err(l.trust.refusal());
                        }
                        Err(_) => break,
                    }
                }
                None => break,
            };
            match self.hello(&key, &id, l) {
                Ok(c) => return Ok(c),
                Err(r) if l.trust == (Trust::Impostor { port: self.port }) => last = Some(r),
                Err(r) => return Err(r),
            }
        }
        Err(last.unwrap_or_else(|| l.trust.refusal()))
    }

    /// Hello with the engine `id` claims to be; on its clock when ours is off; enrolment when this window holds the
    /// run's enrol secret (it started the engine). Not trusted otherwise: the identity channel tells an engine with
    /// no pin (`Unpinned`: restart it from here) from one that trusts another window (`OtherWindow`: Take back).
    fn hello(&self, key: &WindowKey, id: &EngineId, l: &mut Link) -> Result<Cred, Refusal> {
        let quick = mk(15);
        let (mut enrolled, mut retimed) = (false, false);
        loop {
            let ask = HelloAsk::new();
            let body = serde_json::to_vec(&ask.body()).unwrap_or_default();
            let h = key.header_offset(&id.run, "POST", HELLO, &body, l.offset);
            let sent = windowid::now_ms();
            let (status, v) = match finish_full(self.raw(&quick, "POST", HELLO, Some(&body), &h, "")) {
                Ok(v) => (200, v),
                Err(r) if r.status == 0 => {
                    l.trust = Trust::Unknown;
                    return Err(r);
                }
                Err(r) => (r.status, r.body),
            };
            let Some(hl) = (if status == 200 { ask.check_sent(id, &v, sent).ok() } else { None }) else {
                l.trust = Trust::Impostor { port: self.port };
                return Err(l.trust.refusal());
            };
            let moved = (hl.offset - l.offset).abs();
            l.offset = hl.offset;
            if hl.pin == PinState::Match {
                l.engine = Some(id.clone());
                l.session = hl.session.clone();
                l.trust = Trust::Ok;
                return Ok(Cred::Signed { run: id.run.clone(), session: hl.session, offset: l.offset });
            }
            // The engine couldn't check the signature because the clocks are apart (WSL after sleep): once more, on
            // its clock.
            if !retimed && moved > CLOCK_RETRY_MS {
                retimed = true;
                continue;
            }
            let secret = l.enrol.as_ref().filter(|(run, _)| *run == id.run).map(|x| x.1.clone());
            if enrolled || (secret.is_none() && hl.pin != PinState::None) {
                break;
            }
            enrolled = true;
            let body = serde_json::to_vec(&key.enroll_body(&id.run, secret.as_deref())).unwrap_or_default();
            let h = key.header_offset(&id.run, "POST", ENROLL, &body, l.offset);
            match finish_full(self.raw(&quick, "POST", ENROLL, Some(&body), &h, "")) {
                Ok(_) => {
                    l.enrol = None;
                    continue;
                }
                Err(r) if r.status == 403 => {
                    l.enrol = None;
                    break;
                }
                Err(r) => return Err(r),
            }
        }
        l.trust = match self.socket_identity(id, l) {
            Ok(now) if now.run == id.run => Self::unpinned_or_other(&now, &id.key, windowid::now_ms() + l.offset),
            _ => Trust::OtherWindow,
        };
        Err(l.trust.refusal())
    }

    /// What the identity channel's answer means for an engine that didn't take this window (N4). Its `pinned` and `busy`
/// count only when signed by `key` (the run key the hello just proved on the port) and fresh by the engine's clock
/// (`engine_now`); otherwise the window can't confirm them: "no pin" becomes `Unpinned { busy: None }` (the person
/// decides, nothing happens by itself), anything else Take back.
fn unpinned_or_other(now: &EngineId, key: &str, engine_now: i64) -> Trust {
    match now.verified_state(key, engine_now) {
        Some((false, busy)) => Trust::Unpinned { busy: Some(busy) },
        Some((true, _)) => Trust::OtherWindow,
        None if now.pinned == Some(false) => Trust::Unpinned { busy: None },
        None => Trust::OtherWindow,
    }
}

/// What the engine's identity channel answers now (whether a window is pinned, how many apps run): `id` itself
    /// when it was just read there.
    fn socket_identity(&self, id: &EngineId, _l: &Link) -> Result<EngineId, String> {
        #[cfg(test)]
        if let Some(id) = _l.socket.clone() {
            return Ok(id);
        }
        if id.pinned.is_some() {
            return Ok(id.clone());
        }
        self.engine_identity()
    }

    /// Who the engine is, from a channel the window controls: inside WSL `forge engine-id` there, here the engine's
    /// local socket or pipe (both check the answer comes from the process holding the engine's lock).
    fn engine_identity(&self) -> Result<EngineId, String> {
        if cfg!(test) {
            return self.claimed_identity();
        }
        match crate::runtime::wsl_target() {
            Some(t) => crate::runtime::wsl_engine_id(&t),
            None => windowid::engine_id(&crate::platform::data_dir()),
        }
    }

    /// Tests without a given identity: what the port claims (only tests take it).
    #[cfg(test)]
    fn claimed_identity(&self) -> Result<EngineId, String> {
        let ask = HelloAsk::new();
        let v = finish_full(self.raw(&mk(15), "POST", HELLO, Some(ask.body().to_string().as_bytes()), "", "")).map_err(|r| r.error)?;
        HelloAsk::claimed(&v, self.port).ok_or_else(|| "no identity".into())
    }

    #[cfg(not(test))]
    fn claimed_identity(&self) -> Result<EngineId, String> {
        Err("no identity".into())
    }

    pub fn get(&self, path: &str) -> Result<Value, String> {
        self.call(&self.agent, "GET", path, None).map_err(|x| x.error)
    }

    /// POST to the MCP endpoint, naming the setup run this session belongs to (FORGE_SETUP_RUN, set by Forge in a
    /// setup session's MCP config): Forge then holds the session to that run (its projects, until it ends).
    pub fn send_mcp(&self, body: &Value, setup_run: Option<&str>) -> Result<Value, String> {
        let url = format!("{}/api/mcp", self.base);
        let go = |auth: &str| {
            let mut rq = self.agent.post(&url).header("Authorization", auth);
            if let Some(r) = setup_run.filter(|r| !r.is_empty()) {
                rq = rq.header("X-Forge-Setup-Run", r);
            }
            finish_full(rq.send_json(body))
        };
        match go(&self.auth()) {
            Err(r) if r.status == 401 => {
                self.reload_token();
                go(&self.auth()).map_err(|x| x.error)
            }
            r => r.map_err(|x| x.error),
        }
    }

    pub fn send(&self, method: &str, path: &str, body: &Value) -> Result<Value, String> {
        self.send_full(method, path, body).map_err(|x| x.error)
    }

    /// `send`, keeping the whole JSON body of a refusal (`blockers`, `lastBlockers`, …) next to its sentence. The
    /// sentence is the same one `send` gives.
    pub fn send_full(&self, method: &str, path: &str, body: &Value) -> Result<Value, Refusal> {
        self.call(&self.agent, method, path, Some(body))
    }

    /// A Forge engine (3.x or later) answers here (not just anything listening: Forge v2 and other apps use 7420 too). Liveness
    /// only: whether it is the engine is the hello's job.
    pub fn alive(&self) -> bool {
        let quick: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_millis(600))).build().into();
        quick
            .get(format!("{}/api/health", self.base))
            .call()
            .ok()
            .and_then(|mut r| r.body_mut().read_json::<Value>().ok())
            .is_some_and(|v| v["ok"] == true && v["version"].as_str().is_some_and(|x| x.split('.').next().and_then(|m| m.parse::<u32>().ok()).is_some_and(|m| m >= 3)))
    }

    /// Whether a Forge (any version, even a slow one) holds this port. Liveness only.
    pub fn is_forge(&self, wait: Duration) -> bool {
        let slow: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(wait)).build().into();
        slow.get(format!("{}/api/health", self.base)).call().ok().and_then(|mut r| r.body_mut().read_json::<Value>().ok()).is_some_and(|v| v["ok"] == true && v["version"].is_string())
    }

    /// Start `forge daemon` in the background if nothing answers, then wait for it. The window keeps the identity
    /// the engine it started prints on its pipe (checked by the first hello).
    pub fn ensure(&self, port: u16) -> Result<(), String> {
        if self.alive() {
            return Ok(());
        }
        // Inside WSL while Forge on Windows runs its engine elsewhere: never start a second one here.
        if let Some(why) = crate::runtime::engine_refusal() {
            return Err(why);
        }
        // A WSL distro may have to boot first: give it longer.
        let wsl = crate::runtime::wsl_target();
        let announced = match &wsl {
            Some(t) => crate::runtime::spawn_wsl_daemon(t, port, self.window.is_some())?,
            None => spawn(port, self.window.is_some())?,
        };
        let end = Instant::now() + Duration::from_secs(if wsl.is_some() { 60 } else { 15 });
        while Instant::now() < end {
            if self.alive() {
                if let (Some(w), Some(rx)) = (&self.window, &announced)
                    && let Ok(a) = rx.recv_timeout(Duration::from_secs(if wsl.is_some() { 6 } else { 2 }))
                {
                    let mut l = w.link.lock().unwrap();
                    l.enrol = a.enrol.map(|s| (a.id.run.clone(), s));
                    l.announced = Some(a.id);
                }
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(match wsl {
            Some(t) => format!("Forge did not start in WSL ({}): run `{} daemon` there to see why", t.distro, t.forge),
            None => "Forge did not start: run `forge daemon` to see why".into(),
        })
    }
}

/// This window was started by an update script whose watcher still judges the new engine (`rollback`'s
/// `FORGE_UPDATE_WINDOW_MARK`): an engine restart now would look like a crash and roll the update back. Settled when
/// the watcher removed the mark (after its minute of stable answers), or after 4 minutes.
fn update_settling() -> bool {
    static SINCE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let Some(mark) = std::env::var_os("FORGE_UPDATE_WINDOW_MARK").filter(|m| !m.is_empty()) else { return false };
    let age = SINCE.get_or_init(Instant::now).elapsed();
    age < Duration::from_secs(240) && (age < Duration::from_secs(75) || std::path::Path::new(&mark).exists())
}

/// The answer, or the refusal with its whole JSON body (Null when it wasn't JSON).
fn finish_full(r: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Value, Refusal> {
    let mut r = r.map_err(|e| Refusal { status: 0, error: format!("Forge is not reachable: {e}"), body: Value::Null })?;
    let status = r.status().as_u16();
    let v: Value = r.body_mut().read_json().unwrap_or(Value::Null);
    if (200..300).contains(&status) { Ok(v) } else { Err(Refusal::of(status, v)) }
}

/// An answer that wasn't a success: its sentence (what `send` returns as its error) and its whole JSON body.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Refusal {
    /// The HTTP status; 0 when Forge didn't answer at all.
    pub status: u16,
    pub error: String,
    /// The answer's JSON (Null when it wasn't JSON or Forge didn't answer).
    pub body: Value,
}

impl Refusal {
    pub fn of(status: u16, body: Value) -> Refusal {
        Refusal { status, error: body["error"].as_str().unwrap_or("request failed").to_string(), body }
    }

    /// The engine's blockers that came with it (`blockers`, else `lastBlockers`, also inside `status`): [] when none.
    pub fn blockers(&self) -> Vec<Value> {
        let b = &self.body;
        [&b["blockers"], &b["lastBlockers"], &b["status"]["lastBlockers"]].into_iter().find_map(|x| x.as_array().filter(|a| !a.is_empty()).cloned()).unwrap_or_default()
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.error)
    }
}

/// The agent token of the engine this computer uses (`authority::agent_token_path`; inside WSL read through
/// `wsl.exe`, as the relay reads `relay.key`). Tests never read this computer's real file.
pub(crate) fn load_agent_token() -> Option<String> {
    if cfg!(test) {
        return None;
    }
    let raw = match crate::runtime::wsl_target() {
        Some(t) => crate::runtime::wsl_data_file(&t, crate::authority::AGENT_TOKEN_FILE),
        None => std::fs::read_to_string(crate::authority::agent_token_path(&crate::platform::data_dir())).ok(),
    };
    raw.map(|x| x.trim().to_string()).filter(|x| (16..=256).contains(&x.len()))
}

/// Debug builds only: scripted runs share one window key (`FORGE_TEST_WINDOW_KEY`).
fn test_window_key() -> Option<String> {
    #[cfg(debug_assertions)]
    if let Ok(k) = std::env::var("FORGE_TEST_WINDOW_KEY")
        && k.len() >= 16
    {
        return Some(k);
    }
    None
}

/// Starts `forge daemon`. `announce` (the window): its stdout is a pipe, and the identity line it prints arrives on
/// the receiver, with the one-time enrol secret this window made and handed it on stdin (`--enrol-stdin`).
fn spawn(port: u16, announce: bool) -> Result<Option<std::sync::mpsc::Receiver<windowid::Announced>>, String> {
    use std::process::Stdio;
    let exe = crate::update::kind::launch_path().map_err(|e| e.to_string())?;
    let mut c = std::process::Command::new(exe);
    c.args(["daemon", "--port", &port.to_string()]);
    if announce {
        c.arg("--enrol-stdin");
    }
    c.stdin(if announce { Stdio::piped() } else { Stdio::null() }).stdout(if announce { Stdio::piped() } else { Stdio::null() }).stderr(Stdio::null());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        c.pre_exec(|| {
            libc::setsid();
            // SAFETY: only async-signal-safe fcntl/close calls, as `close_inherited` documents.
            crate::update::rollback::close_inherited();
            Ok(())
        });
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        keep_std_handles();
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let mut child = c.spawn().map_err(|e| format!("could not start the Forge daemon: {e}"))?;
    Ok(hand_over(&mut child))
}

/// The window's side of `--enrol-stdin`: a new one-time enrol secret written to the engine's stdin (then closed), and
/// the identity line read from its stdout, which arrives on the receiver with that secret. None without a stdout pipe.
pub(crate) fn hand_over(child: &mut std::process::Child) -> Option<std::sync::mpsc::Receiver<windowid::Announced>> {
    use std::io::Write;
    let secret = child.stdin.take().and_then(|mut w| {
        let s = windowid::new_enrol_secret();
        (writeln!(w, "{s}").is_ok() && w.flush().is_ok()).then_some(s)
    });
    child.stdout.take().map(|out| read_announce(out, secret))
}

/// Reads the identity line from a starting engine's stdout (the pipe closes after it); `secret`: the enrol secret this
/// window handed that engine, which the line never carries.
pub(crate) fn read_announce(out: impl std::io::Read + Send + 'static, secret: Option<String>) -> std::sync::mpsc::Receiver<windowid::Announced> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead;
        // The first lines only (a login shell may print some first); the engine stops writing after its identity line.
        for line in std::io::BufReader::new(out).lines().take(50).map_while(Result::ok) {
            if let Some(a) = windowid::parse_announce(&line) {
                let _ = tx.send(windowid::Announced { enrol: secret, ..a });
                return;
            }
        }
    });
    rx
}

/// Our own stdin/stdout/stderr may be pipes (Claude Code running `forge mcp`, a shell pipeline). Windows hands every
/// inheritable handle to a child, and a daemon (or the `wsl.exe` hosting one) holding the caller's pipe keeps it from
/// ever closing, so the caller hangs. Make ours non-inheritable before starting one; it gets fresh NUL handles.
#[cfg(windows)]
pub fn keep_std_handles() {
    unsafe {
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
        for h in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let handle = GetStdHandle(h);
            if !handle.is_null() {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

/// The port to talk to the engine on: FORGE_PORT, else the one remembered in client.json, else 7420. When that port is
/// held by another program (not a Forge v3 engine), a free one nearby is picked and remembered, so the window, the CLI
/// and `forge mcp` all agree on it from then on. A hint only: the window's hello decides whether what answers there is
/// the engine.
pub fn resolve_port(default: u16) -> u16 {
    if let Some(p) = std::env::var("FORGE_PORT").ok().and_then(|p| p.parse().ok()) {
        return p;
    }
    // An engine already runs on this data folder: its port is the port, whatever client.json or the default say.
    if crate::runtime::wsl_target().is_none()
        && let Some((_, p)) = crate::enginelock::running(&crate::platform::data_dir())
    {
        return p;
    }
    // Inside WSL with Forge on Windows: Windows' port is the port (never this side's own, which may have drifted).
    if let Some(p) = crate::runtime::windows_home().port() {
        return p.unwrap_or(default);
    }
    let mut cfg = crate::runtime::load();
    let port = cfg.port.unwrap_or(default);
    // Forge on Windows with its engine in WSL: WSL holds the port for a while after that engine exits (an update, a
    // restart). Moving now would leave Windows and WSL on different ports, each starting its own engine.
    if crate::runtime::wsl_target().is_some() {
        let end = Instant::now() + Duration::from_secs(45);
        while Instant::now() < end && !crate::platform::port_free(port) && !Client::new(port).alive() {
            std::thread::sleep(Duration::from_millis(500));
        }
    }
    if crate::platform::port_free(port) || Client::new(port).alive() {
        return port;
    }
    // A Forge that is busy (an update, a slow start) answers late: never move away from it, or a second engine starts
    // on the next port and the two fight over the remote port (seen with the WSL engine on 7420, Windows moved to 7421).
    if Client::new(port).is_forge(Duration::from_secs(8)) {
        return port;
    }
    let Some(free) = (default + 1..default + 80).find(|p| crate::platform::port_free(*p) || Client::new(*p).alive()) else { return port };
    cfg.port = Some(free);
    let _ = crate::runtime::save(&cfg);
    free
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use serde_json::json;

    /// A server that answers each path with a fixed (status, body, content type).
    fn serve(answers: Vec<(&'static str, u16, &'static str)>) -> u16 {
        let s = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = s.server_addr().to_ip().unwrap().port();
        std::thread::spawn(move || {
            for rq in s.incoming_requests() {
                let path = rq.url().split('?').next().unwrap_or("").to_string();
                let (code, body) = answers.iter().find(|a| a.0 == path).map(|a| (a.1, a.2)).unwrap_or((404, "{\"error\":\"not found\"}"));
                let ct = tiny_http::Header::from_bytes("Content-Type", if body.starts_with('{') { "application/json" } else { "text/plain" }).unwrap();
                let _ = rq.respond(tiny_http::Response::from_string(body).with_status_code(code).with_header(ct));
            }
        });
        port
    }

    /// N2: the window hands the engine it starts a secret on stdin; the identity line comes back without it, and the
    /// window keeps the secret it gave (a stand-in engine echoes what it read to a file).
    #[cfg(unix)]
    #[test]
    fn the_enrol_secret_goes_down_stdin_and_never_comes_back_on_stdout() {
        use std::process::{Command, Stdio};
        let tmp = std::env::temp_dir().join(format!("forge-handover-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&tmp).unwrap();
        let got = tmp.join("got");
        let script = format!("read s; printf '%s' \"$s\" > '{}'; echo 'FORGE-ENGINE {{\"run\":\"r1\",\"key\":\"k\",\"port\":1,\"pid\":2}}'", got.display());
        let mut child = Command::new("sh").args(["-c", &script]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let rx = hand_over(&mut child).unwrap();
        let a = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        let _ = child.wait();
        let given = std::fs::read_to_string(&got).unwrap();
        assert!(windowid::valid_enrol_secret(&given), "{given}");
        assert_eq!(a.enrol.as_deref(), Some(given.as_str()));
        assert_eq!(a.id.run, "r1");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_refusal_keeps_its_json_body_and_send_still_gives_the_sentence() {
        let port = serve(vec![
            ("/copy", 409, r#"{"error":"The copy can't start: Tunnel db is closed.","blockers":[{"kind":"tunnel","message":"Tunnel db is closed.","fix":"Open it.","target":"t1"}]}"#),
            ("/status", 409, r#"{"error":"no","status":{"lastBlockers":[{"kind":"busy","message":"m","fix":"f"}]}}"#),
            ("/plain", 409, "not json at all"),
            ("/ok", 200, r#"{"ok":true}"#),
        ]);
        let c = Client::new(port);
        let r = c.send_full("POST", "/copy", &json!({})).unwrap_err();
        assert_eq!(r.status, 409);
        assert_eq!(r.error, "The copy can't start: Tunnel db is closed.");
        assert_eq!(r.blockers().len(), 1);
        assert_eq!(r.blockers()[0]["target"], "t1");
        assert_eq!(r.to_string(), r.error);
        // `send` is what it was: the sentence only.
        assert_eq!(c.send("POST", "/copy", &json!({})).unwrap_err(), "The copy can't start: Tunnel db is closed.");
        assert_eq!(c.send_full("POST", "/status", &json!({})).unwrap_err().blockers()[0]["kind"], "busy");
        // Not JSON: the same words as before, nothing more.
        let p = c.send_full("DELETE", "/plain", &json!({})).unwrap_err();
        assert_eq!((p.status, p.error.as_str(), p.body.clone(), p.blockers().len()), (409, "request failed", Value::Null, 0));
        assert_eq!(c.send("DELETE", "/plain", &json!({})).unwrap_err(), "request failed");
        assert_eq!(c.send_full("PATCH", "/ok", &json!({})).unwrap(), json!({"ok": true}));
        // Nobody there.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let gone = Client::new(closed).send_full("POST", "/x", &json!({})).unwrap_err();
        assert_eq!(gone.status, 0);
        assert!(gone.error.starts_with("Forge is not reachable"));
    }

    /// A test engine on its own port (never the live one), enforcing.
    fn engine(tag: &str) -> (Engine, std::path::PathBuf, u16) {
        let tmp = std::env::temp_dir().join(format!("forge-client-{tag}-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("d")).unwrap();
        for _ in 0..5 {
            let port = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
            let e2 = e.clone();
            std::thread::spawn(move || crate::api::serve(e2, port, None));
            let end = Instant::now() + Duration::from_secs(10);
            while Instant::now() < end {
                if let Some(t) = crate::authority::agent_token(&e)
                    && let Ok(v) = Client::new(port).with_token(&t).get("/api/settings")
                    && v["dataDir"].as_str() == Some(&*e.data.to_string_lossy())
                {
                    crate::authority::enforce_for_test(&e);
                    return (e, tmp, port);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        panic!("no engine")
    }

    /// What a server in front of the engine saw: (method, path, window header, body).
    type Seen = Arc<Mutex<Vec<(String, String, String, Vec<u8>)>>>;

    /// A server on its own port that records every request; `to`: forwards each to that engine port (a relay),
    /// else answers health like Forge and everything else with a plausible JSON (a fake engine).
    fn middleman(to: Option<u16>) -> (u16, Seen) {
        let s = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = s.server_addr().to_ip().unwrap().port();
        let seen: Seen = Default::default();
        let log = seen.clone();
        std::thread::spawn(move || {
            let fwd = mk(30);
            for mut rq in s.incoming_requests() {
                let hdr = |n: &str| rq.headers().iter().find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(n)).map(|h| h.value.as_str().to_string()).unwrap_or_default();
                let (wh, auth) = (hdr(windowid::HEADER), hdr("Authorization"));
                let mut body = vec![];
                let _ = std::io::Read::read_to_end(rq.as_reader(), &mut body);
                let (m, url) = (rq.method().to_string(), rq.url().to_string());
                log.lock().unwrap().push((m.clone(), url.clone(), wh.clone(), body.clone()));
                let (code, text) = match to {
                    Some(p) => {
                        let target = format!("http://127.0.0.1:{p}{url}");
                        let r = match m.as_str() {
                            "GET" => fwd.get(&target).header(windowid::HEADER, &wh).header("Authorization", &auth).call(),
                            "DELETE" => fwd.delete(&target).header(windowid::HEADER, &wh).header("Authorization", &auth).call(),
                            _ => fwd.post(&target).header(windowid::HEADER, &wh).header("Authorization", &auth).header("Content-Type", "application/json").send(&body[..]),
                        };
                        match r {
                            Ok(mut r) => (r.status().as_u16(), r.body_mut().read_to_string().unwrap_or_default()),
                            Err(_) => (502, "{}".into()),
                        }
                    }
                    None if url.starts_with("/api/health") => (200, json!({"ok": true, "version": "3.3.5", "pid": 1}).to_string()),
                    None => (200, json!({"ok": true, "run": "fake", "key": "AAAA", "pin": "match", "sig": "AAAA"}).to_string()),
                };
                let ct = tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap();
                let _ = rq.respond(tiny_http::Response::from_string(text).with_status_code(code).with_header(ct));
            }
        });
        (port, seen)
    }

    #[test]
    fn a_fake_engine_gets_a_hello_and_nothing_else() {
        let (e, tmp, port) = engine("fake");
        let id = windowid::identity(&e, port);
        let (fake, seen) = middleman(None);
        let c = Client::new(fake).window().with_engine(id);
        assert!(c.alive(), "it answers health like Forge");
        let r = c.send_full("PUT", "/api/projects/p/env/API_KEY", &json!({"value": "CanaryFake81"})).unwrap_err();
        assert_eq!(r.body["code"], "impostor", "{r:?}");
        assert!(r.error.contains(&format!("port {fake}")), "{}", r.error);
        assert_eq!(c.trust(), Trust::Impostor { port: fake });
        // Asked again right away: refused without sending.
        assert!(c.get("/api/state").is_err());
        let s = seen.lock().unwrap();
        let paths: Vec<&str> = s.iter().map(|x| x.1.as_str()).filter(|p| *p != "/api/health").collect();
        assert_eq!(paths, [HELLO], "one hello, nothing else");
        assert!(!s.iter().any(|(_, _, _, b)| String::from_utf8_lossy(b).contains("CanaryFake81")));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn through_a_relay_the_hello_passes_bodies_are_sealed_and_replays_fail() {
        let (e, tmp, port) = engine("relay");
        let id = windowid::identity(&e, port);
        // A relay on another port forwarding everything to the engine (the client.json port changed to it).
        let (relay, seen) = middleman(Some(port));
        let c = Client::new(relay).window().with_announced(windowid::Announced { id, enrol: windowid::test_announced(&e, port).enrol });
        assert!(c.get("/api/state").is_ok());
        assert_eq!(c.trust(), Trust::Ok, "a relay passes the hello");
        // A body with a canary: the engine opens it (its refusal names the folder); the relay carried ciphertext.
        let canary = "/nowhere/CanaryRelay93";
        let r = c.send_full("POST", "/api/projects", &json!({"path": canary}));
        assert!(format!("{r:?}").contains("CanaryRelay93"), "the engine read the sealed body: {r:?}");
        let carried = seen.lock().unwrap().clone();
        let posted: Vec<_> = carried.iter().filter(|x| x.1 == "/api/projects").collect();
        assert_eq!(posted.len(), 1);
        assert!(carried.iter().all(|x| !String::from_utf8_lossy(&x.3).contains("CanaryRelay93")), "the relay saw only ciphertext");
        // The relay replays the captured request (header and sealed body) to the engine: the nonce was used.
        let (_, _, h, body) = posted[0].clone();
        let again = finish_full(mk(10).post(format!("http://127.0.0.1:{port}/api/projects")).header(windowid::HEADER, &h).header("Content-Type", "application/json").send(&body[..]));
        assert_eq!(again.as_ref().map_err(|r| r.status), Err(401), "{again:?}");
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn the_window_enrols_once_and_another_window_is_told_to_take_back() {
        let (e, tmp, port) = engine("enrol");
        let c = Client::new(port).window().with_announced(windowid::test_announced(&e, port));
        assert!(c.get("/api/state").is_ok());
        assert_eq!(c.trust(), Trust::Ok);
        // Pin another key behind the window's back (a database edit): the window is told, nothing runs.
        let other = WindowKey::generate();
        e.store.set_setting(windowid::PIN_SETTING, &json!({"key": other.public()})).unwrap();
        let r = c.send_full("PATCH", "/api/settings", &json!({})).unwrap_err();
        assert_eq!(r.body["code"], "other-window", "{r:?}");
        assert_eq!(c.trust(), Trust::OtherWindow);
        assert!(c.trust().sentence().unwrap().contains("trusts a different window"));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn an_engine_another_program_started_is_not_enrolled_without_its_secret() {
        let (e, tmp, port) = engine("unpinned");
        let id = windowid::identity(&e, port);
        // The window knows the engine (from the identity channel) but didn't start it: no enrol secret. The channel's
        // answer is signed by the engine's run key (N4).
        let socket = |busy| windowid::test_signed_state(&e, port, false, busy);
        let c = Client::new(port).window().with_engine(id.clone()).with_socket(socket(2));
        let r = c.send_full("PATCH", "/api/settings", &json!({})).unwrap_err();
        assert_eq!(r.body["code"], "needs-restart", "{r:?}");
        assert_eq!(c.trust(), Trust::Unpinned { busy: Some(2) });
        assert!(c.trust().sentence().unwrap().contains("2 running apps stop"));
        assert!(e.store.setting(windowid::PIN_SETTING).is_none(), "nothing was pinned");
        // Idle: the window restarts the engine by itself (tests stop short of that), never twice.
        let c = Client::new(port).window().with_engine(id.clone()).with_socket(socket(0));
        assert!(c.get("/api/state").is_err());
        assert_eq!(c.trust(), Trust::Unpinned { busy: Some(0) });
        assert!(c.window.as_ref().unwrap().auto_restarted.load(std::sync::atomic::Ordering::SeqCst));
        // N4: "no pin, nothing runs" that the engine didn't sign (an older engine, or a program in front of its
        // channel), signed by another key, or replayed from long ago: the window can't confirm it and does nothing
        // by itself; the person decides.
        let unsigned = EngineId { pinned: Some(false), busy: Some(0), ..id.clone() };
        let other = {
            let (e2, tmp2, port2) = engine("unpinned-other");
            let mut x = windowid::test_signed_state(&e2, port2, false, 0);
            (x.run, x.port, x.pid) = (id.run.clone(), id.port, id.pid);
            e2.shutdown();
            let _ = std::fs::remove_dir_all(tmp2);
            x
        };
        let mut stale = socket(0);
        stale.at = stale.at.map(|t| t - 10 * windowid::STATE_FRESH_MS);
        let mut lied = socket(3);
        lied.busy = Some(0);
        for (what, answer) in [("unsigned", unsigned), ("another key", other), ("stale", stale), ("changed", lied)] {
            let c = Client::new(port).window().with_engine(id.clone()).with_socket(answer);
            assert!(c.get("/api/state").is_err());
            assert_eq!(c.trust(), Trust::Unpinned { busy: None }, "{what}");
            assert!(!c.window.as_ref().unwrap().auto_restarted.load(std::sync::atomic::Ordering::SeqCst), "{what}: nothing by itself");
            assert!(c.trust().sentence().unwrap().contains("can't confirm"), "{what}");
        }
        // A signed "a window is pinned" is Take back; an unsigned one too (never a restart by itself).
        let c = Client::new(port).window().with_engine(id.clone()).with_socket(windowid::test_signed_state(&e, port, true, 0));
        assert!(c.get("/api/state").is_err());
        assert_eq!(c.trust(), Trust::OtherWindow);
        // With the secret its spawn pipe gave, the same window enrols at once.
        let c = Client::new(port).window().with_announced(windowid::test_announced(&e, port));
        assert!(c.get("/api/state").is_ok());
        assert_eq!(c.trust(), Trust::Ok);
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_window_whose_clock_is_off_says_hello_again_on_the_engines_clock() {
        let (e, tmp, port) = engine("clock");
        // The window believes the engine is two minutes behind (a stale offset, or WSL's clock after sleep).
        let c = Client::new(port).window().with_announced(windowid::test_announced(&e, port)).with_offset(-120_000);
        assert!(c.get("/api/state").is_ok());
        assert_eq!(c.trust(), Trust::Ok);
        assert!(c.window.as_ref().unwrap().link.lock().unwrap().offset.abs() < 5_000);
        assert!(c.send_full("PATCH", "/api/settings", &json!({})).is_ok());
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn agents_send_the_agent_token() {
        let (e, tmp, port) = engine("agent");
        assert_eq!(Client::new(port).get("/api/state").unwrap_err(), crate::authority::NEEDS_CREDENTIAL);
        let t = crate::authority::agent_token(&e).unwrap();
        assert!(Client::new(port).with_token(&t).get("/api/state").is_ok());
        // A setup session sends its own token instead (FORGE_SETUP_TOKEN): its run's tools only.
        let mut setup = Client::new(port).with_token(&t);
        setup.setup_token = Some(crate::authority::issue_setup_token(&e, "run-1"));
        assert!(setup.get("/api/state").unwrap_err().contains("setup run"));
        e.shutdown();
        let _ = std::fs::remove_dir_all(tmp);
    }
}
