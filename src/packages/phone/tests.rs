use super::server::{Reply, Req, handle};
use super::*;
use std::path::PathBuf;
use std::time::Duration;

fn engine(tag: &str) -> (Engine, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("forge-phone-{tag}-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    crate::packages::install(&e, "phone", None).unwrap();
    (e, tmp)
}

fn done(e: Engine, tmp: PathBuf) {
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn pairing_is_one_time_and_revoke_cuts_the_phone_off() {
    let (e, tmp) = engine("pair");
    let (token, exp) = devices::pair_start(&e).unwrap();
    assert!(exp > crate::store::now());
    let (d, key) = devices::pair_finish(&e, &token, "Pixel\u{7}").unwrap();
    assert_eq!(d.name, "Pixel");
    assert!(devices::pair_finish(&e, &token, "again").is_err(), "a code works once");
    assert!(devices::pair_finish(&e, "0000", "x").is_err());
    assert_eq!(devices::auth(&e, &key).map(|x| x.id), Some(d.id.clone()));
    // Only the hash is stored.
    let stored: String = e.store.with(|c| c.query_row("SELECT key_hash FROM phone_devices", [], |r| r.get(0))).unwrap();
    assert_ne!(stored, key);
    assert!(devices::auth(&e, &"0".repeat(64)).is_none());
    // A new code replaces an unused one.
    let (a, _) = devices::pair_start(&e).unwrap();
    let (b, _) = devices::pair_start(&e).unwrap();
    assert!(devices::pair_finish(&e, &a, "x").is_err());
    assert!(devices::pair_finish(&e, &b, "x").is_ok());
    devices::revoke(&e, &d.id).unwrap();
    assert!(devices::auth(&e, &key).is_none());
    assert_eq!(devices::list(&e).len(), 1);
    done(e, tmp);
}

#[test]
fn pin_locks_after_five_wrong_tries() {
    let (e, tmp) = engine("pin");
    let (t, _) = devices::pair_start(&e).unwrap();
    let (d, _) = devices::pair_finish(&e, &t, "p").unwrap();
    assert!(devices::set_pin(&e, &d, "12", None).is_err());
    devices::set_pin(&e, &d, "4821", None).unwrap();
    let d = devices::get(&e, &d.id).unwrap();
    assert!(!d.pin.as_deref().unwrap().contains("4821"));
    assert!(devices::set_pin(&e, &d, "9999", Some("0000")).is_err(), "changing needs the old one");
    devices::check_pin(&e, &d, "4821").unwrap();
    for _ in 0..5 {
        assert!(devices::check_pin(&e, &d, "1111").is_err());
    }
    assert!(devices::check_pin(&e, &d, "4821").unwrap_err().contains("Too many"));
    done(e, tmp);
}

fn req<'a>(method: &'a str, path: &'a str, key: Option<&str>, body: Value) -> Req<'a> {
    Req { method, path, key: key.map(String::from), https: false, marked: method != "GET", body }
}

fn json_of(r: Reply) -> (u16, Value, Option<String>) {
    let Reply::Json(c, v, k) = r;
    (c, v, k)
}

#[test]
fn the_api_needs_a_paired_phone_and_the_header() {
    let (e, tmp) = engine("api");
    // No web app any more: only the API (and /forge.apk, served by the listener itself).
    for path in ["/", "/index.html", "/sw.js", "/manifest.webmanifest", "/forge-ca.crt"] {
        assert_eq!(json_of(handle(&e, &req("GET", path, None, Value::Null))).0, 404, "{path}");
    }
    assert_eq!(json_of(handle(&e, &req("GET", "/api/health", None, Value::Null))).0, 401);
    let (t, _) = devices::pair_start(&e).unwrap();
    let mut r = req("POST", "/api/pair", None, json!({"token": t, "name": "Pixel"}));
    r.marked = false;
    assert_eq!(json_of(handle(&e, &r)).0, 403, "changes need X-Forge-Phone");
    let (code, v, cookie) = json_of(handle(&e, &req("POST", "/api/pair", None, json!({"token": t, "name": "Pixel"}))));
    assert_eq!(code, 200, "{v}");
    let cookie = cookie.unwrap();
    assert!(cookie.starts_with("forge_phone=") && cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict") && !cookie.contains("Secure"));
    // The app reads its key from Set-Cookie and sends it as a bearer.
    let raw = cookie.split(';').next().unwrap().trim_start_matches("forge_phone=").to_string();
    let key = server::key_of(None, Some(&format!("Bearer {raw}"))).unwrap();
    let (code, me, _) = json_of(handle(&e, &req("GET", "/api/me", Some(&key), Value::Null)));
    assert_eq!(code, 200);
    assert_eq!(me["device"]["name"], "Pixel");
    assert_eq!(me["device"]["unlock"], "none");
    assert!(me.to_string().find(&key).is_none(), "the key never comes back");
    let h = json_of(handle(&e, &req("GET", "/api/health", Some(&key), Value::Null))).1;
    assert_eq!(h["projects"], json!([]));
    assert!(h["alerts"].is_array() && h["approvals"].is_array());
    // What the PWA had and the app does not use is gone.
    for (m, path) in [("GET", "/api/projects/p1"), ("GET", "/api/alerts"), ("GET", "/api/digest"), ("POST", "/api/push"), ("POST", "/api/actions/restart"), ("GET", "/api/webauthn/register")] {
        assert_eq!(json_of(handle(&e, &req(m, path, Some(&key), json!({"project": "p1"})))).0, 404, "{path}");
    }
    // Forget: the key stops working.
    assert_eq!(json_of(handle(&e, &req("POST", "/api/forget", Some(&key), json!({})))).0, 200);
    assert_eq!(json_of(handle(&e, &req("GET", "/api/me", Some(&key), Value::Null))).0, 401);
    done(e, tmp);
}

#[test]
fn one_alert_per_incident_and_kinds_switched_off_stay_off_the_phone() {
    let (e, tmp) = engine("alerts");
    alerts::start_cursor(&e);
    e.store.add_event("service.crashed", Some("shop"), Some("api"), "api exited with code 1");
    e.store.add_event("service.crashed", Some("shop"), Some("api"), "api exited with code 1");
    assert_eq!(alerts::read_events(&e), 1, "the second crash belongs to the same incident");
    let h = data::health(&e);
    assert_eq!(h["alerts"].as_array().unwrap().len(), 1);
    assert_eq!(h["alerts"][0]["title"], "Forge: api crashed");
    // A third crash in ten minutes: a crash loop (a new incident, the single crash closed).
    e.store.add_event("service.crashed", Some("shop"), Some("api"), "api exited with code 1");
    assert_eq!(alerts::read_events(&e), 1);
    let open = alerts::list(&e, true, 10);
    assert_eq!(open.iter().map(|i| i.kind.as_str()).collect::<Vec<_>>(), ["crash-loop"]);
    // The service is not crashed (it does not exist): the loop clears.
    alerts::close_cleared(&e);
    assert!(alerts::list(&e, true, 10).is_empty());
    // One-shot events stay open long enough for the app to see them.
    e.store.add_event("deploy.failed", Some("shop"), Some("deploy:d1"), "Deploy d1 failed");
    alerts::read_events(&e);
    assert_eq!(data::health(&e)["alerts"][0]["kind"], "deploy-failed");
    assert_eq!(alerts::close_shown(&e), 0, "not yet");
    e.store.with(|c| c.execute("UPDATE phone_incidents SET opened_at = opened_at - ?", [alerts::SHOWN_MS + 1])).unwrap();
    assert_eq!(alerts::close_shown(&e), 1);
    // A kind switched off: kept in the list, never on the phone.
    let path = crate::packages::config::global_path(&e, "phone");
    let mut d = crate::packages::config::read(&path).unwrap().unwrap();
    d.front.insert("alerts".into(), json!(["crash"]));
    crate::packages::config::write(&path, &Phone, &d).unwrap();
    e.store.add_event("deploy.failed", Some("shop"), Some("deploy:d2"), "Deploy d2 failed");
    alerts::read_events(&e);
    assert!(alerts::list(&e, true, 10).iter().any(|i| i.kind == "deploy-failed"));
    assert_eq!(data::health(&e)["alerts"], json!([]));
    done(e, tmp);
}

#[test]
fn a_test_alert_is_a_new_incident_each_time() {
    let (e, tmp) = engine("test");
    let r = test_alert(&e);
    assert_eq!(r["delivered"], 0);
    assert!(r["problem"].as_str().unwrap().contains("paired"), "{r}");
    let first = data::health(&e)["alerts"][0]["id"].as_i64().unwrap();
    let (t, _) = devices::pair_start(&e).unwrap();
    devices::pair_finish(&e, &t, "p").unwrap();
    let r = test_alert(&e);
    assert!(r["problem"].as_str().unwrap().contains("Forge app"), "no app holds the stream: {r}");
    let h = data::health(&e);
    assert_eq!(h["alerts"].as_array().unwrap().len(), 1, "the earlier test closed");
    assert!(h["alerts"][0]["id"].as_i64().unwrap() > first, "a new id: the app notifies again");
    assert_eq!(h["alerts"][0]["kind"], "test");
    done(e, tmp);
}

#[test]
fn old_config_keys_are_tolerated_and_dropped() {
    let (e, tmp) = engine("retired");
    let path = crate::packages::config::global_path(&e, "phone");
    let mut d = crate::packages::config::read(&path).unwrap().unwrap();
    for (k, v) in [("https", json!(true)), ("quiet_hours", json!("22:00-07:00")), ("digest_time", json!("08:00"))] {
        d.front.insert(k.into(), v);
    }
    assert!(crate::packages::config::validate(&Phone, &d.front).is_ok());
    crate::packages::config::write(&path, &Phone, &d).unwrap();
    let back = crate::packages::config::read(&path).unwrap().unwrap();
    assert!(!back.front.contains_key("https") && !back.front.contains_key("digest_time"), "{:?}", back.front);
    assert_eq!(settings(&e), Settings::default());
    done(e, tmp);
}

// health ------------------------------------------------------------------------------------------------------------------

#[test]
fn dots() {
    use crate::supervisor::State::*;
    assert_eq!(data::dot(&[], 0), "grey");
    assert_eq!(data::dot(&[Stopped, Stopped], 0), "grey");
    assert_eq!(data::dot(&[Running, Running], 0), "green");
    assert_eq!(data::dot(&[Running, Running], 2), "amber");
    assert_eq!(data::dot(&[Running, Stopped], 0), "amber");
    assert_eq!(data::dot(&[Running, Starting], 0), "amber");
    assert_eq!(data::dot(&[Running, Crashed], 0), "red");
}

#[test]
fn listener_addresses_are_private_only() {
    use std::net::IpAddr;
    for ok in ["192.168.1.20", "10.0.0.4", "172.16.3.1"] {
        assert!(server::lan_ok(ok.parse::<IpAddr>().unwrap()), "{ok}");
    }
    for bad in ["0.0.0.0", "127.0.0.1", "8.8.8.8", "100.101.102.103", "::1"] {
        assert!(!server::lan_ok(bad.parse::<IpAddr>().unwrap()), "{bad}");
    }
    assert!(server::wanted(&Settings { network: "off".into(), ..Settings::default() }).is_err());
    assert_eq!(server::key_of(None, Some("Bearer abc")).as_deref(), Some("abc"));
    assert_eq!(server::key_of(Some("a=1; forge_phone=k1"), None).as_deref(), Some("k1"));
    assert_eq!(server::key_of(Some("a=1"), None), None);
}

#[test]
fn tools_are_gated_and_check_again_is_ready_once_a_phone_is_paired() {
    let tmp = std::env::temp_dir().join(format!("forge-phone-gate-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    assert!(crate::packages::refusal(&e, "phone_status").is_some());
    crate::packages::install(&e, "phone", None).unwrap();
    assert!(crate::packages::refusal(&e, "phone_status").is_none());
    let v = crate::packages::call(&e, "phone_status", &json!({})).unwrap().unwrap();
    assert_eq!(v["devices"], json!([]));
    let p = crate::packages::get("phone").unwrap();
    let front = crate::packages::config::defaults(p, "setting-up");
    let checks = p.checks(&e, &front);
    assert!(checks.iter().any(|c| c.name == "paired phone" && !c.ok));
    assert_eq!(crate::packages::check(&e, p, None).unwrap()["status"], "needs-attention");
    let (t, _) = devices::pair_start(&e).unwrap();
    devices::pair_finish(&e, &t, "p").unwrap();
    assert!(p.checks(&e, &front).iter().all(|c| c.ok), "{:?}", p.checks(&e, &front));
    assert_eq!(crate::packages::check(&e, p, None).unwrap()["status"], "ready", "Check again after pairing");
    let v = crate::packages::call(&e, "phone_status", &json!({})).unwrap().unwrap();
    assert_eq!(v["apk"]["name"], format!("forge-{}-android.apk", env!("CARGO_PKG_VERSION")));
    assert_eq!(v["devices"][0]["watching"], false);
    assert_eq!(Settings::from_front(&front), Settings::default(), "defaults agree");
    crate::packages::uninstall(&e, "phone", true).unwrap();
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[cfg(feature = "ui")]
#[test]
fn the_pairing_qr_code_encodes_the_url() {
    let (n, m) = crate::ui::phone::qr_modules("http://192.168.1.20:7791/#pair=0123456789abcdef0123456789abcdef").unwrap();
    assert!(n >= 25 && m.len() == n * n);
    // Finder patterns in three corners.
    assert!(m[0] && m[n - 1] && m[(n - 1) * n]);
}

// approvals ---------------------------------------------------------------------------------------------------------

#[test]
fn the_phone_answers_approvals_and_a_here_only_allow_needs_its_pin() {
    use crate::approvals::{self as ap, Spec, State};
    let (e, tmp) = engine("approvals");
    let (t, _) = devices::pair_start(&e).unwrap();
    let (_, key) = devices::pair_finish(&e, &t, "p").unwrap();
    assert_eq!(json_of(handle(&e, &req("GET", "/api/approvals", None, Value::Null))).0, 401);
    let mut s = Spec::new("share", "share api for 1 hour");
    s.project = Some("p1".into());
    let a = ap::ask(&e, s).unwrap();
    let (code, v, _) = json_of(handle(&e, &req("GET", "/api/approvals", Some(&key), Value::Null)));
    assert_eq!(code, 200);
    assert_eq!(v["approvals"][0]["id"], a.id.as_str());
    assert_eq!(json_of(handle(&e, &req("GET", "/api/health", Some(&key), Value::Null))).1["approvals"][0]["id"], a.id.as_str(), "the stream's health carries them");
    // Changes need the header; a wrong digest is refused; the right one allows, once.
    let path = format!("/api/approvals/{}", a.id);
    let mut r = req("POST", &path, Some(&key), json!({"allow": true, "digest": a.digest}));
    r.marked = false;
    assert_eq!(json_of(handle(&e, &r)).0, 403);
    assert_eq!(json_of(handle(&e, &req("POST", &path, Some(&key), json!({"allow": true, "digest": "0".repeat(64)})))).0, 409);
    assert_eq!(json_of(handle(&e, &req("POST", &path, Some(&key), json!({"allow": true, "digest": a.digest})))).1["state"], "allowed");
    assert!(matches!(ap::wait(&e, &a.id, Duration::from_secs(10)), State::Allowed(Ok(_))));
    assert_eq!(json_of(handle(&e, &req("POST", &path, Some(&key), json!({"allow": true, "digest": a.digest})))).0, 409, "once");
    // A here_only one: Deny needs nothing; Allow needs the phone's PIN.
    let mut s = Spec::new("command", "run a new command");
    s.here_only = true;
    s.target = "x".into();
    let b = ap::ask(&e, s.clone()).unwrap();
    let path = format!("/api/approvals/{}", b.id);
    let (code, v, _) = json_of(handle(&e, &req("POST", &path, Some(&key), json!({"allow": true, "digest": b.digest}))));
    assert_eq!(code, 409);
    assert!(v["error"].as_str().unwrap().contains("PIN"), "{v}");
    assert_eq!(json_of(handle(&e, &req("POST", "/api/pin", Some(&key), json!({"pin": "2468"})))).0, 200);
    assert_eq!(json_of(handle(&e, &req("POST", &path, Some(&key), json!({"allow": true, "digest": b.digest, "pin": "1111"})))).0, 403);
    assert_eq!(ap::state(&e, &b.id), State::Pending, "a wrong PIN answers nothing");
    assert_eq!(json_of(handle(&e, &req("POST", &path, Some(&key), json!({"allow": true, "digest": b.digest, "pin": "2468"})))).1["state"], "allowed");
    let mut s2 = s.clone();
    s2.target = "y".into();
    let c = ap::ask(&e, s2).unwrap();
    assert_eq!(json_of(handle(&e, &req("POST", &format!("/api/approvals/{}", c.id), Some(&key), json!({"allow": false, "digest": c.digest})))).1["state"], "denied");
    assert_eq!(json_of(handle(&e, &req("POST", "/api/approvals/ap_nope", Some(&key), json!({"allow": false})))).0, 404);
    done(e, tmp);
}
