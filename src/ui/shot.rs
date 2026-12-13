//! Screenshots of the window without a window: `App::frame` runs headless (`Context::run_ui`), its triangles are
//! drawn by a small software rasterizer and saved as PNGs. Nothing opens on screen, no engine is asked, no file of
//! this computer's Forge is read: the state is made up here.
//!
//!   FORGE_SHOTS=/tmp/shots cargo test shots -- --ignored          (FORGE_SHOTS_SCALE=2 for 2x pixels)
//!   FORGE_SHOTS_ONLY=git,settings          only the screens whose names contain one of these
//!   FORGE_SHOTS_SIZES=1914x1047,900x700    each screen at each window size (<screen>-<w>x<h>.png)

use super::*;
use eframe::egui::Color32;
use eframe::egui::epaint::{ClippedPrimitive, ImageData, Primitive, TextureId, Vertex};
use std::path::Path;

// the rasterizer --------------------------------------------------------------------------------------------------------

/// An RGBA texture as egui uploads it (premultiplied, gamma space).
struct Tex {
    w: usize,
    h: usize,
    px: Vec<Color32>,
}

impl Tex {
    /// Bilinear sample at a uv in 0..1, premultiplied 0..1 floats.
    fn sample(&self, u: f32, v: f32) -> [f32; 4] {
        let x = (u * self.w as f32 - 0.5).clamp(0.0, self.w as f32 - 1.0);
        let y = (v * self.h as f32 - 0.5).clamp(0.0, self.h as f32 - 1.0);
        let (x0, y0) = (x.floor() as usize, y.floor() as usize);
        let (x1, y1) = ((x0 + 1).min(self.w - 1), (y0 + 1).min(self.h - 1));
        let (fx, fy) = (x - x0 as f32, y - y0 as f32);
        let at = |x: usize, y: usize| self.px[y * self.w + x].to_array().map(|c| c as f32 / 255.0);
        let (a, b, c, d) = (at(x0, y0), at(x1, y0), at(x0, y1), at(x1, y1));
        std::array::from_fn(|i| (a[i] * (1.0 - fx) + b[i] * fx) * (1.0 - fy) + (c[i] * (1.0 - fx) + d[i] * fx) * fy)
    }
}

/// The picture being drawn: premultiplied colours in gamma space, blended the way egui's own painters do.
struct Canvas {
    w: usize,
    h: usize,
    px: Vec<[f32; 4]>,
}

/// Sub-pixel steps of the fixed-point positions (exact edge tests: two triangles sharing an edge never both draw it).
const SUB: f32 = 256.0;

impl Canvas {
    fn new(w: usize, h: usize) -> Canvas {
        Canvas { w, h, px: vec![[0.0, 0.0, 0.0, 1.0]; w * h] }
    }

    fn draw(&mut self, prims: &[ClippedPrimitive], tex: &HashMap<TextureId, Tex>, ppp: f32) {
        for p in prims {
            let Primitive::Mesh(mesh) = &p.primitive else { continue };
            let Some(t) = tex.get(&mesh.texture_id) else { continue };
            let c = p.clip_rect;
            let clip = [(c.min.x * ppp).round().max(0.0) as i64, (c.min.y * ppp).round().max(0.0) as i64, ((c.max.x * ppp).round() as i64).min(self.w as i64), ((c.max.y * ppp).round() as i64).min(self.h as i64)];
            if clip[0] >= clip[2] || clip[1] >= clip[3] {
                continue;
            }
            for k in mesh.indices.as_chunks::<3>().0 {
                let v = [&mesh.vertices[k[0] as usize], &mesh.vertices[k[1] as usize], &mesh.vertices[k[2] as usize]];
                self.triangle(v, t, clip, ppp);
            }
        }
    }

    fn triangle(&mut self, v: [&Vertex; 3], t: &Tex, clip: [i64; 4], ppp: f32) {
        let fix = |x: f32| (x * ppp * SUB).round() as i64;
        let mut p = v.map(|v| (fix(v.pos.x), fix(v.pos.y)));
        let mut v = v;
        let edge = |a: (i64, i64), b: (i64, i64), c: (i64, i64)| (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0);
        let mut area = edge(p[0], p[1], p[2]);
        if area == 0 {
            return;
        }
        if area < 0 {
            p.swap(1, 2);
            v.swap(1, 2);
            area = -area;
        }
        let s = SUB as i64;
        let x0 = (p.iter().map(|q| q.0).min().unwrap() / s).max(clip[0]);
        let x1 = ((p.iter().map(|q| q.0).max().unwrap() + s - 1) / s).min(clip[2]);
        let y0 = (p.iter().map(|q| q.1).min().unwrap() / s).max(clip[1]);
        let y1 = ((p.iter().map(|q| q.1).max().unwrap() + s - 1) / s).min(clip[3]);
        // A pixel centre exactly on an edge belongs to one side only.
        let owns = |a: (i64, i64), b: (i64, i64)| {
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            dy > 0 || (dy == 0 && dx < 0)
        };
        let edges = [(p[1], p[2]), (p[2], p[0]), (p[0], p[1])];
        let own = edges.map(|(a, b)| owns(a, b));
        let col = v.map(|v| v.color.to_array().map(|c| c as f32 / 255.0));
        let solid = t.w == 1 && t.h == 1;
        for y in y0..y1 {
            for x in x0..x1 {
                let c = (x * s + s / 2, y * s + s / 2);
                let w = edges.map(|(a, b)| edge(a, b, c));
                if (0..3).any(|i| w[i] < 0 || (w[i] == 0 && !own[i])) {
                    continue;
                }
                let b = w.map(|w| w as f32 / area as f32);
                let vc: [f32; 4] = std::array::from_fn(|i| col[0][i] * b[0] + col[1][i] * b[1] + col[2][i] * b[2]);
                let tc = if solid {
                    t.px[0].to_array().map(|c| c as f32 / 255.0)
                } else {
                    let u = v[0].uv.x * b[0] + v[1].uv.x * b[1] + v[2].uv.x * b[2];
                    let vv = v[0].uv.y * b[0] + v[1].uv.y * b[1] + v[2].uv.y * b[2];
                    t.sample(u, vv)
                };
                let src: [f32; 4] = std::array::from_fn(|i| vc[i] * tc[i]);
                let d = &mut self.px[y as usize * self.w + x as usize];
                for i in 0..4 {
                    d[i] = src[i] + d[i] * (1.0 - src[3]);
                }
            }
        }
    }

    fn save(&self, path: &Path) {
        let rgb: Vec<u8> = self.px.iter().flat_map(|p| [p[0], p[1], p[2]].map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8)).collect();
        let f = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
        let mut enc = png::Encoder::new(f, self.w as u32, self.h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().unwrap().write_image_data(&rgb).unwrap();
    }
}

/// Runs `app` for a few frames at `size` points and draws the last one.
fn render(app: &mut App, size: egui::Vec2, ppp: f32) -> Canvas {
    let ctx = app.ctx.clone();
    let mut tex: HashMap<TextureId, Tex> = HashMap::new();
    let mut last = None;
    for i in 0..5 {
        let mut raw = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)), time: Some(20.0 + i as f64), predicted_dt: 1.0 / 60.0, ..Default::default() };
        raw.viewports.insert(egui::ViewportId::ROOT, egui::ViewportInfo { native_pixels_per_point: Some(ppp), ..Default::default() });
        let mut out = ctx.run_ui(raw, |ui| app.frame(ui));
        for (id, d) in out.textures_delta.set.iter().flat_map(|(id, ds)| ds.iter().map(move |d| (id, d))) {
            let ImageData::Color(img) = &d.image;
            match d.pos {
                None => {
                    tex.insert(*id, Tex { w: img.size[0], h: img.size[1], px: img.pixels.clone() });
                }
                Some([x0, y0]) => {
                    let t = tex.get_mut(id).expect("a patch of a texture that exists");
                    for y in 0..img.size[1] {
                        for x in 0..img.size[0] {
                            t.px[(y0 + y) * t.w + x0 + x] = img.pixels[y * img.size[0] + x];
                        }
                    }
                }
            }
        }
        for id in &out.textures_delta.free {
            tex.remove(id);
        }
        out.textures_delta.clear();
        last = Some(out);
    }
    let out = last.unwrap();
    let prims = ctx.tessellate(out.shapes, out.pixels_per_point);
    let mut c = Canvas::new((size.x * ppp) as usize, (size.y * ppp) as usize);
    c.draw(&prims, &tex, out.pixels_per_point);
    c
}

// the made-up state -----------------------------------------------------------------------------------------------------

fn state() -> St {
    let now = crate::logs::now_ms() as i64;
    // Paths under this computer's home read as ~/… on screen, as real ones do.
    let home = crate::platform::home().to_string_lossy().to_string();
    let svc = |name: &str, port: Option<u16>, state: &str| json!({"name": name, "command": if name == "web" { "npm run dev" } else if name == "api" { "node server.js" } else { "node worker.js" }, "port": port, "url": port.filter(|_| state == "running").map(|p| format!("http://localhost:{p}")), "state": state});
    let envs = json!([{"slug": "dev", "name": "Development"}, {"slug": "staging", "name": "Staging"}, {"slug": "prod", "name": "Production"}]);
    let mut projects = json!([
        {"id": "netify", "name": "netify", "path": "~/projects/personal/netify", "stack": "Next.js", "run_env": "dev", "running": true, "last_run": now - 60_000, "envs": envs,
         "services": [svc("web", Some(3000), "running"), svc("api", Some(4000), "running"), svc("worker", None, "running")]},
        {"id": "shop", "name": "shop", "path": "~/projects/work/shop", "stack": "Node", "run_env": "dev", "running": true, "last_run": now - 300_000,
         "services": [svc("web", Some(5173), "running"), svc("api", Some(8080), "crashed")]},
        {"id": "billing", "name": "billing", "path": "~/projects/work/billing", "stack": "Rails", "run_env": "prod", "safety": "production", "running": true, "last_run": now - 900_000, "envs": envs,
         "services": [svc("web", Some(3001), "running")]},
        {"id": "gateway", "name": "api-gateway", "path": "~/projects/work/api-gateway", "stack": "Go", "run_env": "dev", "last_run": now - 10_000,
         "services": [svc("api", Some(9000), "starting")]},
        {"id": "blog", "name": "blog", "path": "~/projects/personal/blog", "stack": "Astro", "run_env": "dev", "last_run": now - 2 * 86_400_000,
         "services": [svc("web", Some(4321), "stopped")]},
        {"id": "docs", "name": "docs-site", "path": "~/projects/personal/docs-site", "stack": "Docusaurus", "run_env": "dev", "last_run": now - 3_600_000,
         "services": [svc("web", Some(3002), "stopped")]},
        {"id": "ml", "name": "ml-notebooks", "path": "~/projects/personal/ml-notebooks", "stack": "Python", "run_env": "dev",
         "services": [svc("lab", Some(8888), "stopped")]},
        {"id": "dash", "name": "customer-analytics-dashboard-for-the-quarterly-review-meeting", "path": "~/projects/work/customer-analytics-dashboard-for-the-quarterly-review-meeting", "stack": "Vite", "run_env": "dev", "last_run": now - 9 * 86_400_000,
         "services": [svc("web", Some(5174), "stopped"), svc("api", Some(8081), "stopped")]},
        {"id": "empty", "name": "scratch", "path": "~/projects/personal/scratch", "stack": "", "run_env": "dev", "services": []}
    ]);
    for p in projects.as_array_mut().unwrap() {
        p["path"] = json!(p["path"].as_str().unwrap().replacen('~', &home, 1));
    }
    let names = [
        "DATABASE_URL", "NEXTAUTH_SECRET", "NEXTAUTH_URL", "STRIPE_SECRET_KEY", "STRIPE_WEBHOOK_SECRET", "RESEND_API_KEY", "S3_BUCKET", "S3_ACCESS_KEY_ID", "S3_SECRET_ACCESS_KEY", "SENTRY_DSN", "GITHUB_CLIENT_ID", "GITHUB_CLIENT_SECRET",
        "GOOGLE_CLIENT_ID", "GOOGLE_CLIENT_SECRET", "OPENAI_API_KEY", "REDIS_URL", "POSTHOG_KEY", "MAPBOX_TOKEN", "TWILIO_SID", "TWILIO_TOKEN", "SLACK_WEBHOOK_URL", "ALGOLIA_APP_ID", "ALGOLIA_ADMIN_KEY",
    ];
    let mut wants: Vec<Value> = names.iter().map(|n| json!({"projectId": "netify", "name": n, "why": if *n == "STRIPE_SECRET_KEY" { "checkout needs it" } else { "" }})).collect();
    wants.push(json!({"projectId": "blog", "name": "CONTENTFUL_TOKEN", "why": "posts come from Contentful"}));
    wants.push(json!({"projectId": "blog", "name": "PREVIEW_SECRET", "why": ""}));
    St::parse(&json!({
        "version": 42,
        "projects": projects,
        "groups": [{"id": "work", "name": "work", "parent": "gateway", "place": "dev", "members": ["gateway", "shop", "billing"]}],
        "approvals": [
            {"id": "ap_1", "title": "Add a project", "lines": ["Claude wants to add ~/projects/work/payments-api to Forge."], "action": "Add project", "digest": "d1"},
            {"id": "ap_2", "title": "Start billing in Production", "lines": ["Claude wants to restart billing with the Production keys."], "action": "Allow", "digest": "d2"}
        ],
        "pendingSecrets": wants,
        "update": {"version": env!("CARGO_PKG_VERSION"), "enabled": true, "checkedAt": now - 2 * 3_600_000}
    }))
}

fn data() -> HashMap<String, Value> {
    let tailnet = json!({"running": true, "host": "desk-pc.tail4e2a.ts.net"});
    let share = json!({"id": "sh_1", "url": "https://desk-pc.tail4e2a.ts.net:8443/", "projectName": "netify", "serviceName": "web"});
    let keys = ["DATABASE_URL", "NEXTAUTH_SECRET", "NEXTAUTH_URL", "REDIS_URL", "SENTRY_DSN", "PORT"];
    let mut d = HashMap::new();
    // What an upgraded install has: databases, sharing and git; worktrees waiting for its setup.
    let pkgs: Vec<Value> = crate::packages::ALL
        .iter()
        .map(|p| {
            let on = ["databases", "share", "git", "worktrees", "git-insights"].contains(&p.name());
            let status = if p.name() == "worktrees" { "setting-up" } else if on { "ready" } else { "not-installed" };
            let setup = if p.name() == "worktrees" { json!({"brief": p.setup_brief(), "checklist": crate::packages::setup::checklist(p.setup_brief()), "thread": null}) } else { Value::Null };
            json!({"name": p.name(), "title": p.title(), "summary": p.summary(), "needs": p.needs(), "installed": on, "status": status, "configPath": "", "setup": setup, "problems": []})
        })
        .collect();
    d.insert("packages".to_string(), json!({"packages": pkgs}));
    d.insert("phone".into(), json!({"url": "http://192.168.1.45:7791", "network": "lan", "apk": {"name": "forge-4.0.0-android.apk", "url": "http://192.168.1.45:7791/forge.apk"}, "devices": [], "alerts": {}, "kinds": []}));
    d.insert(
        "containers".into(),
        json!({"engine": "docker", "containers": [
            {"kind": "postgres", "image": "postgres:16-alpine", "port": 5432, "running": true},
            {"kind": "valkey", "image": "valkey/valkey:8-alpine", "port": 6379, "running": true},
            {"kind": "mailpit", "image": "axllent/mailpit:v1.21", "port": 8025, "running": false},
            {"kind": "mongo", "image": "mongo:7", "port": 27017, "running": false},
            {"kind": "minio", "image": "minio/minio:latest", "port": 9001, "running": false}]}),
    );
    d.insert("shares".into(), json!({"shares": [share], "tailnet": tailnet}));
    d.insert("settings".into(), json!({"editor": "code", "dataDir": "~/.local/share/forge"}));
    d.insert(
        "doctor".into(),
        json!({"checks": [
            {"level": "ok", "title": "Docker is running", "text": "Docker 27.3 answers."},
            {"level": "warn", "title": "Tailscale is signed out", "text": "Sharing needs Tailscale. Open it and sign in."},
            {"level": "ok", "title": "Git is installed", "text": "git 2.47"},
            {"level": "ok", "title": "Ports are free", "text": "Nothing else uses Forge's port."}]}),
    );
    d.insert(
        "profiles".into(),
        json!([
            {"name": "personal", "authorName": "Ada Lovelace", "authorEmail": "ada@example.com", "keyPath": "~/.ssh/id_ed25519", "folderRules": ["~/projects/personal"], "keyExists": true},
            {"name": "work", "authorName": "Ada Lovelace", "authorEmail": "ada@company.example", "keyPath": "~/.ssh/id_ed25519_work", "folderRules": ["~/projects/work"], "keyExists": false}]),
    );
    d.insert("env:netify:dev".into(), json!({"names": keys.iter().enumerate().map(|(i, k)| json!({"name": k, "length": 12 + i * 9})).collect::<Vec<_>>()}));
    d.insert(
        "sharing:netify".into(),
        json!({"services": [
            {"id": "netify:web", "name": "web", "state": "running", "port": 3000, "share": share},
            {"id": "netify:api", "name": "api", "state": "running", "port": 4000},
            {"id": "netify:worker", "name": "worker", "state": "running"}], "tailnet": tailnet}),
    );
    more_data(&mut d);
    super::git::shot_data(&mut d);
    super::insights::shot_data(&mut d);
    d
}

/// The packages' pages and tabs (security, team, worktrees, cleanup, checkpoints, activity) with something in them.
fn more_data(d: &mut HashMap<String, Value>) {
    let now = crate::logs::now_ms() as i64;
    let h = 3_600_000i64;
    let counts = |c: u64, hi: u64, m: u64, l: u64| json!({"critical": c, "high": hi, "medium": m, "low": l});
    let sec: Vec<Value> = [
        ("netify", counts(0, 2, 3, 1), "Stripe key in a test file", "src/checkout.test.ts"),
        ("shop", counts(1, 0, 2, 0), "Private key committed", "deploy/id_rsa"),
        ("billing", counts(0, 0, 0, 0), "", ""),
        ("gateway", counts(0, 1, 0, 4), "Vulnerable dependency golang.org/x/net", "go.mod"),
        ("blog", counts(0, 0, 1, 0), "Env file outside the vault", ".env.local"),
        ("docs", counts(0, 0, 0, 0), "", ""),
        ("ml", counts(0, 0, 0, 2), "Port 8888 open on every interface", "jupyter"),
        ("dash", counts(0, 3, 1, 0), "Container runs as root", "docker-compose.yml"),
    ]
    .iter()
    .enumerate()
    .map(|(i, (id, c, title, path))| json!({"id": id, "name": id, "counts": c, "at": now - (i as i64 + 1) * h, "running": i == 3, "top": if title.is_empty() { Value::Null } else { json!({"title": title, "path": path}) }}))
    .collect();
    d.insert("security".into(), json!({"counts": counts(1, 6, 7, 7), "projects": sec}));
    let finding = |sev: &str, check: &str, title: &str, path: &str, line: u64| json!({"severity": sev, "check": check, "title": title, "path": path, "line": line, "detail": "Seen in the last scan.", "fix": "Move it into Forge's vault and rotate it.", "fingerprint": format!("{check}:{path}:{line}")});
    d.insert(
        "security:netify".into(),
        json!({"at": now - h, "counts": counts(0, 2, 3, 1), "findings": [
            finding("high", "secret", "Stripe key in a test file", "src/checkout.test.ts", 14),
            finding("high", "deps", "next 15.0.2: server actions advisory", "package.json", 0),
            finding("medium", "envfile", "Env file outside the vault", ".env.local", 0),
            finding("medium", "port", "Port 4000 open on every interface", "api", 0),
            finding("medium", "secret", "Looks like a token in history", "scripts/seed.ts", 3),
            finding("low", "root", "Container runs as root", "docker-compose.yml", 12)]}),
    );
    d.insert(
        "team".into(),
        json!({"identity": {"publicKey": "age1x9k2m4p7q0w3e6r8t1y5u2i9o4p7a3s6d8f0g2h4j6k8l1z3x5c7v9b", "fingerprint": "SHA256:Qm4h k2Zp 8xWn 3rT7"}, "warnDays": 14,
               "expiring": [{"projectName": "netify", "env": "dev", "name": "STRIPE_SECRET_KEY", "expires": "2026-12-20", "days": 7, "note": "test key"},
                            {"projectName": "billing", "env": "prod", "name": "SENDGRID_KEY", "expires": "2026-12-15", "days": 2, "expired": false}]}),
    );
    d.insert(
        "team:netify".into(),
        json!({"file": {"exists": true, "upToDate": false, "path": ".forge/project.md", "missing": ["REDIS_URL"]}, "link": "forge://join/eyJyZXBvIjoiZ2l0QGdpdGh1Yi5jb206YWRhL25ldGlmeSJ9", "runsIn": "dev",
               "envs": [{"slug": "dev", "names": ["DATABASE_URL", "NEXTAUTH_SECRET", "STRIPE_SECRET_KEY"]}, {"slug": "staging", "names": ["DATABASE_URL"]}],
               "expiries": [{"env": "dev", "name": "STRIPE_SECRET_KEY", "expires": "2026-12-20", "days": 7}]}),
    );
    let wt = |id: &str, project: &str, branch: &str, env: &str, merged: bool, stale: bool, dirty: u64, owner: &str| {
        json!({"id": id, "project": project, "branch": branch, "base": if env == "prod" { "main" } else { "develop" }, "env": env, "merged": merged, "stale": stale, "dirty": dirty, "behind": 3, "exists": true, "running": !merged && !stale,
               "owner": owner, "ownerKind": if owner.starts_with("Claude") { "agent" } else { "person" }, "source": "forge", "remote": true, "lastCommit": now - if stale { 12 * 24 * h } else { 5 * h }, "check": if merged { "passed" } else { "" }})
    };
    let wts = vec![
        wt("w1", "netify", "feature/login", "dev", false, false, 2, "Claude Code"),
        wt("w2", "netify", "fix/checkout-500", "dev", true, false, 0, "T3 Code"),
        wt("w3", "netify", "chore/deps", "staging", false, true, 0, "you"),
        wt("w4", "shop", "feature/cart-discounts", "dev", false, false, 5, "Claude Code"),
        wt("w5", "billing", "hotfix/invoice-rounding", "prod", false, false, 1, "you"),
    ];
    d.insert("worktrees:all".into(), json!({"worktrees": wts, "projects": [{"id": "netify", "name": "netify"}, {"id": "shop", "name": "shop"}, {"id": "billing", "name": "billing"}]}));
    d.insert(
        "worktrees:netify".into(),
        json!({"worktrees": wts[..3], "project": {"maxWorktrees": 20, "staleAfterDays": 7, "baseBranches": {"dev": "develop", "staging": "staging", "prod": "main"}}}),
    );
    let item = |id: &str, kind: &str, name: &str, bytes: u64, risk: &str, why: &str, project: &str| json!({"id": id, "kind": kind, "name": name, "bytes": bytes, "risk": risk, "why": why, "project": project});
    let items = vec![
        item("i1", "image", "forge-dev-netify:old", 1_800_000_000, "none", "an older build of the dev image", "netify"),
        item("i2", "folder", "~/projects/personal/blog/node_modules", 640_000_000, "rebuild", "reinstalled on the next start", "blog"),
        item("i3", "volume", "shop_pgdata_old", 320_000_000, "data", "not used by any project for 40 days", "shop"),
        item("i4", "cache", "Docker build cache", 2_400_000_000, "none", "made again when needed", ""),
    ];
    d.insert("cleanup".into(), json!({"items": items, "totals": {"bytes": 5_160_000_000u64, "none": 4_200_000_000u64, "rebuild": 640_000_000u64, "data": 320_000_000u64}}));
    d.insert(
        "disk:netify".into(),
        json!({"total": 3_900_000_000u64, "items": items[..1], "rows": [
            {"what": "image", "name": "forge-dev-netify", "bytes": 1_200_000_000u64, "note": "the dev container image"},
            {"what": "volume", "name": "netify_node_modules", "bytes": 820_000_000u64, "note": "dependencies"},
            {"what": "volume", "name": "netify_pgdata", "bytes": 140_000_000u64, "note": "the dev database"},
            {"what": "folder", "name": ".next", "bytes": 260_000_000u64, "note": "build output"}]}),
    );
    let cp = |id: &str, ago: i64, reason: &str, status: &str| json!({"id": id, "at": now - ago, "reason": reason, "status": status, "summary": "12 files, database included", "repos": [{"branch": "feature/login"}]});
    d.insert(
        "cp:netify".into(),
        json!({"settings": {"enabled": true, "everyMinutes": 30, "keepDays": 7, "workingAfterMinutes": 10, "includeDatabases": true},
               "checkpoints": [cp("c1", h / 4, "files changed", "working"), cp("c2", 2 * h, "before an agent's merge", "working"), cp("c3", 5 * h, "files changed", "unknown"), cp("c4", 26 * h, "before an update", "broken")]}),
    );
    let job = |id: &str, title: &str, kind: &str, status: &str, ago: i64| json!({"id": id, "title": title, "kind": kind, "tool": "t3", "status": status, "createdAt": now - ago, "branch": "feature/login", "link": "https://app.t3.codes/threads/e1/t1", "brief": "Fix it."});
    let mut manual = job("j4", "QA review of feature/login", "qa", "manual", h / 5);
    (manual["tool"], manual["link"]) = (Value::Null, Value::Null);
    d.insert("agent-jobs:netify".into(), json!({"jobs": [job("j1", "Fix the failing checkout test", "crash_fix", "running", h / 2), manual, job("j2", "Add rate limiting to /api/cart", "try_again", "done", 5 * h), job("j3", "Update next to 15.1", "dep_update", "failed", 30 * h)]}));
    // Settings > Agents: both tools here and connected; Forge reaches T3 through its own CLI.
    d.insert(
        "agents".into(),
        json!({
            "detected": {"claude": "/home/me/.local/bin/claude", "claudeFrom": "~/.local/bin", "t3": {"cli": "/home/me/.t3/wsl-runtime/sha256-dc76/t3", "cliFrom": "T3 runtime", "server": "http://127.0.0.1:3773", "serverUp": true, "home": "/home/me/.t3", "version": "0.1.16"}},
            "reach": {
                "t3": {"available": true, "how": "T3 Code 0.1.16 at http://127.0.0.1:3773 through its own `t3` CLI"},
                "claude": {"available": true, "how": "Claude Code (~/.local/bin) with your config in /home/me/.claude_personal, Forge's tools connected"}
            },
            "connect": {"claude": {"dir": "/home/me/.claude_personal", "connected": true}, "t3": {"found": true, "connected": true, "codex": false, "homes": [{"label": "T3 Code (claudeAgent)", "dir": "/home/me/.claude", "connected": true}, {"label": "T3 Code (Personal)", "dir": "/home/me/.claude_personal", "connected": true}]}},
            "settings": {"preferred": "t3", "agent_for": {}, "model_for": {}, "effort_for": {}, "max_agents_per_project": 2},
            "kinds": ["setup", "crash_fix", "qa", "merge_conflict", "dep_update", "try_again"],
            "lastBackup": null
        }),
    );
    d.insert("automation-offers:netify".into(), json!({"offers": [{"id": 1, "what": "api crashed 3 times: hand the error to an agent", "at": now - h / 3}]}));
    let act = |id: i64, who: &str, what: &str, ago: i64| json!({"id": id, "who": who, "what": what, "at": now - ago, "undo": true});
    d.insert("activity:netify".into(), json!({"activity": [act(1, "Claude Code", "restarted api", h / 6), act(2, "you", "set STRIPE_SECRET_KEY in dev", h), act(3, "automation", "took a checkpoint before a merge", 2 * h), act(4, "T3 Code", "merged fix/checkout-500 into develop", 3 * h)]}));
}

fn logs() -> Vec<LogLine> {
    let lines = [
        ("web", "info", "\u{1b}[32m▲ Next.js 15.1.0\u{1b}[0m"),
        ("web", "info", "- Local:        http://localhost:3000"),
        ("web", "info", "✓ Starting..."),
        ("api", "info", "listening on :4000"),
        ("worker", "info", "connected to redis at localhost:6379"),
        ("web", "info", "✓ Ready in 2.1s"),
        ("api", "info", "GET /health 200 2ms"),
        ("web", "info", "○ Compiling / ..."),
        ("web", "info", "✓ Compiled / in 1840ms (1203 modules)"),
        ("api", "info", "GET /api/products 200 31ms"),
        ("worker", "warn", "job email.send retried (attempt 2 of 5): connection reset"),
        ("api", "info", "POST /api/cart 201 18ms"),
        ("web", "info", "GET / 200 in 92ms"),
        ("api", "error", "Error: STRIPE_SECRET_KEY is not set"),
        ("api", "error", "    at createCheckout (/app/src/checkout.ts:14:11)"),
        ("api", "info", "POST /api/checkout 500 4ms"),
        ("worker", "info", "job digest.daily done in 412ms"),
        ("web", "info", "GET /products/42 200 in 61ms"),
    ];
    (0..3).flat_map(|_| lines.iter()).map(|(s, l, t)| LogLine { ts: crate::logs::now_ms() - 90_000, project: "netify".into(), service: s.to_string(), level: l.to_string(), text: t.to_string() }).collect()
}

fn app(ctx: &egui::Context) -> App {
    let sh = Shared { st: Arc::new(state()), online: true, data: data(), logs: logs(), log_of: Some(("netify".into(), None)), ..Default::default() };
    App {
        ctx: ctx.clone(),
        c: Client::new(1),
        port: 7421,
        sh: Arc::new(Mutex::new(sh)),
        page: Page::Projects,
        project: None,
        group: None,
        tab: 0,
        search: String::new(),
        filter: 0,
        focus_search: false,
        fields: HashMap::new(),
        dialog: None,
        follow_logs: true,
        show_passed: false,
        filter_drawn: false,
        palette: None,
        times_server: false,
    }
}

/// Marks every package installed and ready.
fn all_packages(a: &mut App) {
    let pkgs: Vec<Value> = crate::packages::ALL
        .iter()
        .map(|p| json!({"name": p.name(), "title": p.title(), "summary": p.summary(), "needs": p.needs(), "installed": true, "status": "ready", "configPath": "", "setup": null, "problems": []}))
        .collect();
    a.sh.lock().unwrap().data.insert("packages".to_string(), json!({"packages": pkgs}));
}

/// Packages on their way: worktrees set up by a running T3 Code thread, git-insights waiting for an agent (the
/// "Set up with ..." buttons), checkpoints between Install and the engine's answer, and the T3 test answered.
fn setting_up(a: &mut App) {
    let now = crate::logs::now_ms() as i64;
    let pkgs: Vec<Value> = crate::packages::ALL
        .iter()
        .map(|p| {
            let on = p.name() != "checkpoints";
            let (status, setup) = match p.name() {
                "worktrees" => (
                    "setting-up",
                    json!({"brief": p.setup_brief(), "checklist": crate::packages::setup::checklist(p.setup_brief()), "at": now - 95_000, "thread": "https://app.t3.codes/threads/e1/t9",
                           "job": {"id": "aj-1", "status": "running", "tool": "t3", "title": "Set up Worktrees", "link": "https://app.t3.codes/threads/e1/t9", "thread": "t9", "error": null, "createdAt": now - 95_000, "updatedAt": now - 20_000}}),
                ),
                "git-insights" => ("setting-up", json!({"brief": p.setup_brief(), "checklist": crate::packages::setup::checklist(p.setup_brief()), "at": now - 40_000, "thread": null, "job": null})),
                _ => (if on { "ready" } else { "not-installed" }, Value::Null),
            };
            json!({"name": p.name(), "title": p.title(), "summary": p.summary(), "needs": p.needs(), "installed": on, "status": status, "configPath": "", "setup": setup, "problems": []})
        })
        .collect();
    let mut g = a.sh.lock().unwrap();
    g.data.insert("packages".to_string(), json!({"packages": pkgs}));
    g.busy.insert("package:checkpoints".into());
    drop(g);
    *a.field("agents.test.t3") = "+T3 Code 0.1.16 at http://127.0.0.1:3773 through its own `t3` CLI answered.".into();
    a.page = Page::Settings;
}

/// Every package installed, netify open on the tab with this label.
fn open_tab(a: &mut App, label: &str) {
    all_packages(a);
    let k = super::packages::project_tabs(a).iter().position(|(l, _)| *l == label).expect("an installed package has this tab");
    a.open_project("netify", super::project::TABS.len() + k);
}

/// Puts motion back to Full when the shots are done.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        theme::motion::set_level(theme::motion::Level::Full);
    }
}

/// Every page and the screens around them, as PNGs in `$FORGE_SHOTS`. Ignored by default (it writes files).
#[test]
#[ignore]
fn shots() {
    let Some(dir) = std::env::var_os("FORGE_SHOTS") else { return };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ppp: f32 = std::env::var("FORGE_SHOTS_SCALE").ok().and_then(|s| s.parse().ok()).unwrap_or(1.0);
    // Still pictures: every animation at its end.
    let _one = theme::tests::LEVEL.lock().unwrap_or_else(|e| e.into_inner());
    theme::motion::set_level(theme::motion::Level::Off);
    let _full = Restore;
    type Setup = fn(&mut App);
    let screens: Vec<(&str, theme::ThemeId, Setup)> = vec![
        ("01-projects-dark", theme::ThemeId::Dark, |_| {}),
        ("02-projects-light", theme::ThemeId::Light, |_| {}),
        ("03-projects-needs-all", theme::ThemeId::Dark, |a| {
            *a.field("needs.all") = "1".into();
        }),
        ("04-project-overview", theme::ThemeId::Dark, |a| a.open_project("netify", 0)),
        ("05-project-logs", theme::ThemeId::Dark, |a| a.open_project("netify", 1)),
        ("06-project-keys", theme::ThemeId::Dark, |a| a.open_project("netify", 2)),
        ("07-project-sharing", theme::ThemeId::Dark, |a| a.open_project("netify", 5)),
        ("08-project-production", theme::ThemeId::Light, |a| a.open_project("billing", 0)),
        ("09-databases", theme::ThemeId::Dark, |a| a.page = Page::Package("databases")),
        ("10-sharing", theme::ThemeId::Dark, |a| a.page = Page::Package("sharing")),
        ("11-settings", theme::ThemeId::Dark, |a| a.page = Page::Settings),
        ("12-gate-starting", theme::ThemeId::Dark, |a| {
            let mut g = a.sh.lock().unwrap();
            g.online = false;
            g.starting = true;
            g.st = Arc::new(St::default());
        }),
        ("13-gate-other-window", theme::ThemeId::Dark, |a| a.sh.lock().unwrap().trust = Trust::OtherWindow),
        ("14-dialog-add-project", theme::ThemeId::Dark, |a| a.dialog = Some(Dialog::AddProject)),
        ("15-toast", theme::ThemeId::Light, |a| {
            a.toast("netify (api) stopped with an error.", false);
            a.toast("Link copied.", true);
        }),
        ("16-settings-light", theme::ThemeId::Light, |a| a.page = Page::Settings),
        ("17-projects-search", theme::ThemeId::Dark, |a| {
            a.filter = 1;
            a.search = "a".into();
        }),
        ("18-group", theme::ThemeId::Dark, |a| {
            a.open_group("work");
            let mut g = a.sh.lock().unwrap();
            g.log_of = Some(("group:work".into(), None));
            g.logs = [("gateway", "api", "info", "listening on :9000"), ("shop", "web", "info", "VITE ready in 312 ms"), ("shop", "api", "error", "Error: connect ECONNREFUSED 127.0.0.1:5432"), ("billing", "web", "warn", "deprecation: config.ssl")]
                .iter()
                .map(|(p, s, l, t)| LogLine { ts: 0, project: p.to_string(), service: s.to_string(), level: l.to_string(), text: t.to_string() })
                .collect();
        }),
        ("19-keys-new-environment", theme::ThemeId::Dark, |a| {
            a.open_project("netify", 2);
            *a.field("envs.mode:netify") = "new".into();
            *a.field("envs.name") = "QA".into();
        }),
        ("20-search-everywhere", theme::ThemeId::Dark, |a| {
            a.open_palette();
            if let Some(p) = a.palette.as_mut() {
                p.q = "api".into();
            }
        }),
        ("21-logs-query", theme::ThemeId::Dark, |a| {
            a.open_project("netify", 1);
            *a.field("logs:netify.q") = "/error|\\d+ms/".into();
            *a.field("logs:netify.hl") = "1".into();
        }),
        ("22-logs-bad-regex", theme::ThemeId::Light, |a| {
            a.open_project("netify", 1);
            *a.field("logs:netify.q") = "(unclosed".into();
            *a.field("logs:netify.re") = "1".into();
        }),
        ("git-page", theme::ThemeId::Dark, |a| a.page = Page::Package("git")),
        ("git-project-tab", theme::ThemeId::Dark, |a| a.open_project("netify", 3)),
        // Every package installed: every project tab and sidebar page at once.
        ("all-packages-project", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.open_project("netify", 0);
        }),
        ("all-packages-narrow", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.open_project("netify", 8);
            a.sh.lock().unwrap().data.insert("shot-size".into(), json!([900.0, 700.0]));
        }),
        ("insights", theme::ThemeId::Dark, |a| a.page = Page::Package("insights")),
        // The two-column layout (FORGE_SHOTS_ONLY=wide- FORGE_SHOTS_SIZES=1914x1047,1180x780,900x700).
        ("wide-git", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.page = Page::Package("git");
        }),
        ("wide-settings", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.page = Page::Settings;
        }),
        ("wide-projects", theme::ThemeId::Dark, |a| all_packages(a)),
        ("wide-overview", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.open_project("netify", 0);
        }),
        ("wide-worktrees", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.page = Page::Package("worktrees");
        }),
        ("wide-security", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.page = Page::Package("security");
        }),
        ("wide-insights", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.page = Page::Package("insights");
        }),
        ("wide-team", theme::ThemeId::Dark, |a| {
            all_packages(a);
            a.page = Page::Package("team");
        }),
        ("wide-tab-git", theme::ThemeId::Dark, |a| open_tab(a, "Git")),
        ("wide-tab-worktrees", theme::ThemeId::Dark, |a| open_tab(a, "Worktrees")),
        ("wide-tab-checkpoints", theme::ThemeId::Dark, |a| open_tab(a, "Checkpoints")),
        ("wide-tab-disk", theme::ThemeId::Dark, |a| open_tab(a, "Disk")),
        ("wide-tab-team", theme::ThemeId::Dark, |a| open_tab(a, "Team")),
        ("wide-tab-activity", theme::ThemeId::Dark, |a| open_tab(a, "Activity")),
        // Packages setting up (FORGE_SHOTS_ONLY=agents-): spinners, "Setting up with T3 Code…", the buttons that start an
        // agent, Settings > Agents connected, and the Activity tab's per-tool Start.
        ("agents-setting-up", theme::ThemeId::Dark, |a| {
            setting_up(a);
            a.sh.lock().unwrap().data.insert("shot-size".into(), json!([1400.0, 2300.0]));
        }),
        ("agents-setting-up-light", theme::ThemeId::Light, |a| {
            setting_up(a);
            a.sh.lock().unwrap().data.insert("shot-size".into(), json!([1000.0, 2900.0]));
        }),
        ("agents-activity", theme::ThemeId::Dark, |a| open_tab(a, "Activity")),
        ("keys-export", theme::ThemeId::Dark, |a| {
            a.open_project("netify", 2);
            a.dialog = Some(Dialog::ExportKeys { project: "netify".into(), env: "dev".into() });
        }),
        ("keys-export-confirm", theme::ThemeId::Dark, |a| {
            a.open_project("netify", 2);
            a.dialog = Some(Dialog::ExportKeys { project: "netify".into(), env: "dev".into() });
            a.sh.lock().unwrap().data.insert("export-pick".into(), json!({"path": "/home/me/Downloads/netify-dev.txt"}));
        }),
    ];
    let only = std::env::var("FORGE_SHOTS_ONLY").unwrap_or_default();
    // FORGE_SHOTS_SIZES=1914x1047,1180x780: each screen at each size, named <screen>-<w>x<h>.png.
    let sizes: Vec<egui::Vec2> = std::env::var("FORGE_SHOTS_SIZES")
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| {
            let (w, h) = s.trim().split_once('x')?;
            Some(vec2(w.parse().ok()?, h.parse().ok()?))
        })
        .collect();
    for (name, th, setup) in screens {
        if !only.is_empty() && !only.split(',').any(|o| name.contains(o)) {
            continue;
        }
        // One fresh window per picture (the rasterizer starts with no textures).
        let runs: Vec<Option<egui::Vec2>> = if sizes.is_empty() { vec![None] } else { sizes.iter().copied().map(Some).collect() };
        for s in runs {
            theme::set_choice(theme::Choice::Fixed(th), theme::Accent::Ember);
            let ctx = egui::Context::default();
            theme::apply(&ctx);
            let mut a = app(&ctx);
            setup(&mut a);
            let size = a.sh.lock().unwrap().data.get("shot-size").and_then(|v| Some(vec2(v[0].as_f64()? as f32, v[1].as_f64()? as f32))).unwrap_or(vec2(1180.0, 780.0));
            let c = render(&mut a, s.unwrap_or(size), ppp);
            c.save(&dir.join(match s {
                Some(s) => format!("{name}-{}x{}.png", s.x, s.y),
                None => format!("{name}.png"),
            }));
        }
    }
}

/// The rasterizer itself: a solid square fills exactly its pixels, a half-transparent one blends once (no seam on the
/// diagonal two triangles share).
#[test]
fn a_square_is_drawn_once() {
    let mut c = Canvas::new(8, 8);
    let white = HashMap::from([(TextureId::default(), Tex { w: 1, h: 1, px: vec![Color32::WHITE] })]);
    let mut mesh = egui::Mesh::default();
    mesh.add_colored_rect(egui::Rect::from_min_max(egui::pos2(2.0, 2.0), egui::pos2(6.0, 6.0)), Color32::from_white_alpha(128));
    c.draw(&[ClippedPrimitive { clip_rect: egui::Rect::EVERYTHING, primitive: Primitive::Mesh(mesh) }], &white, 1.0);
    let at = |x: usize, y: usize| c.px[y * 8 + x][0];
    assert!((at(2, 2) - 128.0 / 255.0).abs() < 1e-3 && (at(3, 3) - at(4, 2)).abs() < 1e-6, "one blend everywhere, the diagonal too");
    assert_eq!(at(1, 1), 0.0);
    assert_eq!(at(6, 6), 0.0);
}
