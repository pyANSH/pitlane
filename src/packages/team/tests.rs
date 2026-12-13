use super::*;
use crate::authority::{Caller, with_caller};
use std::path::PathBuf;

fn engine(tag: &str) -> (Engine, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("forge-team-{tag}-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    crate::packages::install(&e, "team", None).unwrap();
    (e, tmp)
}

fn done(e: Engine, tmp: PathBuf) {
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

fn project(e: &Engine, tmp: &std::path::Path, name: &str) -> crate::store::Project {
    let dir = tmp.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    e.add_project(&dir.to_string_lossy()).unwrap()
}

const SECRET: &str = concat!("sk_", "live_FAKExLmP7rT4vW8yZ1aB3cD5eF");

#[test]
fn the_project_file_round_trips_with_names_and_never_values() {
    let (e, tmp) = engine("file");
    let p = project(&e, &tmp, "shop");
    with_caller(Caller::Window, || e.add_service(&p.id, "web", "npm run dev", &p.path, Some(3000))).unwrap();
    let owner = e.vault_owner(&p.id);
    e.vault.set(&owner, "dev", "STRIPE_KEY", SECRET).unwrap();
    e.vault.set(&owner, "prod", "SENTRY_DSN", "https://abc@o1.ingest.sentry.io/2").unwrap();
    let w = projectfile::write(&e, &p).unwrap();
    let text = std::fs::read_to_string(w["path"].as_str().unwrap()).unwrap();
    assert!(text.starts_with("# Forge project file"), "{text}");
    assert!(text.contains("STRIPE_KEY") && text.contains("SENTRY_DSN"), "{text}");
    assert!(!text.contains(SECRET) && !text.contains("ingest.sentry"), "no values: {text}");
    let back = projectfile::parse(&text).unwrap();
    assert_eq!(back, projectfile::build(&e, &p));
    assert_eq!(back["services"]["web"]["port"], 3000);
    assert_eq!(back["env"]["dev"], json!(["STRIPE_KEY"]));
    // Written twice: the same bytes; the status says up to date and applied (the owner is asked nothing).
    projectfile::write(&e, &p).unwrap();
    assert_eq!(std::fs::read_to_string(w["path"].as_str().unwrap()).unwrap(), text);
    let st = projectfile::status(&e, &p);
    assert_eq!(st["upToDate"], true);
    assert_eq!(st["applied"], true);
    assert_eq!(projectfile::sweep(&e), 0);
    // A command holding a token is never written.
    with_caller(Caller::Window, || e.add_service(&p.id, "worker", &format!("node w.js --token {SECRET}"), &p.path, None)).unwrap();
    assert!(projectfile::write(&e, &p).unwrap_err().contains("services.worker.command"));
    // A file listing a value as a name is refused.
    assert!(projectfile::parse("env:\n  dev: [\"a b\"]\n").is_err());
    assert!(projectfile::parse("version: 2\n").unwrap_err().contains("newer"));
    done(e, tmp);
}

#[test]
fn applying_adds_services_unapproved_and_asks_only_for_missing_keys() {
    let (e, tmp) = engine("apply");
    let dir = tmp.join("joined");
    std::fs::create_dir_all(dir.join(".forge")).unwrap();
    std::fs::write(dir.join(".forge/project.yml"), "version: 1\nname: shop\nservices:\n  api: { command: node server.js, cwd: ., port: 4000, kind: app }\ndatabases: { DATABASE_URL: postgres }\nenv:\n  dev: [STRIPE_KEY, MAIL_KEY]\n  prod: [SENTRY_DSN]\nbase_branches: { dev: main }\n").unwrap();
    let p = e.add_project(&dir.to_string_lossy()).unwrap();
    let owner = e.vault_owner(&p.id);
    e.vault.set(&owner, &p.run_env, "MAIL_KEY", "x").unwrap();
    let r = projectfile::apply(&e, &p, true).unwrap();
    assert_eq!(r["servicesAdded"], json!(["api"]));
    assert_eq!(r["asked"], json!(["STRIPE_KEY"]), "{r}");
    assert_eq!(r["missing"]["prod"], json!(["SENTRY_DSN"]));
    let s = e.store.services(Some(&p.id)).into_iter().find(|s| s.name == "api").unwrap();
    assert_eq!(s.port, Some(4000));
    assert!(!crate::authority::command_ok(&e, &s), "a command from a file asks at its first start");
    let asks = e.pending_secrets();
    assert!(asks.iter().any(|a| a["name"] == "STRIPE_KEY") && !asks.iter().any(|a| a["name"] == "MAIL_KEY"));
    // Applied once per file: the sweep skips it until the file changes.
    assert_eq!(projectfile::sweep(&e), 0);
    std::fs::write(dir.join(".forge/project.yml"), "version: 1\nname: shop\nenv:\n  dev: [OTHER_KEY]\n").unwrap();
    assert_eq!(projectfile::sweep(&e), 1);
    // The MCP tool: names only.
    let v = with_caller(Caller::agent(), || crate::mcp::call(&e, "team_missing_keys", &json!({"projectId": p.id}))).unwrap();
    assert_eq!(v["missing"]["dev"], json!(["OTHER_KEY"]));
    done(e, tmp);
}

#[test]
fn join_links_round_trip_and_bad_ones_are_refused() {
    let l = join::Link { repo: "git@github.com:acme/shop.git".into(), branch: Some("develop".into()), hash: Some("a".repeat(64)), from: Some("ana".into()), key: Some(keys::b64(&[7u8; 32])) };
    let s = join::encode(&l);
    assert!(s.starts_with("forge://join/"));
    assert_eq!(join::parse(&s).unwrap(), l);
    let min = join::Link { repo: "https://gitlab.com/a/b.git".into(), ..Default::default() };
    assert_eq!(join::parse(&join::encode(&min)).unwrap(), min);
    let make = |v: Value| format!("forge://join/{}", keys::b64(v.to_string().as_bytes()));
    assert!(join::parse("https://example.com/x").unwrap_err().contains("not a Forge join link"));
    assert!(join::parse("forge://join/!!!").unwrap_err().contains("damaged"));
    assert!(join::parse(&make(json!({"branch": "main"}))).unwrap_err().contains("no repository"));
    assert!(join::parse(&make(json!({"repo": "--upload-pack=evil"}))).is_err());
    assert!(join::parse(&make(json!({"repo": "file name"}))).is_err());
    assert!(join::parse(&make(json!({"repo": "git@h:a/b", "hash": "abc"}))).unwrap_err().contains("hash"));
    assert!(join::parse(&make(json!({"repo": "git@h:a/b", "branch": "-x"}))).is_err());
    assert!(join::parse(&make(json!({"repo": "git@h:a/b", "key": "short"}))).is_err());
}

#[test]
fn joining_clones_compares_the_hash_and_applies() {
    let (e, tmp) = engine("join");
    let text = "version: 1\nname: shop\nenv:\n  dev: [STRIPE_KEY]\n";
    let h = projectfile::hash(text.as_bytes());
    let root = tmp.clone();
    let clone = move |e: &Engine, url: &str| -> Result<String, String> {
        assert_eq!(url, "git@github.com:acme/shop.git");
        let dir = root.join(format!("shop-{}", crate::vault::random_hex(2)));
        std::fs::create_dir_all(dir.join(".forge")).unwrap();
        std::fs::write(dir.join(".forge/project.yml"), text).unwrap();
        Ok(e.add_project(&dir.to_string_lossy())?.id)
    };
    let link = join::encode(&join::Link { repo: "git@github.com:acme/shop.git".into(), hash: Some(h.clone()), from: Some("ana".into()), ..Default::default() });
    let r = join::join(&e, &link, &clone).unwrap();
    assert_eq!(r["hashMatches"], true);
    assert_eq!(r["applied"]["asked"], json!(["STRIPE_KEY"]));
    assert!(r["warnings"].as_array().unwrap().is_empty());
    let other = join::encode(&join::Link { repo: "git@github.com:acme/shop.git".into(), hash: Some("b".repeat(64)), ..Default::default() });
    let r = join::join(&e, &other, &clone).unwrap();
    assert_eq!(r["hashMatches"], false);
    assert!(r["warnings"][0].as_str().unwrap().contains("changed"));
    done(e, tmp);
}

#[test]
fn shared_keys_open_only_for_their_recipient_and_only_untampered() {
    let (a, ta) = engine("ka");
    let (b, tb) = engine("kb");
    let (c, tc) = engine("kc");
    let pa = project(&a, &ta, "shop");
    let pb = project(&b, &tb, "shop");
    let owner = a.vault_owner(&pa.id);
    a.vault.set(&owner, "dev", "STRIPE_KEY", SECRET).unwrap();
    a.vault.set(&owner, "dev", "MAIL_KEY", "m-1").unwrap();
    let bpub = keys::b64(&keys::public(&b).unwrap());
    // Its own key: refused.
    assert!(keys::share(&a, &pa.id, "dev", &keys::b64(&keys::public(&a).unwrap()), None).is_err());
    let s = keys::share(&a, &pa.id, "dev", &bpub, None).unwrap();
    let blob = s["blob"].as_str().unwrap().to_string();
    assert!(blob.starts_with(keys::PREFIX) && !blob.contains(SECRET));
    assert_eq!(s["names"], json!(["MAIL_KEY", "STRIPE_KEY"]));
    // The recipient sees names, then imports values.
    let peek = keys::peek(&b, &blob).unwrap();
    assert_eq!(peek["names"], json!(["MAIL_KEY", "STRIPE_KEY"]));
    assert_eq!(peek["project"], json!(pb.id));
    assert!(!peek.to_string().contains(SECRET));
    keys::import(&b, &blob, &pb.id, None).unwrap();
    assert_eq!(b.vault.values(&b.vault_owner(&pb.id), "dev").unwrap()["STRIPE_KEY"], SECRET);
    // Another Forge can't open it.
    assert!(keys::peek(&c, &blob).unwrap_err().contains("another Forge"));
    // Changed anywhere: refused.
    let (head, body) = blob.split_once('.').unwrap();
    let mut chars: Vec<char> = body.chars().collect();
    let i = chars.len() - 5;
    chars[i] = if chars[i] == 'A' { 'B' } else { 'A' };
    assert!(keys::peek(&b, &format!("{head}.{}", chars.into_iter().collect::<String>())).is_err());
    let hb = keys::unb64(head.strip_prefix(keys::PREFIX).unwrap()).unwrap();
    let mut h: Value = serde_json::from_slice(&hb).unwrap();
    h["env"] = json!("prod");
    assert!(keys::peek(&b, &format!("{}{}.{body}", keys::PREFIX, keys::b64(h.to_string().as_bytes()))).is_err());
    assert!(keys::peek(&b, "forge-keys:abc").is_err());
    // Only some names.
    let one = keys::share(&a, &pa.id, "dev", &bpub, Some(&["MAIL_KEY".to_string()])).unwrap();
    assert_eq!(one["names"], json!(["MAIL_KEY"]));
    // The identity stays the same across opens.
    assert_eq!(keys::public(&b).unwrap(), keys::public(&b).unwrap());
    done(a, ta);
    done(b, tb);
    done(c, tc);
}

#[test]
fn expiry_warns_once_per_stage() {
    let (e, tmp) = engine("exp");
    let p = project(&e, &tmp, "shop");
    let owner = e.vault_owner(&p.id);
    e.vault.set(&owner, "dev", "STRIPE_KEY", "x").unwrap();
    assert!(expiry::set(&e, &p.id, "dev", "NOPE", Some("2030-01-01"), None).is_err());
    assert!(expiry::set(&e, &p.id, "dev", "STRIPE_KEY", Some("2030-02-30"), None).is_err());
    expiry::set(&e, &p.id, "dev", "STRIPE_KEY", Some("2030-03-10"), Some("rotate in the Stripe dashboard")).unwrap();
    let at = expiry::parse_date("2030-03-10").unwrap();
    assert_eq!(expiry::date(at), "2030-03-10");
    let day = 86_400_000;
    let events = |e: &Engine, k: &str| e.store.events(None, 100).into_iter().filter(|x| x.kind == k).count();
    assert_eq!(expiry::warn(&e, 14, at - 30 * day), 0);
    assert_eq!(expiry::warn(&e, 14, at - 10 * day), 1);
    assert_eq!(expiry::warn(&e, 14, at - 9 * day), 0);
    assert_eq!(events(&e, "team.key-expiring"), 1);
    assert_eq!(expiry::warn(&e, 14, at + day), 1);
    assert_eq!(expiry::warn(&e, 14, at + 2 * day), 0);
    assert_eq!(events(&e, "team.key-expired"), 1);
    // A new date starts over.
    expiry::set(&e, &p.id, "dev", "STRIPE_KEY", Some("2031-03-10"), None).unwrap();
    assert_eq!(expiry::warn(&e, 14, at + 2 * day), 0);
    assert_eq!(expiry::of_project(&e, &p.id)[0]["expires"], "2031-03-10");
    // Through MCP: set, list, clear.
    let v = with_caller(Caller::agent(), || crate::mcp::call(&e, "team_key_expiry", &json!({"projectId": p.id, "env": "dev", "name": "STRIPE_KEY", "expires": null}))).unwrap();
    assert_eq!(v["cleared"], "STRIPE_KEY");
    assert!(expiry::of_project(&e, &p.id).is_empty());
    done(e, tmp);
}

#[test]
fn team_tools_and_routes_wait_for_install() {
    let tmp = std::env::temp_dir().join(format!("forge-team-off-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    assert!(crate::packages::call(&e, "team_project_file", &json!({"projectId": "x"})).unwrap().unwrap_err().contains("not installed"));
    let seg = ["api", "team"];
    assert_eq!(crate::api::route(&e, &tiny_http::Method::Get, &seg, &Default::default(), &Value::Null).unwrap_err().0, 404);
    crate::packages::install(&e, "team", None).unwrap();
    let v = crate::api::route(&e, &tiny_http::Method::Get, &seg, &Default::default(), &Value::Null).unwrap();
    assert_eq!(v["identity"]["publicKey"].as_str().unwrap().len(), 43);
    done(e, tmp);
}
