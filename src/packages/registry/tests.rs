use super::*;
use crate::authority::{Caller, with_caller};
use crate::packages::{ALL, installed};

fn engine(tag: &str) -> (Engine, PathBuf) {
    assert!(mocked(), "the tests run with the mock registry (FORGE_REGISTRY unset or mock)");
    let tmp = std::env::temp_dir().join(format!("forge-reg-{tag}-{}", crate::vault::random_hex(4)));
    (Engine::open(tmp.join("d")).unwrap(), tmp)
}

fn done(e: Engine, tmp: PathBuf) {
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

fn gate(e: &Engine, a: Value) -> ToolGate {
    with_caller(Caller::agent(), || crate::authority::tool_gate(e, "package_install", &a))
}

#[test]
fn the_mock_index_lists_every_compiled_package_as_if_from_github_and_verifies() {
    let (e, tmp) = engine("index");
    let (entries, errors) = index(&e, true);
    assert!(errors.is_empty(), "{errors:?}");
    let names: Vec<&str> = entries.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ALL.iter().map(|p| p.name()).collect::<Vec<_>>());
    let keys = source::mock_key();
    for p in &entries {
        let pkg = crate::packages::get(&p.name).unwrap();
        assert_eq!(p.version, pkg.version());
        assert_eq!(p.needs, pkg.needs().iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(p.source, DEFAULT_REPO);
        assert!(p.download_url.starts_with("https://github.com/pyANSH/pitlane/releases/download/"), "{}", p.download_url);
        verify(&MockGitHubSource { repo: DEFAULT_REPO.into() }, p, &keys).unwrap();
        assert_eq!(state_of(&e, p), "available");
    }
    // The published shape reads back through the index parser.
    let text = serde_json::to_vec(&Index { format: 1, packages: entries.clone() }).unwrap();
    assert_eq!(parse_index(&text).unwrap().packages.len(), ALL.len());
    assert!(entries.iter().all(|p| p.permissions.vault.is_empty()), "no compiled-in package reads vault names by default");
    // The view says it is mocked; search filters.
    let v = view(&e, false, Some("worktree"));
    assert_eq!(v["mock"], true);
    assert_eq!(v["packages"].as_array().unwrap().len(), 1, "{v}");
    // Another repo publishes nothing in the mock.
    set_sources(&e, &["https://github.com/someone/pkgs.git".into(), DEFAULT_REPO.into()]).unwrap();
    assert_eq!(sources(&e), vec!["someone/pkgs", DEFAULT_REPO]);
    assert_eq!(index(&e, true).0.len(), ALL.len());
    assert!(set_sources(&e, &["not a repo".into()]).is_err());
    done(e, tmp);
}

#[test]
fn a_tampered_or_unknown_entry_is_refused() {
    let (e, tmp) = engine("tamper");
    let (entries, _) = index(&e, true);
    let src = MockGitHubSource { repo: DEFAULT_REPO.into() };
    let keys = source::mock_key();
    let mut p = entries[0].clone();
    p.permissions.docker = !p.permissions.docker;
    assert!(verify(&src, &p, &keys).unwrap_err().contains("not signed"), "permissions are signed");
    let mut p = entries[0].clone();
    p.sha256 = "0".repeat(64);
    assert!(verify(&src, &p, &keys).is_err());
    let mut p = entries[0].clone();
    p.min_forge_version = "999.0.0".into();
    assert!(verify(&src, &p, &keys).unwrap_err().contains("needs Forge 999.0.0"));
    // A package that isn't compiled in: Phase B.
    let mut p = entries[0].clone();
    p.name = "third-party".into();
    assert_eq!(state_of(&e, &p), "unsupported");
    assert!(install_entries(&e, &[p], None, &[]).unwrap_err().contains("Phase B bundles"));
    assert!(matches!(gate(&e, json!({"name": "nope"})), ToolGate::Refuse(_)));
    done(e, tmp);
}

#[test]
fn install_all_follows_needs_and_installs_everything() {
    let (e, tmp) = engine("all");
    let (entries, _) = index(&e, true);
    // Reversed, so every need comes after its user in the request.
    let rev: Vec<Entry> = entries.iter().rev().cloned().collect();
    let order = plan(&e, &rev, &[], true).unwrap();
    assert_eq!(order.len(), ALL.len());
    let pos = |n: &str| order.iter().position(|p| p.name == n).unwrap();
    for p in &order {
        for n in &p.needs {
            assert!(pos(n) < pos(&p.name), "{n} before {}", p.name);
        }
    }
    // Asking for one package brings what it needs, first.
    let w = plan(&e, &entries, &["automation".into()], false).unwrap();
    assert_eq!(w.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), vec!["agents", "automation"]);
    // The person installs everything.
    let r = with_caller(Caller::Window, || crate::mcp::call(&e, "package_install", &json!({"all": true}))).unwrap();
    let got: Vec<String> = r["installed"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
    assert_eq!(got.len(), ALL.len(), "{r}");
    for p in ALL {
        assert!(installed(&e, p.name()), "{}", p.name());
        for n in p.needs() {
            assert!(got.iter().position(|x| x == n) < got.iter().position(|x| x == p.name()));
        }
    }
    assert_eq!(r["mock"], true);
    // Nothing left: free, and nothing to do.
    assert!(matches!(gate(&e, json!({"all": true})), ToolGate::Free));
    assert!(plan(&e, &entries, &[], true).unwrap().is_empty());
    // A later version published: update.
    e.store.with(|c| c.execute("UPDATE packages SET version=0 WHERE name='git'", [])).unwrap();
    let git = entries.iter().find(|p| p.name == "git").unwrap();
    assert_eq!(state_of(&e, git), "update");
    assert!(matches!(gate(&e, json!({"name": "git"})), ToolGate::Ask(sp) if sp.title == "update the Git package"));
    let r = install_call(&e, &json!({"name": "git"})).unwrap();
    assert_eq!(r["updated"], json!(["git"]));
    assert_eq!(state_of(&e, git), "installed");
    done(e, tmp);
}

#[test]
fn an_agent_still_needs_the_persons_approval() {
    let (e, tmp) = engine("agent");
    for a in [json!({"all": true}), json!({"names": ["phone", "git"]}), json!({"name": "worktrees", "terminalGrant": "0".repeat(64)}), json!({"all": true, "yes": true})] {
        match gate(&e, a.clone()) {
            ToolGate::Ask(sp) => {
                assert_eq!(sp.kind, "package");
                assert!(sp.lines.iter().any(|l| l.contains("from github.com/pyANSH/pitlane (mock registry) · uses")), "{:?}", sp.lines);
            }
            _ => panic!("{a} must ask"),
        }
    }
    let r = with_caller(Caller::agent(), || crate::mcp::call(&e, "package_install", &json!({"all": true}))).unwrap();
    assert_eq!(r["pending"], true, "{r}");
    assert!(crate::packages::installed_set(&e).is_empty());
    // The registry's install route is the person's; reading it is not.
    let q = BTreeMap::new();
    assert!(crate::authority::person_only(&Method::Post, &["api", "packages", "registry", "install"], &q));
    assert!(crate::authority::person_only(&Method::Put, &["api", "packages", "registry", "sources"], &q));
    assert_eq!(crate::authority::route_class(&Method::Get, &["api", "packages", "registry"], &q), crate::authority::RouteClass::Agent);
    // package_search is a free read.
    assert!(matches!(with_caller(Caller::agent(), || crate::authority::tool_gate(&e, "package_search", &json!({}))), ToolGate::Free));
    done(e, tmp);
}

#[test]
fn a_terminal_grant_counts_once_for_its_exact_request() {
    let (e, tmp) = engine("grant");
    let names = vec!["phone".to_string()];
    let nonce = write_terminal_grant(&e.data, &grant_request(&names, false, None)).unwrap();
    // Another request, or a wrong nonce, still asks (and leaves the grant).
    assert!(matches!(gate(&e, json!({"names": ["git"], "terminalGrant": nonce})), ToolGate::Ask(_)));
    assert!(matches!(gate(&e, json!({"names": ["phone"], "terminalGrant": "f".repeat(64)})), ToolGate::Ask(_)));
    // The CLI's request with its nonce: free once.
    let a = json!({"names": ["phone"], "all": false, "projectId": null, "terminalGrant": nonce});
    let r = with_caller(Caller::agent(), || crate::mcp::call(&e, "package_install", &a)).unwrap();
    assert_eq!(r["installed"], json!(["phone"]), "{r}");
    crate::packages::uninstall(&e, "phone", false).unwrap();
    assert!(matches!(gate(&e, a), ToolGate::Ask(_)), "used up");
    // An expired grant counts for nothing.
    let nonce = write_terminal_grant(&e.data, &grant_request(&names, false, None)).unwrap();
    let p = grant_path(&e.data);
    let mut g: Value = serde_json::from_slice(&std::fs::read(&p).unwrap()).unwrap();
    g["expires"] = json!(1);
    std::fs::write(&p, g.to_string()).unwrap();
    assert!(matches!(gate(&e, json!({"names": ["phone"], "terminalGrant": nonce})), ToolGate::Ask(_)));
    assert!(!p.exists());
    done(e, tmp);
}
