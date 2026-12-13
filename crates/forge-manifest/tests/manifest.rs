use std::path::PathBuf;

use forge_manifest::*;

fn examples() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/spec/examples")
}

fn read(name: &str) -> String {
    std::fs::read_to_string(examples().join(name)).unwrap()
}

fn good(name: &str) -> Manifest {
    let m = parse(&read(name)).unwrap_or_else(|p| panic!("{name}: {p}"));
    let problems = m.validate();
    assert!(problems.is_empty(), "{name}: {problems:#?}");
    m
}

#[test]
fn examples_are_valid() {
    for f in ["storefront.forge.toml", "ai-workflow.forge.toml", "datakit.forge.toml"] {
        good(f);
    }
}

#[test]
fn storefront_shape() {
    let m = good("storefront.forge.toml");
    assert_eq!(m.name, "storefront");
    assert_eq!(m.app.len(), 3);
    assert_eq!(m.resource.len(), 4);
    assert_eq!(m.env.len(), 3);
    assert_eq!(m.tunnel.len(), 3);
    assert_eq!(m.app["api"].limits.as_ref().unwrap().cpus, Some(2.0));
    assert_eq!(m.resource["search"].recipe(), Some(("opensearch", Some("2.19.1"))));
    assert_eq!(m.env["links-test"].app["api"].run.as_deref(), Some(".forge/scripts/api-links.sh"));
    assert_eq!(m.open_app(), Some("web"));
    // Line numbers come from the file.
    let src = read("storefront.forge.toml");
    let port_line = src.lines().position(|l| l == "port = 8080").unwrap() + 1;
    assert_eq!(m.spans.line("app.api.port"), port_line);
    assert_eq!(m.spans.line("app.api.port.nothing"), port_line);
}

#[test]
fn safety_rule() {
    let m = good("storefront.forge.toml");
    assert_eq!(m.safety("local"), Safety::Local);
    assert_eq!(m.safety("links-test"), Safety::Local); // lists resources
    assert_eq!(m.safety("sandbox"), Safety::Shared);
    let src = "name = \"x\"\n[env.prod]\n[env.staging]\n[env.dev]\n[env.live]\nsafety = \"shared\"\n";
    let m = parse(src).unwrap();
    assert_eq!(m.safety("prod"), Safety::Production);
    assert_eq!(m.safety("staging"), Safety::Shared);
    assert_eq!(m.safety("dev"), Safety::Local);
    assert_eq!(m.safety("live"), Safety::Shared); // the key wins
    assert!(Safety::Local < Safety::Shared && Safety::Shared < Safety::Production);
}

#[test]
fn plan_local_storefront() {
    let m = good("storefront.forge.toml");
    let p = m.plan("local", None).unwrap();
    let names: Vec<&str> = p.apps.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["api", "web", "mcp"]);
    assert_eq!(p.resources, ["postgres", "valkey", "search", "files"]);
    let before: Vec<&str> = p.before.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(before, ["migrate", "seed"]);
    assert!(p.tunnels.is_empty());
    let api = p.app("api").unwrap();
    assert_eq!(api.values["PORT"], "8080");
    assert_eq!(api.values["LOG_LEVEL"], "debug");
    assert_eq!(api.secrets, ["OPENAI_API_KEY", "JWT_SECRET", "SANDBOX_DATABASE_URL"]);
    assert!(matches!(api.kind, RunKind::Script { .. }));
    assert!(api.gives.iter().any(|g| g.name == "DATABASE_URL" && g.template == "{url}"));
    assert_eq!(p.app("mcp").unwrap().secrets, ["JWT_SECRET"]);
    assert_eq!(p.open_app().unwrap().name, "web");
    let ports: Vec<u16> = p.ports().iter().map(|x| x.port).collect();
    assert_eq!(ports, [8080, 3007, 3030]);
}

#[test]
fn plan_overrides_and_only() {
    let m = good("storefront.forge.toml");
    let p = m.plan("links-test", Some(&["web"])).unwrap();
    let names: Vec<&str> = p.apps.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["api", "web"]);
    assert_eq!(p.app("api").unwrap().run, ".forge/scripts/api-links.sh");
    assert_eq!(p.app("web").unwrap().port, Some(3000));
    assert_eq!(p.app("web").unwrap().values["PORT"], "3000");
    let before: Vec<&str> = p.before.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(before, ["migrate", "links-seed"]);
}

#[test]
fn plan_shared_has_no_containers_or_before() {
    let m = good("storefront.forge.toml");
    let p = m.plan("sandbox", None).unwrap();
    assert_eq!(p.safety, Safety::Shared);
    assert!(p.resources.is_empty() && p.before.is_empty());
    assert_eq!(p.tunnels, ["sandbox-postgres", "sandbox-search", "sandbox-redis"]);
    assert_eq!(p.aws.as_ref().unwrap().profile.as_deref(), Some("shop-sandbox"));
    assert!(p.apps.iter().all(|a| a.gives.is_empty()));
    let tports: Vec<u16> = p.ports().iter().filter(|x| x.tunnel).map(|x| x.port).collect();
    assert_eq!(tports, [15432, 19200, 16379]);
}

#[test]
fn plan_errors() {
    let m = good("storefront.forge.toml");
    assert!(m.plan("staging", None).unwrap_err().message.contains("no environment called `staging`"));
    assert!(m.plan("local", Some(&["nope"])).unwrap_err().message.contains("no app called `nope`"));
    let m = parse("name = \"x\"\n[app.a]\nrun = \"x\"\nneeds = [\"b\"]\n[app.b]\nrun = \"x\"\nneeds = [\"a\"]\n").unwrap();
    let e = m.plan("local", None).unwrap_err();
    assert!(e.message.contains("circle"), "{e}");
    assert_eq!(e.line, 4);
}

#[test]
fn plan_small_projects_implicit_local() {
    let m = good("ai-workflow.forge.toml");
    assert_eq!(m.env_names(), ["local"]);
    let p = m.plan(m.default_env(), None).unwrap();
    let names: Vec<&str> = p.apps.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["api", "web"]); // web needs api, though api comes later in the file
    assert_eq!(p.safety, Safety::Local);
    let m = good("datakit.forge.toml");
    assert_eq!(m.plan("local", Some(&["api"])).unwrap().apps.len(), 1);
}

#[test]
fn bad_examples_report_the_right_problem_and_line() {
    let dir = examples().join("bad");
    let mut n = 0;
    for entry in std::fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let src = std::fs::read_to_string(&path).unwrap();
        let expect = src.lines().find_map(|l| l.strip_prefix("# expect: ")).unwrap();
        let line: usize = src.lines().find_map(|l| l.strip_prefix("# line: ")).unwrap().parse().unwrap();
        let problems = check(&src);
        let hit = problems.iter().find(|p| p.message.contains(expect));
        let hit = hit.unwrap_or_else(|| panic!("{}: expected {expect:?}, got {problems:#?}", path.display()));
        assert_eq!(hit.line, line, "{}: {hit:?}", path.display());
        assert!(!hit.fix.is_empty());
        n += 1;
    }
    assert!(n >= 15);
}

#[test]
fn secret_detection() {
    assert!(looks_secret_name("OPENAI_API_KEY"));
    assert!(looks_secret_name("JWT_SECRET"));
    assert!(looks_secret_name("DB_PASSWORD"));
    assert!(looks_secret_name("GITHUB_TOKEN"));
    assert!(!looks_secret_name("LOG_LEVEL"));
    assert!(!looks_secret_name("KEYCLOAK_URL"));
    assert!(url_has_password("postgres://u:p4ss@h/db"));
    assert!(!url_has_password("postgres://u:$DB_PASS@h/db"));
    assert!(!url_has_password("postgres://u:{password}@h/db"));
    assert!(!url_has_password("http://localhost:3000/x"));
    // References and flags are fine.
    let ok = "name = \"x\"\n[app.a]\nrun = \"x\"\nvalues = { API_KEY = \"$API_KEY\", AUTH_TOKEN = \"${T}\", USE_TOKEN = true }\n";
    assert!(check(ok).is_empty(), "{:?}", check(ok));
    let bad = "name = \"x\"\n[app.a]\nrun = \"STRIPE_SECRET=sk_live_1 npm start\"\n";
    assert!(check(bad).iter().any(|p| p.message.contains("STRIPE_SECRET")));
    let listed = "name = \"x\"\n[app.a]\nrun = \"x\"\nvalues = { OPENAI = \"1\" }\n[secret]\nOPENAI = {}\n";
    assert!(check(listed).iter().any(|p| p.message.contains("listed in [secret]")));
}

/// Passwords with `/`, `#`, `?` or only digits are still passwords; known key formats are caught
/// whatever the name; ordinary settings whose name only contains AUTH or KEY are not secrets.
#[test]
fn secret_detection_edge_cases() {
    assert!(url_has_password("postgres://app:ab/cd@db:5432/x"));
    assert!(url_has_password("postgres://app:ab#cd@db:5432/x"));
    assert!(url_has_password("mysql://root:pa?ss@db/x"));
    assert!(url_has_password("redis://:123456@cache:6379"));
    assert!(!url_has_password("https://registry.npmjs.org/@types/node"));
    assert!(!url_has_password("http://localhost:4873/@scope/pkg"));
    assert!(!url_has_password("https://cdn.example.com/npm/lib@1.2.3/x.js"));
    for (k, v) in [
        ("STRIPE", concat!("sk_", "live_FAKEAbCdEfGhIjKlMnOp")),
        ("GH", "ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
        ("ACCESS", "AKIAIOSFODNN7EXAMPLE"),
        ("SESSION", "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abcdefghijklmnop"),
        ("SLACK", "xoxb-123456789012-abcdefghijkl"),
    ] {
        let src = format!("name = \"x\"\n[app.a]\nrun = \"x\"\nvalues = {{ {k} = \"{v}\" }}\n");
        assert!(check(&src).iter().any(|p| p.message.contains(k)), "{k}: {:?}", check(&src));
        let run = format!("name = \"x\"\n[app.a]\nrun = \"npm start --token {v}\"\n");
        assert!(!check(&run).is_empty(), "run with {k}");
    }
    let ok = "name = \"x\"\n[app.a]\nrun = \"x\"\nvalues = { AUTH_URL = \"http://localhost:3000/auth\", CACHE_KEY_PREFIX = \"shop:\", POSTGRES_PASSWORD_FILE = \"/run/secrets/db\", DB_SECRET_NAME = \"prod/db\" }\n";
    assert!(check(ok).is_empty(), "{:?}", check(ok));
}

#[test]
fn more_rules() {
    let cases: &[(&str, &str)] = &[
        ("name = \"My App\"\n", "project name"),
        ("name = \"x\"\ndefault_env = \"stage\"\n", "no such environment"),
        ("name = \"x\"\n[app.a]\nrun = \"x\"\nneeds = [\"j\"]\n[job.j]\nrun = \"y\"\n", "is a job"),
        ("name = \"x\"\n[resource.r]\n", "neither"),
        ("name = \"x\"\n[resource.r]\nuse = \"postgres\"\ncompose = \"db\"\n", "both `use` and `compose`"),
        ("name = \"x\"\n[resource.r]\nuse = \"postgres@17\"\ngives = { U = \"{uri}\" }\n", "{uri}"),
        ("name = \"x\"\n[resource.r]\nuse = \"postgres\"\nbuckets = [\"b\"]\n", "only works with the `s3`"),
        ("name = \"x\"\n[app.a]\nrun = \"x\"\nopen = true\n", "no `port`"),
        ("name = \"x\"\n[app.a]\nrun = \"x\"\nimage = \"node:20\"\n", "only used when"),
        ("name = \"x\"\n[app.a]\nrun = \"x\"\nlimits = { memory = \"lots\" }\n", "not a size"),
        ("name = \"x\"\n[tunnel.t]\nkind = \"ssh\"\nvia = \"i\"\nhost = \"h\"\nport = 1\n", "kind `ssh`"),
        ("name = \"x\"\n[secret]\nK = { apps = [\"nope\"] }\n", "no app or job called `nope`"),
        ("name = \"x\"\n[secret]\nK = { local = \"abc\" }\n", "can only be \"generate\""),
        ("name = \"x\"\n[check.c]\nbefore = true\n", "does nothing"),
        ("name = \"x\"\n[env.local]\napp.nope.run = \"x\"\n", "no such app"),
        ("name = \"x\"\n[resource.db]\nuse = \"postgres\"\n[app.a]\nrun = \"x\"\nneeds = [\"db\"]\n[env.local]\n", "does not start it"),
        ("name = \"x\"\n[app.a]\nrun = \"\"\n", "empty"),
        ("name = \"x\"\n[app.a]\nrun = \"x\"\nport = 3000\n[tunnel.t]\nkind = \"aws-ssm\"\nvia = \"i\"\nhost = \"h\"\nport = 3000\n[env.local]\ntunnels = [\"t\"]\n", "tunnel `t` both use port 3000"),
        ("name = \"x\"\n[app.a]\nrun = \"x\"\n[job.a]\nrun = \"y\"\n", "both a app and a job"),
        ("name = \"x\"\n[env.local]\nbefore = [\"a\"]\n[app.a]\nrun = \"x\"\n", "is an app"),
    ];
    for (src, want) in cases {
        let ps = check(src);
        assert!(ps.iter().any(|p| p.message.contains(want) || p.fix.contains(want)), "{src}\nwant {want:?}\ngot {ps:#?}");
    }
}

#[test]
fn same_port_in_different_envs_is_fine() {
    let src = "name = \"x\"\n[app.a]\nrun = \"x\"\nport = 3000\nenvs = [\"one\"]\n[app.b]\nrun = \"x\"\nport = 3000\nenvs = [\"two\"]\n[env.one]\n[env.two]\ndefault_env = \"one\"\n";
    // `default_env` after a table header belongs to that table: a parse error naming it.
    assert!(parse(src).unwrap_err().message.contains("`default_env`"));
    let src = src.replace("default_env = \"one\"\n", "").replacen("name = \"x\"\n", "name = \"x\"\ndefault_env = \"one\"\n", 1);
    assert!(check(&src).is_empty(), "{:?}", check(&src));
}

#[test]
fn problem_display() {
    let p = check("name = \"x\"\n[app.a]\nrun = \"x\"\nprot = 1\n").remove(0);
    let s = p.to_string();
    assert!(s.starts_with("Line 4: `prot` is not a setting Forge knows in `app.a`."), "{s}");
    assert!(s.contains("Allowed here:") && s.contains("port"), "{s}");
}

#[test]
fn round_trip_examples() {
    for f in ["storefront.forge.toml", "ai-workflow.forge.toml", "datakit.forge.toml"] {
        let m = good(f);
        let text = to_toml(&m);
        let back = parse(&text).unwrap_or_else(|p| panic!("{f}: {p}\n{text}"));
        assert_eq!(back, m, "{f}\n{text}");
        assert!(back.validate().is_empty());
        assert_eq!(to_toml(&back), text, "writer is stable");
    }
}

#[test]
fn round_trip_odd_values() {
    let mut m = Manifest { name: "odd".into(), ..Default::default() };
    let mut values = Map::new();
    values.insert("GREETING".into(), "say \"hi\"\\n\ttab".into());
    values.insert("weird key".into(), "ünïcode".into());
    m.app.insert(
        "a".into(),
        App { run: "echo 'x'".into(), values, limits: Some(Limits { cpus: Some(0.5), memory: None }), ..Default::default() },
    );
    let mut env = Env { safety: Some(Safety::Production), ..Default::default() };
    env.app.insert("a".into(), Override::default());
    m.env.insert("prod".into(), env);
    m.default_env = Some("prod".into());
    m.secret.insert("K".into(), Secret::default());
    let text = to_toml(&m);
    assert_eq!(parse(&text).unwrap(), m, "{text}");
}
