use super::*;
use crate::ext::envplus::route;
use tiny_http::Method;

const SECRET: &str = "supersecretvalue1";
const PEM_LINE: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7";
const IN_COMMENT: &str = "sk-ant-api03-commentsecretXYZ";

/// A project `shop` with a root service (app) and one in apps/api (api).
fn engine() -> (Engine, PathBuf, Project) {
    let tmp = std::env::temp_dir().join(format!("forge-envfiles-{}", crate::vault::random_hex(4)));
    let proj = tmp.join("shop");
    std::fs::create_dir_all(proj.join("apps/api")).unwrap();
    std::fs::write(proj.join("package.json"), r#"{"scripts":{"dev":"node x.js"}}"#).unwrap();
    let e = Engine::open(tmp.join("data")).unwrap();
    let p = e.add_project(&proj.to_string_lossy()).unwrap();
    e.add_service(&p.id, "api", "node server.js", "apps/api", Some(4100)).unwrap();
    (e, tmp, p)
}

fn opts() -> MoveOpts {
    MoveOpts { conflicts: Conflicts::KeepForge, gitignore: true, source: "you" }
}

fn req(rel: &str) -> MoveReq {
    MoveReq { rel: rel.into(), ..Default::default() }
}

fn api_file() -> Vec<u8> {
    format!("# api settings\r\nexport API_KEY={SECRET}\r\n\r\n# old key {IN_COMMENT}\r\nTLS_KEY=\"-----BEGIN PRIVATE KEY-----\r\n{PEM_LINE}\r\n-----END PRIVATE KEY-----\"\r\nAPI_URL=http://a\r\nAPI_URL=http://b").into_bytes()
}

fn row<'a>(rows: &'a [Value], f: &str) -> &'a Value {
    rows.iter().find(|r| r["file"] == f).unwrap_or_else(|| panic!("no row {f}: {rows:?}"))
}

#[test]
fn paths_are_checked() {
    let (_e, tmp, p) = engine();
    let root = Path::new(&p.path);
    for bad in [
        "../x", "/etc/passwd", "C:\\x", "C:/x", "a/./b", "a//b", ".env:ads", "CON", "con.txt", "apps/nul", "x.", "x ", "a\\b", "", "COM0", "lpt0.env", "com\u{b9}", "LPT\u{b3}.txt", "CONIN$", "conout$.env", "a<b", "a>b", "a\"b", "a|b", "a?b", "a*b", "a\tb", ".env\u{1}",
    ] {
        assert!(safe_path(root, bad).is_err(), "{bad:?} must be refused");
    }
    assert!(safe_path(root, "apps/api/.env").is_ok());
    assert!(safe_path(root, "com10/.env").is_ok() && safe_path(root, "console/.env").is_ok(), "only the device names themselves");
    assert!(safe_path(root, "new/folder/.env").is_ok(), "folders that don't exist yet are fine");
    #[cfg(unix)]
    {
        let outside = tmp.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        assert!(safe_path(root, "linked/.env").is_err(), "a folder link out of the project");
        // A file link is reported as a link and never moved.
        std::fs::write(root.join(".env"), "A=1\n").unwrap();
        std::os::unix::fs::symlink("../../.env", root.join("apps/api/.env.local")).unwrap();
        let files = disk_files(root);
        assert!(files.contains(&("apps/api/.env.local".into(), OnDisk::Link("../../.env".into()))));
        assert!(!files.iter().any(|f| f.0.starts_with("linked/")), "links to folders aren't followed");
    }
    assert!(!is_env_name(".envrc") && is_env_name(".env.local") && !is_env_name(".env.example"));
    assert_eq!(resolve_link("apps/web/.env", "../../.env").as_deref(), Some(".env"));
    assert_eq!(resolve_link(".env", "../x/.env"), None);
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn sections_and_environments() {
    let (e, tmp, p) = engine();
    let s = |rel: &str| {
        let (l, env) = suggest_target(&e, &p, rel);
        (l.key(), env)
    };
    assert_eq!(s("apps/api/.env"), ("service:api".into(), Some("dev".into())));
    assert_eq!(s("apps/api/src/.env.production"), ("service:api".into(), Some("prod".into())));
    assert_eq!(s(".env"), ("project".into(), Some("dev".into())), "root files: every service reads them");
    assert_eq!(s("tools/.env"), ("project".into(), Some("dev".into())), "a folder no service owns");
    assert_eq!(s(".env.staging.local"), ("project".into(), Some("staging".into())));
    assert_eq!(s(".env.test").1, None, "kept, not imported");
    assert_eq!(s(".env.whatever").1, None);
    assert!(precedence(".env") < precedence(".env.development") && precedence(".env.development") < precedence(".env.local") && precedence(".env.local") < precedence(".env.development.local"));
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn move_and_put_back_byte_exact() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    let original = api_file();
    let path = root.join("apps/api/.env");
    std::fs::write(&path, &original).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    }
    let plan = move_plan(&e, &p, &[req("apps/api/.env")]);
    assert_eq!(plan["files"][0]["layer"], "service:api");
    assert_eq!(plan["files"][0]["dups"], json!(["API_URL"]));
    assert_eq!(plan["files"][0]["multiline"], 1);
    let r = move_files(&e, &p, &[req("apps/api/.env")], &opts());
    assert_eq!(r["files"][0]["moved"], true, "{r}");
    assert!(!path.exists(), "the file left the folder");
    // Values in the service's section, the last duplicate winning, the PEM key in one piece.
    let vals = e.vault.values("service:shop:api", "dev").unwrap();
    assert_eq!(vals["API_KEY"], SECRET);
    assert_eq!(vals["API_URL"], "http://b");
    assert!(vals["TLS_KEY"].contains(PEM_LINE) && !vals["TLS_KEY"].contains('\r'));
    // One version of the section's history for the whole file.
    let l = Layer::parse(&e, &p, Some("service:api")).unwrap();
    assert_eq!(layers::list_versions(&e, &l, "dev")["versions"][0]["reason"], "moved apps/api/.env into the vault");
    let rows = scan(&e, &p);
    assert_eq!(row(&rows, "apps/api/.env")["state"], "vault");
    assert!(row(&rows, "apps/api/.env")["undo"].is_string());
    assert_eq!(only_in_vault(&e, &p.id), vec!["apps/api/.env"]);
    // Put back as it was: the same bytes (CRLF, no final newline, comments), the mode too.
    let plan = restore_plan(&e, &p, "apps/api/.env", None, false, false).unwrap();
    assert_eq!(plan["target"], "free");
    restore(&e, &p, "apps/api/.env", None, false, false, Existing::Refuse, None).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), original);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
    }
    assert_eq!(row(&scan(&e, &p), "apps/api/.env")["state"], "both-same");
    assert!(only_in_vault(&e, &p.id).is_empty());
    // A second identical move adds no version.
    move_files(&e, &p, &[req("apps/api/.env")], &opts());
    assert_eq!(versions(&e, &p, "apps/api/.env").unwrap()["versions"].as_array().unwrap().len(), 1);
    // With today's values: only that value differs, comments and order stay.
    layers::set_value(&e, &l, "dev", "API_URL", "http://new").unwrap();
    let plan = restore_plan(&e, &p, "apps/api/.env", None, true, false).unwrap();
    assert_eq!(plan["since"]["changed"], json!(["API_URL"]));
    restore(&e, &p, "apps/api/.env", None, true, false, Existing::Refuse, None).unwrap();
    let back = std::fs::read(&path).unwrap();
    let want = String::from_utf8(original.clone()).unwrap().replace("API_URL=http://b", "API_URL=http://new");
    assert_eq!(String::from_utf8(back).unwrap(), want);
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn existing_files_are_never_overwritten_silently() {
    let (e, tmp, p) = engine();
    let path = PathBuf::from(&p.path).join(".env");
    std::fs::write(&path, "A=1\n# note\n").unwrap();
    move_files(&e, &p, &[req(".env")], &opts());
    std::fs::write(&path, "A=2\n").unwrap();
    let plan = restore_plan(&e, &p, ".env", None, false, false).unwrap();
    assert_eq!(plan["target"], "different");
    assert_eq!(plan["lines"][0], json!({"op": "chg", "kind": "entry", "name": "A", "note": "value differs"}));
    assert_eq!(plan["lines"][1]["op"], "add");
    let fp = plan["fp"].as_str().unwrap().to_string();
    // Refuse: 409 and the file untouched.
    let r = restore(&e, &p, ".env", None, false, false, Existing::Refuse, None);
    assert_eq!(r.unwrap_err().0, 409);
    assert_eq!(std::fs::read(&path).unwrap(), b"A=2\n");
    // It changed since the look: 409.
    let r = restore(&e, &p, ".env", None, false, false, Existing::Replace, Some("0000"));
    assert_eq!(r.unwrap_err().0, 409);
    // Side by side.
    let r = restore(&e, &p, ".env", None, false, false, Existing::SideBySide, Some(&fp)).unwrap();
    assert_eq!(r["path"], ".env.forge-restored");
    assert_eq!(std::fs::read(path.with_file_name(".env.forge-restored")).unwrap(), b"A=1\n# note\n");
    // Replace: the file there is kept as a version first.
    restore(&e, &p, ".env", Some(1), false, false, Existing::Replace, Some(&fp)).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"A=1\n# note\n");
    let v = versions(&e, &p, ".env").unwrap();
    assert_eq!(v["versions"][0]["reason"], "kept before replace");
    restore(&e, &p, ".env", Some(2), false, false, Existing::Replace, None).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"A=2\n", "the replaced file can come back");
    // Same bytes there: nothing written.
    assert_eq!(restore(&e, &p, ".env", Some(2), false, false, Existing::Refuse, None).unwrap()["same"], true);
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn conflicts_precedence_and_undo() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    let l = Layer::Project(p.id.clone());
    layers::set_value(&e, &l, "dev", "SHARED", "forge-value").unwrap();
    std::fs::write(root.join(".env"), "SHARED=file-value\nX=from-env\nONLY=1\n").unwrap();
    std::fs::write(root.join(".env.local"), "X=from-local\n").unwrap();
    // Keep Forge's (the default), the nearer file wins.
    let r = move_files(&e, &p, &reqs_from(&e, &p, &json!("all")), &opts());
    assert_eq!(r["files"].as_array().unwrap().len(), 2, "{r}");
    let vals = e.vault.values("project:shop", "dev").unwrap();
    assert_eq!(vals["SHARED"], "forge-value", "Forge's value kept");
    assert_eq!(vals["X"], "from-local", ".env.local wins over .env");
    let env_row = r["files"].as_array().unwrap().iter().find(|f| f["file"] == ".env").unwrap().clone();
    assert_eq!(env_row["kept"], json!(["SHARED"]));
    // Its blob still holds the file's value: agents' logs hide it too.
    assert!(crate::redact::known_secrets(&e).iter().any(|(_, v)| v == "file-value"));
    // Undo: files back, values as they were (added ones gone, kept one untouched).
    let op = r["op"].as_str().unwrap().to_string();
    let u = undo_move(&e, &op).unwrap();
    assert_eq!(u["restored"].as_array().unwrap().len(), 2);
    assert_eq!(std::fs::read_to_string(root.join(".env.local")).unwrap(), "X=from-local\n");
    let vals = e.vault.values("project:shop", "dev").unwrap();
    assert_eq!(vals.get("SHARED").map(String::as_str), Some("forge-value"));
    assert!(!vals.contains_key("X") && !vals.contains_key("ONLY"));
    // Use the file's: replaces, and Undo puts Forge's back. A file made again meanwhile is left alone.
    let r = move_files(&e, &p, &[req(".env")], &MoveOpts { conflicts: Conflicts::UseFile, ..opts() });
    assert_eq!(e.vault.values("project:shop", "dev").unwrap()["SHARED"], "file-value");
    assert_eq!(r["files"][0]["used"], json!(["SHARED"]));
    std::fs::write(root.join(".env"), "NEW=1\n").unwrap();
    let u = undo_move(&e, r["op"].as_str().unwrap()).unwrap();
    assert_eq!(u["left"][0]["file"], ".env");
    assert_eq!(std::fs::read_to_string(root.join(".env")).unwrap(), "NEW=1\n");
    assert_eq!(e.vault.values("project:shop", "dev").unwrap()["SHARED"], "forge-value");
    // A test environment file: kept in the vault, values not imported.
    std::fs::write(root.join(".env.test"), "T=1\n").unwrap();
    let r = move_files(&e, &p, &[req(".env.test")], &opts());
    assert_eq!(r["files"][0]["moved"], true);
    assert!(r["files"][0]["warnings"].as_array().unwrap().contains(&json!("notImported")));
    assert!(e.vault.values("project:shop", "test").unwrap_or_default().is_empty());
    assert_eq!(restore_plan(&e, &p, ".env.test", None, true, false).unwrap_err().0, 400, "no merged put-back without values");
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn safety_limits() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    std::fs::write(root.join(".env"), vec![b'A'; (MAX_SIZE + 1) as usize]).unwrap();
    std::fs::write(root.join(".env.vault"), "DOTENV_VAULT=x\n").unwrap();
    let r = move_files(&e, &p, &[req(".env"), req(".env.vault"), req("../x/.env")], &opts());
    assert!(r["files"].as_array().unwrap().iter().all(|f| f["moved"] == false), "{r}");
    assert!(root.join(".env").exists() && root.join(".env.vault").exists());
    assert!(r.to_string().contains("too big"));
    // A failed write leaves no temp file behind (rename onto a folder fails).
    let target = root.join("dir.env");
    std::fs::create_dir_all(target.join("inside")).unwrap();
    assert!(write_atomic(&target, b"A=1\n", None).is_err());
    let left: Vec<String> = std::fs::read_dir(&root).unwrap().flatten().map(|f| f.file_name().to_string_lossy().into_owned()).filter(|n| n.contains("forge-tmp")).collect();
    assert!(left.is_empty(), "{left:?}");
    // Leftovers of an interrupted put-back are swept by a scan; a put-back writing right now keeps its temp file.
    let old = root.join("..env.forge-tmp-0123456789ab");
    std::fs::write(&old, "A=1\n").unwrap();
    std::fs::File::options().write(true).open(&old).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(120)).unwrap();
    std::fs::write(root.join("..env.forge-tmp-ba9876543210"), "A=1\n").unwrap();
    disk_files(&root);
    assert!(!old.exists(), "a leftover goes");
    assert!(root.join("..env.forge-tmp-ba9876543210").exists(), "a fresh one stays");
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn git_states_and_gitignore() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    let git = |args: &[&str]| crate::ext::git::git(&root, args, 20).unwrap();
    if !git(&["init", "-q"]).ok() {
        return; // no git here
    }
    git(&["config", "core.autocrlf", "false"]);
    std::fs::write(root.join(".env"), "A=1\n").unwrap();
    std::fs::write(root.join(".env.local"), "B=1\n").unwrap();
    std::fs::write(root.join("apps/api/.env"), "C=1\n").unwrap();
    std::fs::write(root.join(".gitignore"), "node_modules\n.env.local\n").unwrap();
    git(&["add", "-f", ".env"]);
    let st = git_states(&root, &[".env".into(), ".env.local".into(), "apps/api/.env".into()]);
    assert_eq!((st[".env"], st[".env.local"], st["apps/api/.env"]), ("tracked", "ignored", "untracked"));
    let r = move_files(&e, &p, &[req("apps/api/.env")], &opts());
    let gi = std::fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(gi.ends_with("# Kept in Forge's vault\n/apps/api/.env\n"), "{gi}");
    assert_eq!(ensure_ignored(&root, "apps/api/.env").unwrap(), None, "added once");
    undo_move(&e, r["op"].as_str().unwrap()).unwrap();
    assert_eq!(std::fs::read_to_string(root.join(".gitignore")).unwrap(), "node_modules\n.env.local\n");
    let rows = scan(&e, &p);
    assert_eq!(row(&rows, ".env")["git"], "tracked");
    assert!(row(&rows, ".env")["warnings"].as_array().unwrap().contains(&json!("tracked")));
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn versions_forget_and_project_removal() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    for i in 0..11 {
        std::fs::write(root.join(".env"), format!("A={i}\n")).unwrap();
        move_files(&e, &p, &[req(".env")], &opts());
    }
    let v = versions(&e, &p, ".env").unwrap();
    let vs = v["versions"].as_array().unwrap();
    assert_eq!(vs.len(), 10, "the last 10 kept");
    assert_eq!(vs[0]["n"], 11);
    assert_eq!(vs[0]["reason"], "moved again");
    assert!(vs.iter().all(|x| x["opens"] == true));
    // Only in the vault: removing the project is refused, then kept or put back.
    assert_eq!(e.remove_project_with(&p.id, false, crate::engine::EnvFiles::Refuse).unwrap_err().0, 409);
    assert!(e.remove_project(&p.id, false).is_err());
    assert!(e.store.project(&p.id).is_some());
    assert_eq!(forget(&e, &p, ".env", false).unwrap_err().0, 409, "the only copy");
    e.remove_project_with(&p.id, false, crate::engine::EnvFiles::Keep).unwrap();
    let orphans = orphans(&e);
    assert_eq!(orphans.len(), 1);
    assert_eq!(orphans[0]["file"], ".env");
    // Re-adding the folder relinks the copy.
    let p2 = e.add_project(&p.path).unwrap();
    assert_eq!(row(&scan(&e, &p2), ".env")["state"], "vault");
    assert!(self::orphans(&e).is_empty());
    restore(&e, &p2, ".env", None, false, false, Existing::Refuse, None).unwrap();
    assert_eq!(std::fs::read_to_string(root.join(".env")).unwrap(), "A=10\n");
    // Remove with "put them back": files written first.
    std::fs::remove_file(root.join(".env")).unwrap();
    e.remove_project_with(&p2.id, false, crate::engine::EnvFiles::Restore).unwrap();
    assert_eq!(std::fs::read_to_string(root.join(".env")).unwrap(), "A=10\n");
    let _ = std::fs::remove_dir_all(tmp);
}

#[test]
fn import_values_nested_and_kept() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    std::fs::write(root.join(".env"), "A=1\nB=2\n").unwrap();
    std::fs::write(root.join(".envrc"), "export SHOULD_NOT=1\n").unwrap();
    std::fs::write(root.join("apps/api/.env"), "C=3\n").unwrap();
    e.vault.set("project:shop", "dev", "A", "kept").unwrap();
    let r = import_values(&e, &p, None, None, None).unwrap();
    assert_eq!(r["imported"], json!(["B", "C"]));
    assert_eq!(r["kept"], json!(["A"]));
    assert_eq!(e.vault.values("service:shop:api", "dev").unwrap()["C"], "3");
    assert!(root.join(".env").exists(), "import leaves the files");
    let _ = std::fs::remove_dir_all(tmp);
}

/// Every place an agent or a log could look: names only.
#[test]
fn no_values_anywhere() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    std::fs::write(root.join("apps/api/.env"), api_file()).unwrap();
    std::fs::write(root.join(".env"), format!("ROOT_TOKEN={SECRET}x\noops line {SECRET}y\n")).unwrap();
    std::fs::write(root.join(".env.test"), "ONLY_IN_BLOB=blobonlyvalue42\n").unwrap();
    let rpc = |name: &str, args: Value| crate::mcp::handle(&e, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}})).unwrap().to_string();
    let clean = |what: &str, s: &str| {
        for v in [SECRET, PEM_LINE, IN_COMMENT, "blobonlyvalue42"] {
            assert!(!s.contains(v), "{what} leaks {v}: {s}");
        }
    };
    clean("env_files", &rpc("env_files", json!({"projectId": "shop"})));
    let q = BTreeMap::new();
    let call = |m: Method, path: &str, b: Value| {
        let seg: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        match route(&e, &m, &seg, &q, &b).unwrap() {
            Ok(v) => v.to_string(),
            Err((c, m)) => format!("{c} {m}"),
        }
    };
    clean("files", &call(Method::Get, "/api/projects/shop/env/files", json!({})));
    clean("preview", &call(Method::Post, "/api/projects/shop/env/files/move/preview", json!({"files": "all"})));
    let moved = rpc("move_env_files", json!({"projectId": "shop", "files": ["apps/api/.env"]}));
    clean("move_env_files", &moved);
    assert!(moved.contains("API_KEY") && !moved.contains("envmove-"), "names, no op id: {moved}");
    clean("move route", &call(Method::Post, "/api/projects/shop/env/files/move", json!({"files": [".env", ".env.test"]})));
    clean("import_env", &rpc("import_env", json!({"projectId": "shop"})));
    clean("ask", &rpc("request_env_restore", json!({"projectId": "shop", "file": "apps/api/.env", "why": "the tests need it"})));
    assert_eq!(asks(&e).len(), 1);
    // A file there with other values: the diff masks entries and redacts comments.
    std::fs::write(root.join("apps/api/.env"), format!("# old key {IN_COMMENT}\nAPI_KEY=other\n")).unwrap();
    let plan = call(Method::Post, "/api/projects/shop/env/files/restore/preview", json!({"file": "apps/api/.env"}));
    clean("restore preview", &plan);
    assert!(plan.contains("# old key [token]") || plan.contains("# old key ["), "{plan}");
    clean("409", &call(Method::Post, "/api/projects/shop/env/files/restore", json!({"file": "apps/api/.env"})));
    clean("versions", &call(Method::Get, "/api/projects/shop/env/files/versions", json!({"file": "apps/api/.env"})));
    clean("across projects", &call(Method::Get, "/api/env-files", json!({})));
    call(Method::Post, "/api/projects/shop/env/files/restore", json!({"file": "apps/api/.env", "existing": "replace"}));
    assert!(asks(&e).is_empty(), "putting it back answers the ask");
    clean("remove 409", &format!("{:?}", e.remove_project(&p.id, false)));
    // Events and logs.
    let events: Vec<String> = e.store.events(None, 500).into_iter().map(|x| x.summary).collect();
    clean("events", &events.join("\n"));
    assert!(events.iter().any(|x| x.contains("apps/api/.env moved into the vault")));
    if let Ok(rd) = std::fs::read_dir(e.data.join("logs")) {
        for f in rd.flatten() {
            clean("logs", &String::from_utf8_lossy(&std::fs::read(f.path()).unwrap_or_default()));
        }
    }
    // A value only in a vaulted file (never imported): agents' log view hides it.
    e.logs.push("shop", "app", "token is blobonlyvalue42", false);
    let logs = rpc("service_logs", json!({"projectId": "shop", "service": "app"}));
    assert!(!logs.contains("blobonlyvalue42") && logs.contains("[ONLY_IN_BLOB]"), "{logs}");
    // Parse problems carry line numbers only.
    let rows = call(Method::Get, "/api/projects/shop/env/files", json!({}));
    assert!(!rows.contains("oops line"));
    let _ = std::fs::remove_dir_all(tmp);
}

/// Review 2026-11-07 #1: only env files the scan finds can move, from the window or from an agent.
#[test]
fn only_env_files_move() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::write(root.join("src/main.rs"), "KEY=VALUE\nfn main() {}\n").unwrap();
    std::fs::write(root.join(".git/config"), "[core]\n").unwrap();
    std::fs::create_dir_all(root.join("node_modules/x")).unwrap();
    std::fs::write(root.join("node_modules/x/.env"), "N=1\n").unwrap();
    let r = move_files(&e, &p, &[req("src/main.rs"), req("package.json"), req(".git/config"), req("node_modules/x/.env"), req(".env")], &opts());
    let files = r["files"].as_array().unwrap();
    assert!(files.iter().all(|f| f["moved"] == false), "{r}");
    assert!(root.join("src/main.rs").exists() && root.join("package.json").exists() && root.join(".git/config").exists() && root.join("node_modules/x/.env").exists());
    assert!(r.to_string().contains("isn't an env file") && r.to_string().contains("isn't in the folder any more"), "{r}");
    assert!(!r.to_string().contains("os error"), "plain words, no raw OS errors: {r}");
    assert!(!e.vault.values("project:shop", "dev").unwrap_or_default().contains_key("KEY"), "nothing imported");
    assert!(!std::fs::read_to_string(root.join(".gitignore")).unwrap_or_default().contains("main.rs"));
    // An agent's `{file, layer, env}` objects are not taken: only paths.
    std::fs::write(root.join(".env"), "A=1\n").unwrap();
    let rpc = |args: Value| crate::mcp::handle(&e, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "move_env_files", "arguments": args}})).unwrap().to_string();
    let out = rpc(json!({"projectId": "shop", "files": [{"file": ".env", "layer": "project", "env": "prod"}]}));
    assert!(root.join(".env").exists(), "{out}");
    assert!(e.vault.values("project:shop", "prod").unwrap_or_default().is_empty());
    let _ = std::fs::remove_dir_all(tmp);
}

/// Review #2: a project id used again by another folder never sees (or puts back) the first one's files.
#[test]
fn a_reused_id_inherits_nothing() {
    let tmp = std::env::temp_dir().join(format!("forge-envfiles-id-{}", crate::vault::random_hex(4)));
    let (a, b) = (tmp.join("x/api"), tmp.join("y/api"));
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let e = Engine::open(tmp.join("data")).unwrap();
    let pa = e.add_project(&a.to_string_lossy()).unwrap();
    assert_eq!(pa.id, "api");
    std::fs::write(a.join(".env"), "A_SECRET=from-project-a\n").unwrap();
    move_files(&e, &pa, &[req(".env")], &opts());
    e.remove_project_with(&pa.id, false, crate::engine::EnvFiles::Keep).unwrap();
    assert_eq!(orphans(&e)[0]["project"], "api", "shown by the id the person knew");
    let pb = e.add_project(&b.to_string_lossy()).unwrap();
    assert_eq!(pb.id, "api", "the removed project's rows moved aside, so the id is free again");
    assert!(scan(&e, &pb).is_empty(), "and B sees none of A's files");
    std::fs::write(b.join(".env"), "B=1\n").unwrap();
    move_files(&e, &pb, &[req(".env")], &opts());
    assert_eq!(versions(&e, &pb, ".env").unwrap()["versions"][0]["reason"], "moved", "its own file, not a new version of A's");
    assert_eq!(orphans(&e).len(), 1, "A's copy is still listed");
    assert!(e.remove_project(&pb.id, false).is_err(), "B's own file is only in the vault");
    // Rows under B's id from another folder (an older database): fenced off, never B's.
    let pb2 = Project { path: tmp.join("elsewhere").to_string_lossy().into_owned(), ..pb.clone() };
    assert!(rec(&e, &pb2, ".env").is_none());
    // Rows an older build left under a removed project's id: a new project picks another id.
    e.store.with(|c| c.execute("INSERT INTO env_files(project_id, project_path, rel_path, layer, env, created_at, updated_at, uid) VALUES('web', '/old/web', '.env', 'project', 'dev', 1, 1, 'u1')", [])).unwrap();
    std::fs::create_dir_all(tmp.join("z/web")).unwrap();
    assert_eq!(e.add_project(&tmp.join("z/web").to_string_lossy()).unwrap().id, "web-2");
    // Adding A's folder back adopts its copy by path; it still opens (sealed to the file, not the project id).
    let pa2 = e.add_project(&a.to_string_lossy()).unwrap();
    assert_eq!(row(&scan(&e, &pa2), ".env")["state"], "vault");
    restore(&e, &pa2, ".env", None, false, false, Existing::Refuse, None).unwrap();
    assert_eq!(std::fs::read_to_string(a.join(".env")).unwrap(), "A_SECRET=from-project-a\n");
    let _ = std::fs::remove_dir_all(tmp);
}

/// Rows from before per-file ids open under their project id, and get their own id (sealed again) on first use.
#[test]
fn older_rows_get_their_own_id() {
    let (e, tmp, p) = engine();
    let legacy = FileRec { id: 0, project_id: p.id.clone(), project_path: slash(&p.path), rel: ".env".into(), layer: "project".into(), env: "dev".into(), uid: String::new() };
    let sealed = e.vault.sealer().seal_bytes(b"OLD=legacyvalue1\n", &aad_of(&legacy));
    let fp = e.vault.sealer().fingerprint(b"OLD=legacyvalue1\n");
    e.store
        .with(|c| {
            c.execute("INSERT INTO env_files(project_id, project_path, rel_path, layer, env, created_at, updated_at) VALUES(?,?,'.env','project','dev',1,1)", params![p.id, slash(&p.path)])?;
            c.execute("INSERT INTO env_file_versions(file_id, n, reason, sealed, fp, size, created_at) VALUES(last_insert_rowid(), 1, 'moved', ?, ?, 17, 1)", params![sealed, fp])
        })
        .unwrap();
    let r = rec(&e, &p, ".env").unwrap();
    assert!(!r.uid.is_empty());
    restore(&e, &p, ".env", None, false, false, Existing::Refuse, None).unwrap();
    assert_eq!(std::fs::read_to_string(Path::new(&p.path).join(".env")).unwrap(), "OLD=legacyvalue1\n");
    let _ = std::fs::remove_dir_all(tmp);
}

/// Review #4 and #6: "save next to it" never overwrites; a link, a folder or an unreadable file is never "free".
#[test]
fn put_back_never_clobbers() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    std::fs::write(root.join(".env"), "A=1\n").unwrap();
    move_files(&e, &p, &[req(".env")], &opts());
    std::fs::write(root.join(".env"), "A=2\n").unwrap();
    std::fs::write(root.join(".env.forge-restored"), "A=edited by hand\n").unwrap();
    let r = restore(&e, &p, ".env", None, false, false, Existing::SideBySide, None).unwrap();
    assert_eq!(r["path"], ".env.forge-restored-2");
    assert_eq!(std::fs::read_to_string(root.join(".env.forge-restored")).unwrap(), "A=edited by hand\n");
    assert_eq!(std::fs::read_to_string(root.join(".env.forge-restored-2")).unwrap(), "A=1\n");
    std::fs::remove_file(root.join(".env")).unwrap();
    #[cfg(unix)]
    {
        // A dangling link where the file was: not free.
        std::os::unix::fs::symlink("nowhere/.env", root.join(".env")).unwrap();
        assert_eq!(restore_plan(&e, &p, ".env", None, false, false).unwrap_err().0, 409);
        assert_eq!(restore(&e, &p, ".env", None, false, false, Existing::Refuse, None).unwrap_err().0, 409);
        assert!(std::fs::symlink_metadata(root.join(".env")).unwrap().file_type().is_symlink(), "the link is left alone");
        std::fs::remove_file(root.join(".env")).unwrap();
        // A file Forge can't read (root reads anything: then there's nothing to show).
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(root.join(".env"), "MINE=1\n").unwrap();
        std::fs::set_permissions(root.join(".env"), std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(root.join(".env")).is_err() {
            assert_eq!(restore(&e, &p, ".env", None, false, false, Existing::Refuse, None).unwrap_err().0, 409);
            std::fs::set_permissions(root.join(".env"), std::fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(std::fs::read_to_string(root.join(".env")).unwrap(), "MINE=1\n");
        }
        std::fs::remove_file(root.join(".env")).unwrap();
    }
    // The no-clobber writer itself.
    std::fs::write(root.join("taken.env"), "X\n").unwrap();
    assert_eq!(write_new(&root.join("taken.env"), b"Y\n", None).unwrap_err().0, 409);
    assert_eq!(std::fs::read_to_string(root.join("taken.env")).unwrap(), "X\n");
    write_new(&root.join("fresh.env"), b"Z\n", None).unwrap();
    assert_eq!(std::fs::read_to_string(root.join("fresh.env")).unwrap(), "Z\n");
    let left: Vec<String> = std::fs::read_dir(&root).unwrap().flatten().map(|f| f.file_name().to_string_lossy().into_owned()).filter(|n| n.contains("forge-tmp")).collect();
    assert!(left.is_empty(), "{left:?}");
    let _ = std::fs::remove_dir_all(tmp);
}

/// Review #10: Undo never drops values when the file can't come back.
#[test]
fn undo_keeps_values_when_the_file_cant_come_back() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    std::fs::write(root.join(".env"), "KEEP_ME=value-in-forge\n").unwrap();
    let r = move_files(&e, &p, &[req(".env")], &opts());
    forget(&e, &p, ".env", true).unwrap();
    let u = undo_move(&e, r["op"].as_str().unwrap()).unwrap();
    assert_eq!(u["left"][0]["file"], ".env", "{u}");
    assert!(u["restored"].as_array().unwrap().is_empty());
    assert_eq!(e.vault.values("project:shop", "dev").unwrap()["KEEP_ME"], "value-in-forge", "values stay in Forge");
    let _ = std::fs::remove_dir_all(tmp);
}

/// Review #7 and #8: older versions and each line of a multi-line value are hidden; a commented-out entry in the
/// diff shows its name only.
#[test]
fn every_version_and_line_is_hidden() {
    let (e, tmp, p) = engine();
    let root = PathBuf::from(&p.path);
    std::fs::write(root.join(".env.test"), "T=olderversion111\n").unwrap();
    move_files(&e, &p, &[req(".env.test")], &opts());
    std::fs::write(root.join(".env.test"), "T=newerversion222\n").unwrap();
    move_files(&e, &p, &[req(".env.test")], &opts());
    let known = crate::redact::known_secrets(&e);
    assert!(known.iter().any(|(_, v)| v == "olderversion111") && known.iter().any(|(_, v)| v == "newerversion222"));
    std::fs::write(root.join("apps/api/.env"), api_file()).unwrap();
    move_files(&e, &p, &[req("apps/api/.env")], &opts());
    let known = crate::redact::known_secrets(&e);
    assert!(known.iter().any(|(_, v)| v == PEM_LINE), "a PEM line on its own");
    assert_eq!(crate::redact::redact(&format!("key line: {PEM_LINE}"), &known), "key line: [TLS_KEY]");
    let secrets = vec![];
    for (c, want) in [("# STRIPE_KEY=oldsecretvalue99", "# STRIPE_KEY=…"), ("#export OLD = x y", "# export OLD=…"), ("  # A_B.c=1", "# A_B.c=…")] {
        assert_eq!(masked_comment(c, &secrets), want);
    }
    assert_eq!(masked_comment("# just words = here", &secrets), "# just words = here");
    let d = masked_diff(b"# STRIPE_KEY=oldsecretvalue99\nA=1\n", b"A=1\n", &secrets);
    assert!(!json!(d).to_string().contains("oldsecretvalue99"), "{d:?}");
    let _ = std::fs::remove_dir_all(tmp);
}

/// Review #3: putting files back and forgetting copies need the window's key; moving and looking don't.
#[test]
fn put_back_routes_need_the_window() {
    let q = BTreeMap::new();
    let mut del = BTreeMap::new();
    del.insert("restoreEnvFiles".to_string(), "1".to_string());
    let seg = |p: &'static str| p.trim_start_matches('/').split('/').collect::<Vec<_>>();
    for p in ["/api/projects/shop/env/files/restore", "/api/projects/shop/env/files/forget", "/api/env-files/undo/envmove-1", "/api/env-files/orphans/3/put-back", "/api/env-files/orphans/3/forget", "/api/bring/undo/j1"] {
        assert!(crate::authority::person_only(&Method::Post, &seg(p), &q), "{p}");
    }
    assert!(crate::authority::person_only(&Method::Delete, &seg("/api/projects/shop"), &del));
    // Moving and looking over HTTP are the person's too (a paired computer with full control included); agents move
    // files through the MCP tool, which has its own gate. Only putting back and forgetting are here-only.
    use crate::authority::{RouteClass, route_class};
    for p in ["/api/projects/shop/env/files/restore/preview", "/api/projects/shop/env/files/move", "/api/env-files/move"] {
        assert_eq!(route_class(&Method::Post, &seg(p), &q), RouteClass::Person, "{p}");
    }
    assert_eq!(route_class(&Method::Post, &seg("/api/mcp"), &q), RouteClass::Agent);
    assert_eq!(route_class(&Method::Delete, &seg("/api/projects/shop"), &q), RouteClass::Person);
    // The old delete route is gone.
    let (e, tmp, _p) = engine();
    assert!(route(&e, &Method::Post, &seg("/api/projects/shop/env/delete-files"), &q, &json!({"files": [".env"]})).is_none());
    let _ = std::fs::remove_dir_all(tmp);
}
