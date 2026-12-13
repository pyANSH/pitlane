//! Shares: a running service on this computer's tailnet address. Internal = `tailscale serve` (your devices);
//! external = `tailscale funnel` (the internet), always with an expiry, closed by the background sweeper when it
//! passes. Each share is a foreground `tailscale serve|funnel` run as a supervised process (pseudo-project
//! `_shares`): it serves while the process runs, so stopping Forge ends every share. Every share is a row in `shares`
//! and an event. Shares go through the share gateway (proxy.rs) so dev servers see `Host: localhost`.
//!
//! A service locked internal only (`service_flags.internal_only`, or the services table's own flag) is never
//! external: its share is refused, and locking moves an open external share back to the tailnet. Agents may only
//! lock; unlocking is a UI route.

use super::tailscale::{self, TsStatus};
use super::{Res, access, bad, dec, last_line, not_found, proxy, shq};
use crate::engine::Engine;
use crate::store::{self, Service};
use crate::supervisor::{Spec, State};
use rusqlite::params;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use tiny_http::Method;


pub const PROJ: &str = "_shares";

#[derive(Serialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Share {
    pub id: String,
    pub service_id: String,
    pub kind: String,
    pub url: String,
    pub recipient: Option<String>,
    pub created_at: i64,
    pub expires_at: Option<i64>,
}

/// Public links and named-person shares both go through Funnel: everything but `internal` is on the internet.
pub fn on_internet(kind: &str) -> bool {
    kind != "internal"
}

pub fn internal_only_message(name: &str) -> String {
    format!("{name} is internal only: it never goes on the internet.")
}

/// The tailnet port of a share's URL (`https://h.ts.net:8444/` -> 8444).
pub fn port_of_url(url: &str) -> u16 {
    let https = url.starts_with("https://");
    let rest = url.split_once("://").map(|x| x.1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or("");
    host.rsplit_once(':').and_then(|(_, p)| p.parse().ok()).unwrap_or(if https { 443 } else { 80 })
}

pub fn open_shares(e: &Engine) -> Vec<Share> {
    e.store
        .with(|c| {
            c.prepare("SELECT id, service_id, kind, url, recipient, created_at, expires_at FROM shares WHERE closed_at IS NULL ORDER BY created_at DESC")?
                .query_map([], |r| Ok(Share { id: r.get(0)?, service_id: r.get(1)?, kind: r.get(2)?, url: r.get(3)?, recipient: r.get(4)?, created_at: r.get(5)?, expires_at: r.get(6)? }))?
                .collect()
        })
        .unwrap_or_default()
}

pub fn any_open(e: &Engine) -> bool {
    e.store.with(|c| c.query_row("SELECT count(*) FROM shares WHERE closed_at IS NULL", [], |r| r.get::<_, i64>(0))).unwrap_or(0) > 0
}

fn proc_name(service_id: &str) -> String {
    format!("share-{}", store::slug(service_id))
}

fn flag(e: &Engine, service_id: &str) -> bool {
    e.store.with(|c| c.query_row("SELECT internal_only FROM service_flags WHERE service_id=?", [service_id], |r| r.get::<_, i64>(0))).unwrap_or(0) != 0
}

pub fn internal_only(e: &Engine, s: &Service) -> bool {
    s.internal_only || flag(e, &s.id)
}

fn alive(e: &Engine, service_id: &str) -> bool {
    e.sup.status(PROJ, &proc_name(service_id)).is_some_and(|s| matches!(s.state, State::Running | State::Starting))
}

fn event(e: &Engine, s: Option<&Service>, kind: &str, summary: &str) {
    e.store.add_event(kind, s.map(|s| s.project_id.as_str()), s.map(|s| format!("service:{}", s.id)).as_deref(), summary);
    e.bump();
}

/// Environment of a share process: it ends with the engine (Linux: the parent-death signal).
pub(super) fn die_with_engine() -> BTreeMap<String, String> {
    BTreeMap::from([(crate::platform::DIE_WITH_PARENT.to_string(), "1".to_string())])
}

fn proc_key(name: &str) -> String {
    format!("shareProc.{name}")
}

/// The share process's pid, kept (with the group it leads) so a leftover from a killed engine is found and ended at
/// the next start.
pub(super) fn remember_process(e: &Engine, name: &str) {
    if let Some(pid) = e.sup.status(PROJ, name).and_then(|s| s.pid) {
        let _ = e.store.set_setting(&proc_key(name), &json!({"pid": pid, "name": proc_cmd_name(pid)}));
    }
}

/// The program name of `pid` (Linux `/proc`): what a stored pid must still be before it is ended.
fn proc_cmd_name(pid: u32) -> Option<String> {
    let c = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let first = c.split(|b| *b == 0).next()?;
    Some(String::from_utf8_lossy(first).rsplit('/').next().unwrap_or("").to_string())
}

/// Ends the share processes a killed engine left behind: each stored pid that is still the same program and leads
/// its own group gets the whole group ended. Linux and macOS; on Windows the job object ends them with the engine.
fn kill_leftovers(e: &Engine) {
    #[cfg(unix)]
    for sh in open_shares(e) {
        let key = proc_key(&proc_name(&sh.service_id));
        let Some(v) = e.store.setting(&key) else { continue };
        let _ = e.store.delete_setting(&key);
        let Some(pid) = v["pid"].as_u64().map(|p| p as i32).filter(|p| *p > 1) else { continue };
        if alive(e, &sh.service_id) {
            continue;
        }
        let same = match (v["name"].as_str(), proc_cmd_name(pid as u32)) {
            (Some(was), Some(now)) => was == now,
            _ => false,
        };
        // SAFETY: signals a process group Forge itself started (a session leader with the name it had then).
        if same && unsafe { libc::getpgid(pid) } == pid {
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = e;
}

/// Ends a share: its process stopped (the serve with it), closed in the table, recorded.
fn close(e: &Engine, sh: &Share, why: &str) {
    access::close(&sh.id);
    e.sup.stop(PROJ, &proc_name(&sh.service_id));
    let _ = e.store.delete_setting(&proc_key(&proc_name(&sh.service_id)));
    if let Some(port) = e.store.service(&sh.service_id).and_then(|s| s.port)
        && !open_shares(e).iter().any(|o| o.id != sh.id && e.store.service(&o.service_id).and_then(|s| s.port) == Some(port))
    {
        proxy::deny(port);
    }
    let _ = e.store.with(|c| c.execute("UPDATE shares SET closed_at=? WHERE id=? AND closed_at IS NULL", params![store::now(), sh.id]));
    let s = e.store.service(&sh.service_id);
    event(e, s.as_ref(), "share.closed", &format!("{}: {} share closed ({why})", s.as_ref().map(|s| s.name.as_str()).unwrap_or("a service"), sh.kind));
}

fn ready_tailnet() -> Result<(TsStatus, String), String> {
    let st = tailscale::status()?;
    match (&st.host, st.running()) {
        (Some(h), true) => {
            let h = h.clone();
            Ok((st, h))
        }
        _ => Err("This computer is not on your tailnet: log in to Tailscale first (Network page)".into()),
    }
}

/// Starts `tailscale serve|funnel` for the service and waits until the tailnet serves it. `gate`: a named-person share,
/// served through its gate on the gateway.
fn serve(e: &Engine, s: &Service, port: u16, external: bool, prefer: Option<u16>, gate: Option<&str>) -> Result<String, String> {
    let (st, host) = ready_tailnet()?;
    if external && !st.funnel_available() {
        return Err(st.funnel_reason().into());
    }
    let cli = tailscale::cli().ok_or(tailscale::MISSING)?;
    if !proxy::ensure() && gate.is_some() {
        return Err("Another program holds Forge's share port (18044), so this share can't be protected. Close it and try again.".into());
    }
    let used: Vec<u16> = tailscale::serve_status()?.into_iter().map(|x| x.port).collect();
    let funnel_ports = if st.funnel.ports.is_empty() { tailscale::FUNNEL_PORTS.to_vec() } else { st.funnel.ports.clone() };
    let node_port = prefer
        .filter(|p| !used.contains(p) && (!external || funnel_ports.contains(p)))
        .or_else(|| tailscale::pick_port(external, st.https, &used, &funnel_ports))
        .ok_or(if external {
            format!("All of Funnel's ports ({funnel_ports:?}) are in use: close an external share first.")
        } else {
            "no free port on this machine's tailnet address".into()
        })?;
    let mut cmd = shq(&cli.to_string_lossy());
    let target = gate.map_or_else(|| proxy::backend(port), proxy::gated_backend);
    for a in tailscale::serve_args(external, node_port, st.https, &target) {
        cmd.push(' ');
        cmd.push_str(&shq(&a));
    }
    let name = proc_name(&s.id);
    e.sup.stop(PROJ, &name);
    e.sup.start(Spec { project: PROJ.into(), service: name.clone(), cmd, cwd: e.data.clone(), env: die_with_engine(), port: None, restart_on_crash: false })?;
    remember_process(e, &name);
    let end = Instant::now() + Duration::from_secs(12);
    loop {
        std::thread::sleep(Duration::from_millis(400));
        let served = tailscale::serve_status().unwrap_or_default();
        let same = |p: &str| if gate.is_some() { p.trim_end_matches('/') == target } else { tailscale::target_port(p) == Some(port) };
        if served.iter().any(|x| x.port == node_port && x.proxy.as_deref().is_some_and(same) && (!external || x.funnel)) {
            break;
        }
        if !alive(e, &s.id) || Instant::now() > end {
            e.sup.stop(PROJ, &name);
            let log: Vec<String> = e.logs.tail(PROJ, Some(&name), 30).into_iter().map(|l| l.text).filter(|t| !t.starts_with("[forge]")).collect();
            let why = last_line(&log.join("\n"));
            return Err(format!("Tailscale did not serve it{}", if why.is_empty() { String::new() } else { format!(": {why}") }));
        }
    }
    tailscale::forget_status();
    proxy::allow(port);
    Ok(tailscale::share_url(&host, node_port, st.https))
}

/// Whether `port` may be shared for `s`: never one of Forge's own, and (for the internet) never one that another,
/// locked service also uses (a share is by port: it would put the locked one on the internet too).
fn can_share_port(e: &Engine, s: &Service, port: u16, on_the_internet: bool) -> Result<(), String> {
    let api = e.api_port.load(std::sync::atomic::Ordering::Relaxed);
    if (7420..=7423).contains(&port) || port == api || port == super::proxy::PORT || port == 0 {
        return Err(format!("{} uses port {port}, one of Forge's own: it can't be shared.", s.name));
    }
    if !on_the_internet {
        return Ok(());
    }
    if let Some(o) = e.store.services(None).into_iter().find(|o| o.id != s.id && o.port == Some(port) && internal_only(e, o)) {
        return Err(format!("{} uses the same port as {}, which is internal only: it never goes on the internet, and sharing this port would put it there.", s.name, o.name));
    }
    Ok(())
}

/// Shares a service (by id). One open share per service: switching internal / external replaces it.
pub fn share_service(e: &Engine, s: &Service, kind: &str, hours: f64) -> Result<Value, String> {
    let external = match kind {
        "internal" => false,
        "external" => true,
        _ => return Err("kind: internal or external".into()),
    };
    let port = s.port.ok_or_else(|| format!("{} has no port to share", s.name))?;
    if external && internal_only(e, s) {
        return Err(internal_only_message(&s.name));
    }
    can_share_port(e, s, port, external)?;
    let expires = external.then(|| store::now() + (hours * 3_600_000.0) as i64);
    let before = open_shares(e).into_iter().find(|x| x.service_id == s.id);
    if let Some(b) = &before
        && b.kind == kind
        && alive(e, &s.id)
    {
        // Already shared that way: same address, a fresh expiry.
        let _ = e.store.with(|c| c.execute("UPDATE shares SET expires_at=? WHERE id=?", params![expires, b.id]));
        e.bump();
        return Ok(json!({"id": b.id, "url": b.url, "kind": kind, "expiresAt": expires, "running": e.service_view(s.clone()).state == State::Running}));
    }
    if let Some(b) = &before {
        close(e, b, "switched");
    }
    let url = serve(e, s, port, external, None, None)?;
    let id = format!("sh-{}", super::short_id());
    e.store
        .with(|c| c.execute("INSERT INTO shares(id, service_id, kind, url, created_at, expires_at) VALUES(?,?,?,?,?,?)", params![id, s.id, kind, url, store::now(), expires]))
        .inspect_err(|_| e.sup.stop(PROJ, &proc_name(&s.id)))?;
    let p = e.store.project(&s.project_id).map(|p| p.name).unwrap_or_default();
    let how = if external { format!("on the internet for {hours} h") } else { "on your tailnet".into() };
    event(e, Some(s), "share.opened", &format!("{p} / {} shared {how}: {url}", s.name));
    let running = e.service_view(s.clone()).state == State::Running;
    Ok(json!({"id": id, "url": url, "kind": kind, "expiresAt": expires, "running": running, "note": if running { Value::Null } else { json!(format!("{} isn't running: the address answers once it is", s.name)) }}))
}

fn person_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 60 || n.chars().any(char::is_control) {
        return Err("recipient: a name, up to 60 characters".into());
    }
    Ok(n.to_string())
}

fn set_recipients(e: &Engine, share: &str) {
    let names: Vec<String> = access::people(share).iter().filter(|p| p["state"] != "revoked").filter_map(|p| p["name"].as_str().map(String::from)).collect();
    let _ = e.store.with(|c| c.execute("UPDATE shares SET recipient=? WHERE id=?", params![names.join(", "), share]));
    e.bump();
}

/// What an invite's owner gets: the link, and where the code is. The code itself only ever goes to the window.
fn invite_view(sh: &str, url: &str, inv: &access::Invite, recipient: &str, expires: i64, running: bool, s: &Service) -> Value {
    json!({
        "id": sh, "url": url, "kind": "person", "recipient": recipient, "personId": inv.person_id,
        "inviteUrl": format!("{url}__forge/i/{}", inv.token), "expiresAt": expires, "running": running,
        "code": "The access code is shown once in the Forge window, on this app's Sharing tab. Send it separately from the link.",
        "note": if running { Value::Null } else { json!(format!("{} isn't running: the address answers once it is", s.name)) },
    })
}

/// Adds a person to an open named-person share.
fn add_person(e: &Engine, s: &Service, sh: &Share, recipient: &str, expires: i64) -> Result<Value, String> {
    let inv = access::add(&sh.id, recipient)?;
    set_recipients(e, &sh.id);
    event(e, Some(s), "share.person_added", &format!("{}: invited {recipient}", s.name));
    Ok(invite_view(&sh.id, &sh.url, &inv, recipient, expires, e.service_view(s.clone()).state == State::Running, s))
}

/// Shares a service with one named person, over Funnel behind the gate. Already shared that way: adds the person.
pub fn share_person(e: &Engine, s: &Service, recipient: &str, hours: f64) -> Result<Value, String> {
    let recipient = person_name(recipient)?;
    let port = s.port.ok_or_else(|| format!("{} has no port to share", s.name))?;
    if internal_only(e, s) {
        return Err(internal_only_message(&s.name));
    }
    can_share_port(e, s, port, true)?;
    let expires = store::now() + (hours * 3_600_000.0) as i64;
    let before = open_shares(e).into_iter().find(|x| x.service_id == s.id);
    if let Some(b) = &before
        && b.kind == "person"
        && alive(e, &s.id)
        && access::exists(&b.id)
    {
        let later = b.expires_at.unwrap_or(0).max(expires);
        access::set_expiry(&b.id, later);
        let _ = e.store.with(|c| c.execute("UPDATE shares SET expires_at=? WHERE id=?", params![later, b.id]));
        return add_person(e, s, b, &recipient, later);
    }
    if let Some(b) = &before {
        close(e, b, "switched");
    }
    let id = format!("sh-{}", super::short_id());
    // The gate exists before Funnel does, so there is never a moment the app is reachable without it.
    access::open(&id, port, expires);
    let url = serve(e, s, port, true, None, Some(&id)).inspect_err(|_| access::close(&id))?;
    let inserted = e.store.with(|c| c.execute("INSERT INTO shares(id, service_id, kind, url, recipient, created_at, expires_at) VALUES(?,?,'person',?,?,?,?)", params![id, s.id, url, recipient, store::now(), expires]));
    if let Err(x) = inserted {
        access::close(&id);
        e.sup.stop(PROJ, &proc_name(&s.id));
        return Err(x);
    }
    let p = e.store.project(&s.project_id).map(|p| p.name).unwrap_or_default();
    event(e, Some(s), "share.opened", &format!("{p} / {} shared with {recipient} for {hours} h: {url}", s.name));
    let sh = Share { id, service_id: s.id.clone(), kind: "person".into(), url, recipient: Some(recipient.clone()), created_at: store::now(), expires_at: Some(expires) };
    add_person(e, s, &sh, &recipient, expires)
}

/// `share_person` by project and service name (the MCP `share` tool).
pub fn share_with(e: &Engine, project: &str, service: &str, recipient: &str, hours: f64) -> Result<Value, String> {
    let p = e.project(project)?;
    let s = e.store.services(Some(&p.id)).into_iter().find(|s| s.name == service || s.id == service).ok_or_else(|| format!("{} has no service `{service}`", p.name))?;
    share_person(e, &s, recipient, hours)
}

/// Closes an open share by id (the MCP `close_share` tool).
pub fn close_share(e: &Engine, id: &str) -> Result<Value, String> {
    let sh = open_shares(e).into_iter().find(|x| x.id == id).ok_or("no open share with that id")?;
    close(e, &sh, "closed by an agent");
    Ok(json!({"closed": sh.id}))
}

/// The MCP `share` tool and the UI: a service by project and name.
pub fn share(e: &Engine, project: &str, service: &str, kind: &str, hours: f64) -> Result<Value, String> {
    let p = e.project(project)?;
    let s = e.store.services(Some(&p.id)).into_iter().find(|s| s.name == service || s.id == service).ok_or_else(|| format!("{} has no service `{service}`", p.name))?;
    share_service(e, &s, kind, hours)
}

/// Shares one service: project, service, kind, hours.
pub type Sharer<'a> = dyn Fn(&str, &str, &str, f64) -> Result<Value, String> + Sync + 'a;

/// Shares several services at once. One entry per item, in order: `{projectId, service, ok, result | error}`; one failing
/// never stops the rest. One by one: they share Tailscale's port list.
pub fn share_batch(items: &[(String, String)], kind: &str, hours: f64, one: &Sharer) -> Vec<Value> {
    let view = |(p, s): &(String, String), r: Result<Value, String>| match r {
        Ok(v) => json!({"projectId": p, "service": s, "ok": true, "result": v}),
        Err(x) => json!({"projectId": p, "service": s, "ok": false, "error": x}),
    };
    items.iter().map(|i| view(i, one(&i.0, &i.1, kind, hours))).collect()
}

/// Locks a service to the tailnet, or (UI only) unlocks it. Locking moves its open external share to internal, or
/// closes it when that fails: it never stays on the internet.
pub fn set_internal_only(e: &Engine, s: &Service, on: bool) -> Result<Value, String> {
    e.store.with(|c| {
        c.execute(
            "INSERT INTO service_flags(service_id, internal_only, updated_at) VALUES(?,?,?) ON CONFLICT(service_id) DO UPDATE SET internal_only=excluded.internal_only, updated_at=excluded.updated_at",
            params![s.id, on as i64, store::now()],
        )
    })?;
    if !on && s.internal_only {
        e.update_service(&s.project_id, &s.name, &json!({"internalOnly": false}))?;
    }
    let moved = if on { pull_off_internet(e, s) } else { false };
    event(e, Some(s), "service.updated", &format!("{}: internal only {}{}", s.name, if on { "on" } else { "off" }, if moved { " (its internet share came off the internet)" } else { "" }));
    Ok(json!({"service": s.name, "internalOnly": on, "movedShare": moved}))
}

/// An open external share of a locked service goes back to the tailnet (or closes). True when there was one.
fn pull_off_internet(e: &Engine, s: &Service) -> bool {
    let Some(sh) = open_shares(e).into_iter().find(|x| x.service_id == s.id && on_internet(&x.kind)) else { return false };
    close(e, &sh, "internal only");
    if let Err(x) = share_service(e, s, "internal", 0.0) {
        e.logs.push(PROJ, &proc_name(&s.id), &format!("[forge] could not move the share to the tailnet: {x}"), true);
    }
    true
}

/// Expired external shares close; locked services come off the internet; rows whose process ended are closed.
pub fn sweep(e: &Engine) {
    let now = store::now();
    for sh in open_shares(e) {
        if sh.expires_at.is_some_and(|x| x <= now) {
            close(e, &sh, "expired");
            continue;
        }
        let Some(s) = e.store.service(&sh.service_id) else { continue };
        if on_internet(&sh.kind) && internal_only(e, &s) {
            pull_off_internet(e, &s);
            continue;
        }
        if !alive(e, &sh.service_id) {
            close(e, &sh, "Tailscale stopped serving it");
        }
    }
}

/// A fresh Forge holds no share processes: internal shares are served again (same address when the port is free),
/// external ones are closed (they don't outlive the Forge that opened them).
pub fn on_daemon_start(e: &Engine) {
    // A killed engine may have left share processes (public links) running: end them first.
    kill_leftovers(e);
    for sh in open_shares(e) {
        if alive(e, &sh.service_id) {
            continue;
        }
        let s = e.store.service(&sh.service_id);
        let again = match (&s, sh.kind.as_str()) {
            (Some(s), "internal") => s.port.and_then(|p| serve(e, s, p, false, Some(port_of_url(&sh.url)), None).ok()),
            _ => None,
        };
        match again {
            Some(url) => {
                let _ = e.store.with(|c| c.execute("UPDATE shares SET url=? WHERE id=?", params![url, sh.id]));
                e.bump();
            }
            None => close(e, &sh, "Forge restarted"),
        }
    }
}

fn close_all(e: &Engine, all: bool, project: Option<&str>) -> Res {
    let ids: Option<Vec<String>> = project.map(|p| e.store.services(Some(p)).into_iter().map(|s| s.id).collect());
    let open: Vec<Share> = open_shares(e).into_iter().filter(|x| (all || on_internet(&x.kind)) && ids.as_ref().is_none_or(|i| i.contains(&x.service_id))).collect();
    for sh in &open {
        close(e, sh, "Close all");
    }
    Ok(json!({"closed": open.len()}))
}

pub fn list(e: &Engine) -> Vec<Value> {
    let services = e.store.services(None);
    let projects = e.store.projects();
    open_shares(e)
        .into_iter()
        .map(|sh| {
            let s = services.iter().find(|x| x.id == sh.service_id);
            let p = s.and_then(|s| projects.iter().find(|p| p.id == s.project_id));
            let mut v = json!(sh);
            v["serviceName"] = json!(s.map(|s| &s.name));
            v["projectId"] = json!(p.map(|p| &p.id));
            v["projectName"] = json!(p.map(|p| &p.name));
            v["serving"] = json!(alive(e, &sh.service_id));
            v["people"] = json!(access::people(&sh.id));
            v
        })
        .collect()
}

fn tailnet_json() -> Value {
    match tailscale::status() {
        Ok(st) => json!({"running": st.running(), "host": st.host, "https": st.https, "funnel": st.funnel_available(), "funnelReason": if st.funnel_available() { Value::Null } else { json!(st.funnel_reason()) }, "state": st.backend_state}),
        Err(x) => json!({"running": false, "error": x}),
    }
}

/// Words for an agent or the Network page when this computer can't share yet.
fn setup_note(running: bool) -> Value {
    if running {
        return Value::Null;
    }
    json!("Sharing needs Tailscale on this computer, signed in. The Network page shows how.")
}

/// Who and what sharing can reach: this machine and what it can do, the tailnet's devices,
/// and what is open now. Names and addresses only, never a pairing secret.
pub fn targets(e: &Engine) -> Value {
    let tn = tailnet_json();
    let running = tn["running"] == true;
    let funnel = running && tn["funnel"] == true;
    let peers = tailscale::status_anywhere().map(|s| s.peers).unwrap_or_default();
    let tailnet: Vec<Value> = peers
        .iter()
        .filter(|p| p.tags.is_empty() && p.host_name != "funnel-ingress-node")
        .map(|p| json!({"id": p.id, "name": p.host_name, "os": p.os, "online": p.online}))
        .collect();
    json!({
        "machine": {
            "name": crate::engine::my_name(e), "os": crate::platform::OS, "tailnetHost": tn["host"],
            "canShareInternal": running, "canSharePublic": funnel, "canSharePerson": funnel,
            "funnelReason": tn["funnelReason"], "setup": setup_note(running),
        },
        "tailnetDevices": tailnet,
        "openShares": list(e),
        "note": "An internal link works for every device on the tailnet. A named-person share is the way to limit who can open an app.",
    })
}

/// The project tab: each service with its share and lock, and the tailnet's state.
fn project_view(e: &Engine, project: &str) -> Res {
    let p = e.project(project).map_err(|_| not_found("such project"))?;
    let open = open_shares(e);
    let services: Vec<Value> = e
        .store
        .services(Some(&p.id))
        .into_iter()
        .map(|s| {
            let v = e.service_view(s.clone());
            json!({
                "id": s.id, "name": s.name, "port": s.port, "state": v.state,
                "internalOnly": internal_only(e, &s),
                "share": open.iter().find(|x| x.service_id == s.id).map(|x| {
                    let mut v = json!(x);
                    v["people"] = json!(access::people(&x.id));
                    v
                }),
            })
        })
        .collect();
    Ok(json!({"project": p.id, "tailnet": tailnet_json(), "services": services}))
}

pub fn route(e: &Engine, m: &Method, seg: &[&str], _q: &BTreeMap<String, String>, b: &Value) -> Option<Res> {
    use Method::*;
    let svc = |id: &str| e.store.service(&dec(id)).ok_or_else(|| not_found("such service"));
    let r = match (m, seg) {
        (Get, ["api", "share-targets"]) => Ok(targets(e)),
        (Get, ["api", "shares"]) => Ok(json!({"shares": list(e), "tailnet": tailnet_json()})),
        (Get, ["api", "projects", id, "sharing"]) => project_view(e, id),
        (Post, ["api", "services", id, "share"]) => (|| {
            let s = svc(id)?;
            let kind = b.get("kind").and_then(|v| v.as_str()).unwrap_or("internal");
            let hours = b.get("hours").and_then(|v| v.as_f64()).unwrap_or(24.0);
            if !(0.25..=720.0).contains(&hours) {
                return Err(bad("hours: 0.25 to 720"));
            }
            if kind == "person" {
                let who = b.get("recipient").and_then(|v| v.as_str()).ok_or_else(|| bad("recipient: who it's for"))?;
                return share_person(e, &s, who, hours).map_err(|x| (409, x));
            }
            share_service(e, &s, kind, hours).map_err(|x| (409, x))
        })(),
        // The user's switch (the UI). Agents lock through update_service's internalOnly.
        (Put, ["api", "services", id, "internal-only"]) => (|| {
            let s = svc(id)?;
            let on = b.get("on").and_then(|v| v.as_bool()).ok_or_else(|| bad("`on`: true or false"))?;
            set_internal_only(e, &s, on).map_err(bad)
        })(),
        (Delete, ["api", "shares", id]) => match open_shares(e).into_iter().find(|x| x.id == dec(id)) {
            Some(sh) => {
                close(e, &sh, "closed by you");
                Ok(json!({"ok": true}))
            }
            None => Err(not_found("open share with that id")),
        },
        // The code and link, once, to the window only (`authority::route_class`).
        (Post, ["api", "shares", id, "people", person, "reveal"]) => match access::reveal(&dec(id), &dec(person)) {
            Some((token, code)) => match open_shares(e).into_iter().find(|x| x.id == dec(id)) {
                Some(sh) => Ok(json!({"inviteUrl": format!("{}__forge/i/{token}", sh.url), "code": code})),
                None => Err(not_found("open share with that id")),
            },
            None => Err((409, "That code was already shown. Revoke this person and invite them again.".to_string())),
        },
        (Delete, ["api", "shares", id, "people", person]) => (|| {
            let (id, person) = (dec(id), dec(person));
            if !access::revoke(&id, &person) {
                return Err(not_found("such person on that share"));
            }
            set_recipients(e, &id);
            let s = open_shares(e).into_iter().find(|x| x.id == id).and_then(|sh| e.store.service(&sh.service_id));
            event(e, s.as_ref(), "share.person_revoked", &format!("{}: someone's invite was revoked", s.as_ref().map(|s| s.name.as_str()).unwrap_or("a service")));
            Ok(json!({"ok": true}))
        })(),
        (Post, ["api", "shares", "batch"]) => (|| {
            let kind = b.get("kind").and_then(|v| v.as_str()).unwrap_or("internal");
            if !matches!(kind, "internal" | "external") {
                return Err(bad("kind: internal or external"));
            }
            let hours = b.get("hours").and_then(|v| v.as_f64()).unwrap_or(1.0);
            if !(0.25..=24.0).contains(&hours) {
                return Err(bad("hours: 0.25 to 24"));
            }
            let items: Vec<(String, String)> = b
                .get("items")
                .and_then(|v| v.as_array())
                .ok_or_else(|| bad("items: [{projectId, service}]"))?
                .iter()
                .filter_map(|i| Some((i.get("projectId")?.as_str()?.to_string(), i.get("service")?.as_str()?.to_string())))
                .collect();
            if items.is_empty() {
                return Err(bad("items: at least one {projectId, service}"));
            }
            Ok(json!({"results": share_batch(&items, kind, hours, &|p, s, k, h| share(e, p, s, k, h))}))
        })(),
        (Post, ["api", "shares", "close-all"]) => close_all(e, b.get("all").and_then(|v| v.as_bool()).unwrap_or(false), b.get("projectId").and_then(|v| v.as_str())),
        _ => return None,
    };
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agents_answer_never_holds_the_code() {
        let tmp = std::env::temp_dir().join(format!("forge-shares-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("demo");
        std::fs::create_dir_all(&proj).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        let s = e.add_service(&p.id, "web", "x", ".", Some(4999)).unwrap();
        access::open("sh-leak", 4999, i64::MAX);
        let inv = access::add("sh-leak", "Sam").unwrap();
        let out = invite_view("sh-leak", "https://h/", &inv, "Sam", 1, false, &s).to_string();
        let (token, code) = access::reveal("sh-leak", &inv.person_id).unwrap();
        assert!(out.contains(&token), "the link is the point: {out}");
        assert!(!out.contains(&code), "{out}");
        access::close("sh-leak");
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn batch_reports_each_item_and_goes_on_after_a_failure() {
        let one = |p: &str, s: &str, k: &str, h: f64| if s == "bad" { Err("nope".to_string()) } else { Ok(json!({"url": format!("https://{p}-{s}.trycloudflare.com"), "kind": k, "hours": h})) };
        let items = vec![("a".to_string(), "web".to_string()), ("a".to_string(), "bad".to_string()), ("b".to_string(), "api".to_string())];
        for kind in ["internal", "external"] {
            let r = share_batch(&items, kind, 2.0, &one);
            assert_eq!(r.len(), 3);
            assert_eq!(r[0]["ok"], true);
            assert_eq!(r[0]["result"]["kind"], kind);
            assert_eq!((r[1]["ok"].clone(), r[1]["error"].clone()), (json!(false), json!("nope")));
            assert_eq!(r[2]["projectId"], "b");
        }
    }

    #[test]
    fn external_links_follow_the_internet_rules() {
        let tmp = std::env::temp_dir().join(format!("forge-shares-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("demo");
        std::fs::create_dir_all(&proj).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        let s = e.add_service(&p.id, "web", "x", ".", Some(4998)).unwrap();
        set_internal_only(&e, &s, true).unwrap();
        assert_eq!(share(&e, &p.id, "web", "external", 1.0).unwrap_err(), internal_only_message("web"));
        // The batch route reports it per item and refuses nonsense up front.
        let r = route(&e, &Method::Post, &["api", "shares", "batch"], &BTreeMap::new(), &json!({"items": [{"projectId": p.id, "service": "web"}, {"projectId": p.id, "service": "ghost"}], "kind": "external"})).unwrap().unwrap();
        assert_eq!(r["results"][0]["ok"], false);
        assert_eq!(r["results"][0]["error"], internal_only_message("web"));
        assert_eq!(r["results"][1]["ok"], false);
        assert!(route(&e, &Method::Post, &["api", "shares", "batch"], &BTreeMap::new(), &json!({"items": [], "kind": "external"})).unwrap().is_err());
        assert!(route(&e, &Method::Post, &["api", "shares", "batch"], &BTreeMap::new(), &json!({"items": [{"projectId": "x", "service": "y"}], "kind": "person"})).unwrap().is_err());
        assert!(open_shares(&e).is_empty());
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn a_second_service_on_a_locked_port_and_forges_own_ports_cannot_be_shared() {
        let tmp = std::env::temp_dir().join(format!("forge-shares-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("demo");
        std::fs::create_dir_all(&proj).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        let locked = e.add_service(&p.id, "admin", "x", ".", Some(4981)).unwrap();
        set_internal_only(&e, &locked, true).unwrap();
        let other = e.add_service(&p.id, "web", "x", ".", Some(4981)).unwrap();
        let err = share_service(&e, &other, "external", 1.0).unwrap_err();
        assert!(err.contains("admin") && err.contains("internal only"), "{err}");
        assert!(share_person(&e, &other, "Sam", 1.0).unwrap_err().contains("internal only"));
        // Forge's own port, even for the tailnet.
        let own = e.add_service(&p.id, "api", "x", ".", Some(7421)).unwrap();
        assert!(share_service(&e, &own, "internal", 0.0).unwrap_err().contains("Forge's own"));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn share_processes_carry_the_parent_death_marker() {
        assert_eq!(die_with_engine().get(crate::platform::DIE_WITH_PARENT).map(String::as_str), Some("1"));
    }

    #[test]
    fn targets_carry_no_pairing_secret() {
        let tmp = std::env::temp_dir().join(format!("forge-shares-{}", crate::vault::random_hex(4)));
        let e = Engine::open(tmp.join("data")).unwrap();
        let v = targets(&e);
        assert!(v["machine"]["canShareInternal"].is_boolean());
        assert!(!v.to_string().contains("\"secret\""));
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn urls_and_locks() {
        assert_eq!(port_of_url("https://laptop.tail1.ts.net:8444/"), 8444);
        assert_eq!(port_of_url("https://laptop.tail1.ts.net/"), 443);
        assert_eq!(port_of_url("http://laptop.tail1.ts.net/"), 80);
        assert_eq!(proc_name("demo:web"), "share-demo-web");

        let tmp = std::env::temp_dir().join(format!("forge-shares-{}", crate::vault::random_hex(4)));
        let proj = tmp.join("demo");
        std::fs::create_dir_all(&proj).unwrap();
        let e = Engine::open(tmp.join("data")).unwrap();
        let p = e.add_project(&proj.to_string_lossy()).unwrap();
        let s = e.add_service(&p.id, "web", "x", ".", Some(4999)).unwrap();
        assert!(!internal_only(&e, &s));
        set_internal_only(&e, &s, true).unwrap();
        assert!(internal_only(&e, &s));
        // Locked: an external share is refused before anything touches Tailscale.
        assert_eq!(share(&e, &p.id, "web", "external", 1.0).unwrap_err(), internal_only_message("web"));
        assert!(share(&e, &p.id, "web", "public", 1.0).is_err());
        assert_eq!(share_with(&e, &p.id, "web", "Sam", 1.0).unwrap_err(), internal_only_message("web"));
        assert!(share_with(&e, &p.id, "web", "  ", 1.0).is_err());
        // The services table's own flag counts too, and unlocking clears both.
        let s = e.update_service(&p.id, "web", &json!({"internalOnly": true})).unwrap();
        set_internal_only(&e, &s, false).unwrap();
        let s = e.store.service(&s.id).unwrap();
        assert!(!internal_only(&e, &s));
        // A row whose process isn't there is closed by the sweeper; an expired one too.
        e.store.with(|c| c.execute("INSERT INTO shares(id, service_id, kind, url, created_at, expires_at) VALUES('a', ?, 'external', 'https://h/', 0, 1)", [&s.id])).unwrap();
        e.store.with(|c| c.execute("INSERT INTO shares(id, service_id, kind, url, created_at) VALUES('b', ?, 'internal', 'https://h:8444/', 0)", [&s.id])).unwrap();
        assert_eq!(list(&e).len(), 2);
        sweep(&e);
        assert!(open_shares(&e).is_empty());
        assert!(!any_open(&e));
        let _ = std::fs::remove_dir_all(tmp);
    }
}
