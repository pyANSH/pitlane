use super::*;
use crate::authority::{Caller, with_caller};
use crate::engine::AddOpts;
use crate::ext::envplus::profiles::Probe;
use std::path::PathBuf;
use std::sync::Arc;

/// Readiness as tests want it: Docker there.
struct Fake;
impl Probe for Fake {
    fn docker(&self) -> Option<bool> {
        Some(true)
    }
}

fn proj(id: &str, path: &str, group: Option<&str>) -> Project {
    Project {
        id: id.into(),
        name: id.into(),
        path: path.into(),
        stack: "python".into(),
        stacks: vec![],
        kind: "app".into(),
        group_id: group.map(String::from),
        run_env: "dev".into(),
        folder: "personal".into(),
        created_at: 0,
    }
}

/// `storefront` (the outer folder) holding `shop-api` and `shop-web` (grouped as `storefront`), and `solo` elsewhere. Each
/// project has one app, `app`.
fn family(tag: &str) -> (Engine, PathBuf) {
    let tmp = std::env::temp_dir().join(format!("forge-family-{tag}-{}", crate::vault::random_hex(4)));
    let mut e = Engine::open(tmp.join("d")).unwrap();
    e.probe = Arc::new(Fake);
    for (dir, id) in [("storefront", "storefront"), ("storefront/shop-api", "shop-api"), ("storefront/apps/shop-web", "shop-web"), ("solo", "solo")] {
        let d = tmp.join(dir);
        std::fs::create_dir_all(&d).unwrap();
        let p = e.add_project_with(&d.to_string_lossy(), AddOpts { group: None, index: false }).unwrap();
        assert_eq!(p.id, id);
        for s in e.store.services(Some(id)) {
            e.store.delete_service(&s.id).unwrap();
        }
        with_caller(Caller::Window, || e.add_service(id, "app", "sleep 30", ".", None).unwrap());
    }
    e.create_group("storefront", &["shop-api".into(), "shop-web".into()]).unwrap();
    (e, tmp)
}

fn done(e: Engine, tmp: PathBuf) {
    e.shutdown();
    let _ = std::fs::remove_dir_all(tmp);
}

fn svc(e: &Engine, pid: &str) -> String {
    e.store.services(Some(pid))[0].id.clone()
}

fn run_env(e: &Engine, pid: &str) -> String {
    e.project(pid).unwrap().run_env
}

#[test]
fn a_folder_holds_another_at_any_depth_but_never_itself_or_a_sibling() {
    assert!(contains("/w/storefront", "/w/storefront/api"));
    assert!(contains("/w/storefront/", "/w/storefront/apps/deep/web"));
    assert!(contains("C:\\w\\storefront", "C:\\w\\storefront\\api"));
    assert!(!contains("/w/storefront", "/w/storefront"));
    assert!(!contains("/w/storefront", "/w/storefront2/api"));
    assert!(!contains("/w/storefront/api", "/w/storefront"));
}

#[test]
fn the_automatic_parent_is_the_only_project_outside_every_group_that_holds_every_member() {
    let members = [proj("api", "/w/storefront/api", Some("g")), proj("web", "/w/storefront/apps/web", Some("g"))];
    let storefront = proj("storefront", "/w/storefront", None);
    let mut all: Vec<Project> = members.to_vec();
    all.push(storefront.clone());
    all.push(proj("other", "/w/other", None));
    assert_eq!(auto_parent(&members, &all, &[]), Some("storefront".into()));
    // Taken as another group's parent: not this one's.
    assert_eq!(auto_parent(&members, &all, &["storefront".into()]), None);
    // Two folders hold them all: no guess.
    let mut two = all.clone();
    two.push(proj("w", "/w", None));
    assert_eq!(auto_parent(&members, &two, &[]), None);
    // A project of another group never is the parent; a member never is.
    let mut grouped = members.to_vec();
    grouped.push(proj("storefront", "/w/storefront", Some("other-group")));
    assert_eq!(auto_parent(&members, &grouped, &[]), None);
    // One member outside the folder: none.
    let spread = [proj("api", "/w/storefront/api", Some("g")), proj("web", "/x/web", Some("g"))];
    assert_eq!(auto_parent(&spread, &all, &[]), None);
    assert_eq!(auto_parent(&[], &all, &[]), None);
}

#[test]
fn the_parent_is_found_and_the_persons_choice_stays() {
    let (e, tmp) = family("parent");
    let g = group(&e, "storefront").unwrap();
    assert_eq!(g.parent.as_deref(), Some("storefront"));
    let v = groups_view(&e);
    assert_eq!(v[0]["members"], json!(["storefront", "shop-api", "shop-web"]), "parent first: {v:?}");
    assert_eq!(v[0]["children"], json!(["shop-api", "shop-web"]));
    assert_eq!(v[0]["place"], "dev");
    assert_eq!(parent_of(&e, "storefront").map(|g| g.id), Some("storefront".into()));
    assert_eq!(key_group(&e, &e.project("solo").unwrap()), None);
    // The person says "no parent": the rule leaves it alone from then on.
    update_group(&e, "storefront", &json!({"parent": null, "name": "Storefront"})).unwrap();
    detect_parents(&e);
    let g = group(&e, "storefront").unwrap();
    assert_eq!((g.parent, g.name.as_str()), (None, "Storefront"));
    // A member can't be the parent; a project outside every group can.
    assert!(update_group(&e, "storefront", &json!({"parent": "shop-api"})).unwrap_err().contains("is in a group"));
    update_group(&e, "storefront", &json!({"parent": "solo"})).unwrap();
    assert_eq!(group(&e, "storefront").unwrap().parent.as_deref(), Some("solo"));
    // The parent joining the group stops being its parent.
    e.store.update_project_field("solo", "group_id", Some("storefront")).unwrap();
    assert_eq!(group(&e, "storefront").unwrap().parent, None);
    done(e, tmp);
}

#[test]
fn family_keys_reach_the_parent_and_a_childs_own_value_wins() {
    let (e, tmp) = family("keys");
    for (k, v) in [("SHARED", "family"), ("MODE", "family")] {
        e.vault.set("group:storefront", "dev", k, v).unwrap();
    }
    e.vault.set("project:shop-api", "dev", "MODE", "child").unwrap();
    e.vault.set("project:storefront", "dev", "OWN", "parent").unwrap();
    e.vault.set("project:solo", "dev", "OWN", "solo").unwrap();
    let api = layers::layered_values(&e, &e.project("shop-api").unwrap(), &svc(&e, "shop-api"), "dev").unwrap();
    assert_eq!((api["SHARED"].as_str(), api["MODE"].as_str()), ("family", "child"), "the child's own value wins");
    let parent = layers::layered_values(&e, &e.project("storefront").unwrap(), &svc(&e, "storefront"), "dev").unwrap();
    assert_eq!((parent["SHARED"].as_str(), parent["MODE"].as_str(), parent["OWN"].as_str()), ("family", "family", "parent"));
    // An app's own value wins over its project's and the family's.
    e.vault.set(&format!("service:{}", svc(&e, "storefront")), "dev", "MODE", "app").unwrap();
    let parent = layers::layered_values(&e, &e.project("storefront").unwrap(), &svc(&e, "storefront"), "dev").unwrap();
    assert_eq!(parent["MODE"], "app");
    // What an app's process gets (env_for) has them too.
    let s = e.store.services(Some("storefront")).remove(0);
    let env = e.env_for(&e.project("storefront").unwrap(), &s, "dev").unwrap();
    assert_eq!((env["SHARED"].as_str(), env["MODE"].as_str()), ("family", "app"));
    // The parent's layers list the family's; a project without a group: unchanged.
    let layers_of = |pid: &str| layers::project_layers(&e, &e.project(pid).unwrap()).iter().map(|l| l.owner()).collect::<Vec<_>>();
    assert!(layers_of("storefront").contains(&"group:storefront".to_string()));
    let solo = layers::layered_values(&e, &e.project("solo").unwrap(), &svc(&e, "solo"), "dev").unwrap();
    assert_eq!(solo.keys().collect::<Vec<_>>(), ["OWN"]);
    assert!(!layers_of("solo").iter().any(|o| o.starts_with("group:")));
    assert!(layers::Layer::parse(&e, &e.project("solo").unwrap(), Some("group")).is_err());
    assert_eq!(layers::Layer::parse(&e, &e.project("storefront").unwrap(), Some("group")).unwrap(), layers::Layer::Group("storefront".into()));
    done(e, tmp);
}

#[test]
fn family_places_are_added_renamed_filled_and_deleted_in_every_member() {
    let (e, tmp) = family("places");
    let g = group(&e, "storefront").unwrap();
    let r = with_caller(Caller::Window, || add_place(&e, &g, "Local 2", Some("local"), None)).unwrap();
    assert_eq!((r["slug"].as_str(), r["added"].as_array().map(|a| a.len())), (Some("local-2"), Some(3)), "{r}");
    for pid in ["storefront", "shop-api", "shop-web"] {
        assert!(has_place(&e, &e.project(pid).unwrap(), "local-2"), "{pid}");
        assert_eq!(profiles::safety(&e, pid, "local-2"), Safety::Local);
    }
    assert!(!has_place(&e, &e.project("solo").unwrap(), "local-2"), "outside the family: untouched");
    // A place only one member has: the rest are listed, and Fill adds it there.
    layers::add_environment(&e, &e.project("shop-api").unwrap(), "KG 1", None, None, None).unwrap();
    with_caller(Caller::Window, || profiles::set(&e, &e.project("shop-api").unwrap(), "kg-1", &json!({"safety": "shared"}), true)).unwrap();
    let v = places(&e, &g);
    let kg = v["places"].as_array().unwrap().iter().find(|x| x["slug"] == "kg-1").unwrap().clone();
    assert_eq!((kg["has"].clone(), kg["missing"].clone(), kg["safety"].clone()), (json!(["shop-api"]), json!(["storefront", "shop-web"]), json!("shared")), "{v}");
    assert_eq!(v["places"][0]["slug"], "dev");
    // An agent can't fill it as shared (less than a new place's default): nothing is added.
    assert!(with_caller(Caller::agent(), || fill_place(&e, &g, "KG 1")).unwrap_err().contains("only the person"));
    assert!(!has_place(&e, &e.project("storefront").unwrap(), "kg-1"));
    let r = with_caller(Caller::Window, || fill_place(&e, &g, "KG 1")).unwrap();
    assert_eq!(r["added"], json!(["storefront", "shop-web"]));
    assert_eq!(profiles::safety(&e, "shop-web", "kg-1"), Safety::Shared, "the same safety");
    assert_eq!(layers::env_name(&e, &e.project("storefront").unwrap(), "kg-1"), "KG 1", "the same name");
    // Rename everywhere.
    rename_place(&e, &g, "kg-1", "KG One").unwrap();
    for pid in ["storefront", "shop-api", "shop-web"] {
        assert_eq!(layers::env_name(&e, &e.project(pid).unwrap(), "kg-1"), "KG One");
    }
    // Delete: not dev, not where the family runs, only with the name typed.
    assert!(delete_place(&e, &g, "dev", "dev").unwrap_err().contains("dev stays"));
    assert!(delete_place(&e, &g, "kg-1", "nope").unwrap_err().contains("type the place's name"));
    e.store.update_project_field("shop-web", "run_env", Some("kg-1")).unwrap();
    assert!(delete_place(&e, &g, "kg-1", "KG One").unwrap_err().contains("shop-web runs in KG One"));
    assert_eq!(places(&e, &g)["place"], "mixed", "members in different places");
    e.store.update_project_field("shop-web", "run_env", Some("dev")).unwrap();
    let r = delete_place(&e, &g, "kg-1", "kg one").unwrap();
    assert_eq!(r["removedFrom"].as_array().map(|a| a.len()), Some(3), "{r}");
    assert!(!places(&e, &g)["places"].as_array().unwrap().iter().any(|x| x["slug"] == "kg-1"));
    // A name too close to another place in one member: nothing is added anywhere.
    layers::add_environment(&e, &e.project("shop-web").unwrap(), "Test Box", Some("kg"), None, None).unwrap();
    let err = add_place(&e, &g, "Test Box", None, None).unwrap_err();
    assert!(err.contains("too close") && err.contains("shop-web"), "{err}");
    assert!(!has_place(&e, &e.project("storefront").unwrap(), "test-box"), "nothing was added");
    done(e, tmp);
}

#[test]
fn a_blocked_member_moves_nothing_and_a_switch_moves_every_member() {
    let (e, tmp) = family("switch");
    let g = group(&e, "storefront").unwrap();
    with_caller(Caller::Window, || add_place(&e, &g, "Local 2", Some("local"), None)).unwrap();
    // A place one member lacks blocks.
    layers::add_environment(&e, &e.project("shop-api").unwrap(), "Solo place", None, None, None).unwrap();
    let r = switch(&e, &g, "solo-place", StartOpts::default()).unwrap();
    assert_eq!(r["switched"], json!([]), "{r}");
    let kinds: Vec<(&str, &str)> = r["blocked"].as_array().unwrap().iter().map(|b| (b["project"].as_str().unwrap(), b["kind"].as_str().unwrap())).collect();
    assert_eq!(kinds, [("storefront", "missing"), ("shop-web", "missing")]);
    // force goes through; stopped members only change where they will run.
    let r = switch(&e, &g, "Local 2", StartOpts { force: true, ..Default::default() }).unwrap();
    assert_eq!(r["switched"], json!(["storefront", "shop-api", "shop-web"]), "{r}");
    assert_eq!(r["selected"], r["switched"]);
    assert_eq!((r["place"].as_str(), r["blocked"].as_array().map(|a| a.len())), (Some("local-2"), Some(0)));
    for pid in ["storefront", "shop-api", "shop-web"] {
        assert!(!e.any_running(pid), "{pid} wasn't started");
    }
    assert_eq!(run_env(&e, "solo"), "dev", "outside the family: untouched");
    // Again: every member is there already.
    let r = switch(&e, &g, "local-2", StartOpts::default()).unwrap();
    assert_eq!((r["switched"].clone(), r["already"].as_array().map(|a| a.len())), (json!([]), Some(3)));
    done(e, tmp);
}

#[test]
fn production_needs_the_windows_confirm() {
    let (e, tmp) = family("prod");
    let g = group(&e, "storefront").unwrap();
    for pid in ["storefront", "shop-api", "shop-web"] {
        profiles::pin_safety(&e, pid, "prod", Safety::Production).unwrap();
    }
    let m = with_caller(Caller::agent(), || switch(&e, &g, "prod", StartOpts { confirm: true, ..Default::default() })).unwrap_err();
    assert!(m.contains("window"), "{m}");
    let m = with_caller(Caller::Window, || switch(&e, &g, "prod", StartOpts::default())).unwrap_err();
    assert!(m.contains("confirm") || m.contains("window"), "{m}");
    assert_eq!(run_env(&e, "storefront"), "dev");
    let r = with_caller(Caller::Window, || switch(&e, &g, "prod", StartOpts { confirm: true, force: true, ..Default::default() })).unwrap();
    assert_eq!(r["place"], "prod", "{r}");
    done(e, tmp);
}

#[test]
fn agent_tools_switch_and_read_the_family_and_leave_rename_and_delete_to_the_person() {
    let (e, tmp) = family("mcp");
    with_caller(Caller::Window, || add_place(&e, &group(&e, "storefront").unwrap(), "Local 2", Some("local"), None)).unwrap();
    let call = |n: &str, a: Value| with_caller(Caller::agent(), || crate::mcp::call(&e, n, &a));
    let r = call("group_places", json!({"groupId": "storefront"})).unwrap();
    assert_eq!(r["members"], json!(["storefront", "shop-api", "shop-web"]), "{r}");
    let r = call("group_places", json!({"groupId": "storefront", "action": "add", "name": "Local 3"})).unwrap();
    assert_eq!(r["slug"], "local-3", "{r}");
    assert!(call("group_places", json!({"groupId": "storefront", "action": "delete", "place": "local-3"})).unwrap_err().contains("the person's"));
    let r = call("switch_environment", json!({"groupId": "storefront", "environment": "local-2"})).unwrap();
    assert_eq!(r["place"], "local-2", "{r}");
    let list = call("list_projects", json!({})).unwrap();
    let storefront = list.as_array().unwrap().iter().find(|p| p["id"] == "storefront").unwrap();
    assert_eq!((storefront["parentOf"].as_str(), storefront["group"].clone()), (Some("storefront"), Value::Null));
    let api = list.as_array().unwrap().iter().find(|p| p["id"] == "shop-api").unwrap();
    assert_eq!((api["group"].as_str(), api["parentOf"].clone()), (Some("storefront"), Value::Null));
    let groups = call("list_groups", json!({})).unwrap();
    assert_eq!((groups[0]["parent"].as_str(), groups[0]["projects"].clone()), (Some("storefront"), json!(["shop-api", "shop-web"])));
    done(e, tmp);
}
