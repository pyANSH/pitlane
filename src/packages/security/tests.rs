use super::*;
use crate::authority::{Caller, with_caller};
use crate::containers::tests::Fake;
use std::path::PathBuf;

fn engine(tag: &str) -> (Engine, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("forge-sec-{tag}-{}", crate::vault::random_hex(4)));
    let e = Engine::open(tmp.join("d")).unwrap();
    (e, tmp)
}

fn token() -> String {
    // Built at run time: no token-shaped string in the source.
    format!("ghp_{}", "Zq81LmN0pR".repeat(4)).chars().take(40).collect()
}

fn project(e: &Engine, tmp: &Path) -> Project {
    let repo = tmp.join("shop");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("package.json"), r#"{"scripts":{"dev":"node s.js"}}"#).unwrap();
    std::fs::write(repo.join("src/k.js"), format!("const t = \"{}\";\n", token())).unwrap();
    std::fs::write(repo.join(".env"), "A=1\n").unwrap();
    std::fs::write(repo.join("package-lock.json"), r#"{"lockfileVersion":3,"packages":{"node_modules/lodash":{"version":"4.17.20"}}}"#).unwrap();
    e.add_project(&repo.to_string_lossy()).unwrap()
}

fn io_with<'a>(fake: &'a Fake, http: osv::Http<'a>) -> Io<'a> {
    Io { cli: fake, http, listeners: &|| vec![checks::Listener { addr: "0.0.0.0".into(), port: 3000 }] }
}

fn osv_answer(url: &str, _b: Option<&Value>) -> Result<Value, String> {
    if url == osv::BATCH_URL {
        Ok(json!({"results": [{"vulns": [{"id": "GHSA-sec-test-1"}]}]}))
    } else {
        Ok(json!({"summary": "Prototype pollution", "database_specific": {"severity": "CRITICAL"}}))
    }
}

#[test]
fn a_scan_finds_secrets_env_files_and_advisories_and_keeps_them() {
    let (e, tmp) = engine("scan");
    crate::packages::install(&e, NAME, None).unwrap();
    let p = project(&e, &tmp);
    let fake = Fake::default();
    fake.answer("ps", Ok(""));
    let r = scan_with(&e, &p, "you", None, &io_with(&fake, &osv_answer)).unwrap();
    let rules: Vec<(&str, &str)> = r.findings.iter().map(|f| (f.check.as_str(), f.rule.as_str())).collect();
    assert!(rules.contains(&("secrets", "github-token")), "{rules:?}");
    assert!(rules.contains(&("dotenv", "dotenv-on-disk")), "{rules:?}");
    assert!(rules.contains(&("dependencies", "GHSA-sec-test-1")), "{rules:?}");
    // Most severe first.
    assert_eq!(r.findings[0].severity, Severity::Critical);
    // Never the value, anywhere it is kept or shown.
    let kept = e.store.with(|c| c.query_row("SELECT findings FROM security_scans WHERE project_id=?", [&p.id], |r| r.get::<_, String>(0))).unwrap();
    assert!(!kept.contains(&token()));
    let v = view(&e, &p.id);
    assert!(!v.to_string().contains(&token()));
    assert_eq!(v["counts"]["critical"], 1);
    // A new secret is announced once.
    let events = || e.store.events(Some(&p.id), 50).into_iter().filter(|x| x.kind == "security.secret").count();
    assert_eq!(events(), 1);
    scan_with(&e, &p, "you", None, &io_with(&fake, &osv_answer)).unwrap();
    assert_eq!(events(), 1, "the same secret again is not news");

    // Ignored by the person: not in the agent's list, counted apart.
    let fp = r.findings.iter().find(|f| f.rule == "github-token").unwrap().fingerprint.clone();
    let seg = |s: &str| s.split('/').filter(|x| !x.is_empty()).map(String::from).collect::<Vec<_>>();
    let path = format!("/api/projects/{}/security/ignore", p.id);
    let s2 = seg(&path);
    let s2: Vec<&str> = s2.iter().map(|s| s.as_str()).collect();
    let refused = with_caller(Caller::agent(), || route(&e, &Method::Post, &s2, &json!({"fingerprint": fp})).unwrap());
    assert_eq!(refused.unwrap_err().0, 403, "an agent can't ignore a finding");
    with_caller(Caller::Window, || route(&e, &Method::Post, &s2, &json!({"fingerprint": fp})).unwrap()).unwrap();
    let a = agent_view(&e, &p.id, &last(&e, &p.id).unwrap());
    assert!(!a["findings"].as_array().unwrap().iter().any(|f| f["fingerprint"] == fp.as_str()));
    assert_eq!(a["ignored"], 1);

    // Partial scan keeps the other checks' findings.
    let r2 = scan_with(&e, &p, "you", Some(&["dotenv".to_string()]), &io_with(&fake, &osv_answer)).unwrap();
    assert!(r2.findings.iter().any(|f| f.check == "dependencies"));

    // The summary has the project.
    let s = summary(&e);
    assert!(s["projects"].as_array().unwrap().iter().any(|x| x["id"] == p.id.as_str() && x["counts"]["critical"] == 1));
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn the_gate_stops_a_push_with_a_secret_until_it_is_ignored() {
    let (e, tmp) = engine("gate");
    let p = project(&e, &tmp);
    // Not installed: never in the way.
    assert!(gate(&e, &p.id, "push").is_ok());
    crate::packages::install(&e, NAME, None).unwrap();
    let block = gate(&e, &p.id, "deploy").unwrap_err();
    assert_eq!(block.iter().map(|f| f.rule.as_str()).collect::<Vec<_>>(), ["github-token"], "an env file only on disk doesn't stop a deploy");
    assert!(gate_words(&block).contains("GitHub token in src/k.js:1"));
    assert!(e.store.events(Some(&p.id), 20).iter().any(|x| x.kind == "security.blocked"));
    set_ignored(&e, &p.id, &block[0].fingerprint, "", true).unwrap();
    assert!(gate(&e, &p.id, "deploy").is_ok());
    // An ignored path is skipped as well.
    set_ignored(&e, &p.id, &block[0].fingerprint, "", false).unwrap();
    let cfg = config::project_path(Path::new(&p.path), NAME);
    std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
    std::fs::write(&cfg, "---\npackage: security\nversion: 1\nstatus: ready\nignore: [src]\n---\n").unwrap();
    assert!(gate(&e, &p.id, "deploy").is_ok());
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn the_tool_is_gated_by_the_package_and_returns_no_values() {
    let (e, tmp) = engine("tool");
    let p = project(&e, &tmp);
    let call = |a: Value| with_caller(Caller::agent(), || crate::mcp::call(&e, "security_scan", &a));
    assert!(call(json!({})).unwrap_err().contains("not installed"));
    crate::packages::install(&e, NAME, None).unwrap();
    // Only the offline checks (no OSV, no Docker in a test).
    let v = call(json!({"projectId": p.id, "checks": ["secrets", "dotenv", "config"]})).unwrap();
    assert!(v["findings"].as_array().unwrap().iter().any(|f| f["rule"] == "github-token"));
    assert!(!v.to_string().contains(&token()));
    let all = call(json!({})).unwrap();
    assert_eq!(all["projects"][0]["id"], p.id.as_str());
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn move_to_vault_takes_the_env_file_off_disk() {
    let (e, tmp) = engine("vault");
    crate::packages::install(&e, NAME, None).unwrap();
    let p = project(&e, &tmp);
    let fake = Fake::default();
    scan_with(&e, &p, "you", Some(&["dotenv".to_string()]), &io_with(&fake, &osv_answer)).unwrap();
    assert!(last(&e, &p.id).unwrap().findings.iter().any(|f| f.check == "dotenv"));
    let out = move_to_vault(&e, &p, &json!([".env"])).unwrap();
    assert!(!Path::new(&p.path).join(".env").exists(), "{out}");
    assert!(!last(&e, &p.id).unwrap().findings.iter().any(|f| f.check == "dotenv"));
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}
