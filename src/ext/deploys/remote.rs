//! Reaching a target: `ssh`, `scp` and `docker` command lines (OpenSSH's, which Windows 10+ ships as ssh.exe too),
//! the small POSIX sh scripts the target runs (sent on ssh's stdin, never on a command line, so env values in them
//! stay off every process list), and the two ways Forge runs a process for a deploy: one command with its lines
//! streamed, or two commands joined stdout -> stdin in Rust (`docker save | ssh docker load`) with no shell pipe.
//!
//! On the target everything lives under `~/forge`: `caddy/` (Caddyfile + one site file per app), `static/<app>/<version>`
//! for static sites, `env/` (docker env files, mode 600). One Caddy container (`forge-caddy`, on the `forge` network,
//! published on the target's HTTP port) routes to each app's current container by name; switching versions is a site
//! file rewrite plus `caddy reload`, after the new container answered on the network.

use super::plan::{self, ProdDb};
use crate::platform;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

pub type Sink = Arc<dyn Fn(&str) + Send + Sync>;

// binaries --------------------------------------------------------------------------------------------------------

pub fn ssh_bin() -> Result<PathBuf, String> {
    platform::which("ssh").ok_or_else(|| {
        if cfg!(windows) {
            "ssh is not installed: turn on Settings > System > Optional features > OpenSSH Client".into()
        } else {
            "ssh is not installed (the OpenSSH client)".into()
        }
    })
}

pub fn scp_bin() -> Result<PathBuf, String> {
    platform::which("scp").ok_or_else(|| "scp is not installed (it comes with the OpenSSH client)".into())
}

pub fn docker_bin() -> Result<String, String> {
    crate::containers::engine().ok_or_else(|| "Docker is not installed on this computer (Docker Desktop on Windows/macOS, Docker Engine or Podman on Linux): it builds the image".into())
}

// command lines ---------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Ssh {
    pub user: String,
    pub host: String,
    pub port: u16,
    /// A key in the user's .ssh folder; None: whatever ssh picks (config, default keys, agent).
    pub key: Option<PathBuf>,
}

impl Ssh {
    pub fn new(user: &str, host: &str, port: u16, key_name: Option<&str>) -> Result<Ssh, String> {
        // Checked again here: these reach ssh's command line.
        if !plan::is_host(host) || !plan::is_user(user) || key_name.is_some_and(|k| !plan::is_key_name(k)) {
            return Err("the target's host, user or key name is not valid".into());
        }
        Ok(Ssh { user: user.into(), host: host.into(), port, key: key_name.map(|k| platform::home().join(".ssh").join(k)) })
    }

    fn opts(&self) -> Vec<String> {
        let mut v: Vec<String> = ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "StrictHostKeyChecking=accept-new", "-o", "ServerAliveInterval=15"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(k) = &self.key {
            v.extend(["-i".into(), k.to_string_lossy().into_owned(), "-o".into(), "IdentitiesOnly=yes".into()]);
        }
        v
    }

    pub fn dest(&self) -> String {
        format!("{}@{}", self.user, self.host)
    }

    /// `ssh <opts> -p <port> [-C] user@host <remote...>`.
    pub fn ssh_args(&self, compress: bool, remote: &[&str]) -> Vec<String> {
        let mut v = self.opts();
        v.extend(["-p".into(), self.port.to_string()]);
        if compress {
            v.push("-C".into());
        }
        v.push(self.dest());
        v.extend(remote.iter().map(|s| s.to_string()));
        v
    }

    /// `scp <opts> -r -P <port> <local> user@host:<remote>`; `local` is relative to the command's folder (a Windows
    /// drive letter would read as a host name).
    pub fn scp_args(&self, local: &str, remote: &str) -> Vec<String> {
        let mut v = self.opts();
        v.extend(["-r".into(), "-P".into(), self.port.to_string(), local.into(), format!("{}:{remote}", self.dest())]);
        v
    }
}

/// `docker build` for the target's CPU, labelled with the app (so the target can tell Forge's containers apart).
pub fn build_args(image: &str, dockerfile: &Path, context: &Path, repo: &str, project: &str, arch: &str) -> Vec<String> {
    vec![
        "build".into(),
        "--platform".into(),
        format!("linux/{arch}"),
        "--label".into(),
        format!("forge.app={repo}"),
        "--label".into(),
        format!("forge.project={project}"),
        "-t".into(),
        image.into(),
        "-f".into(),
        dockerfile.to_string_lossy().into_owned(),
        context.to_string_lossy().into_owned(),
    ]
}

pub fn save_args(image: &str) -> Vec<String> {
    vec!["save".into(), image.into()]
}

pub fn push_args(image: &str) -> Vec<String> {
    vec!["push".into(), image.into()]
}

/// The remote side of `docker save | ssh docker load`.
pub const LOAD: &[&str] = &["docker", "load"];
/// The remote side of every script: POSIX sh reading the script from stdin.
pub const SH: &[&str] = &["sh", "-s"];

// scripts ---------------------------------------------------------------------------------------------------------

/// A shell single-quoted word.
pub fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// A file written from the script itself (mode 600), with a delimiter no line of the body can equal.
fn write_file(path_expr: &str, body: &str) -> String {
    let mut d = format!("FORGE_EOF_{}", crate::vault::hex(&crate::vault::random_bytes::<6>()));
    while body.lines().any(|l| l == d) {
        d.push('X');
    }
    let body = if body.is_empty() || body.ends_with('\n') { body.to_string() } else { format!("{body}\n") };
    format!("(umask 077; cat > {path_expr} <<'{d}'\n{body}{d}\n)\n")
}

const HEAD: &str = "F=\"$HOME/forge\"\nfail() { echo \"FORGE_FAIL $*\"; exit 3; }\n";

const RELOAD: &str = "reload() { n=0; until docker exec forge-caddy caddy reload --config /etc/caddy/Caddyfile --adapter caddyfile >/dev/null 2>\"$F/caddy/reload.err\"; do n=$((n+1)); [ $n -ge 4 ] && return 1; sleep 2; done; }\n";

/// "Test SSH": Docker answers for this user (and if not, whether it is installed and the user is in its group).
pub fn test_script() -> String {
    "v=$(docker version --format '{{.Server.Version}}' 2>&1) && docker network ls -q >/dev/null 2>&1 && { echo \"FORGE_DOCKER_OK $v\"; exit 0; }\n\
     echo \"$v\" | tail -n 2\n\
     if ! command -v docker >/dev/null 2>&1; then echo FORGE_NO_DOCKER; elif id -nG | tr ' ' '\\n' | grep -qx docker; then echo FORGE_IN_GROUP; else echo FORGE_NOT_IN_GROUP; fi\n\
     exit 3\n"
        .into()
}

/// Caddy (once per target) on the `forge` network, publishing the target's HTTP port.
pub fn proxy_script(http_port: u16) -> String {
    format!(
        "mkdir -p \"$F/caddy/sites\" \"$F/static\" \"$F/env\" || fail \"can't write to $F\"\n\
         [ -f \"$F/caddy/Caddyfile\" ] || printf '%s\\n' '# Forge: one site file per app in sites/' 'import /etc/caddy/sites/*.caddy' > \"$F/caddy/Caddyfile\"\n\
         touch \"$F/caddy/sites/_forge.caddy\"\n\
         docker network inspect forge >/dev/null 2>&1 || docker network create forge >/dev/null || fail \"can't create the docker network forge\"\n\
         if docker inspect forge-caddy >/dev/null 2>&1; then docker start forge-caddy >/dev/null || fail \"Caddy (forge-caddy) doesn't start\"; else\n\
         echo \"Starting Caddy on port {http_port} (container forge-caddy)\"\n\
         docker run -d --name forge-caddy --restart unless-stopped --network forge -p {http_port}:80 -v \"$F/caddy:/etc/caddy\" -v \"$F/static:/srv\" {img} >/dev/null || fail \"Caddy didn't start: is port {http_port} free on the machine?\"\n\
         sleep 2\nfi\n",
        img = plan::CADDY_IMAGE
    )
}

/// The site file switch: written, reloaded; on a refusal the previous file comes back and `undo` runs.
fn switch_site(repo: &str, site: &str, undo: &str) -> String {
    let mut s = format!("S=\"$F/caddy/sites/{repo}.caddy\"\nif [ -f \"$S\" ]; then cp \"$S\" \"$S.prev\"; else rm -f \"$S.prev\"; fi\n");
    s.push_str(&write_file("\"$S\"", site));
    s.push_str(&format!(
        "if ! reload; then\n  tail -n 3 \"$F/caddy/reload.err\"\n  if [ -f \"$S.prev\" ]; then mv \"$S.prev\" \"$S\"; else rm -f \"$S\"; fi\n  reload || true\n  {undo}\n  fail \"Caddy refused the new route (two apps answering every host name? give the target a domain)\"\nfi\nrm -f \"$S.prev\"\n"
    ));
    s
}

/// A prod database next to the app: its own container and volume on the `forge` network (not published), started
/// once and kept; its env file (with the generated password) written from stdin.
pub fn db_script(db: &ProdDb, repo: &str, env_body: &str) -> String {
    let n = &db.name;
    let cmd: Vec<String> = db.cmd.iter().map(|c| sq(c)).collect();
    let mut s = HEAD.to_string();
    s.push_str("mkdir -p \"$F/env\"\ndocker network inspect forge >/dev/null 2>&1 || docker network create forge >/dev/null || fail \"can't create the docker network forge\"\n");
    s.push_str(&write_file(&format!("\"$F/env/{n}.env\""), env_body));
    s.push_str(&format!(
        "if docker inspect {n} >/dev/null 2>&1; then docker start {n} >/dev/null || fail \"{n} doesn't start\"; echo \"{kind}: already there ({n})\"; else\n\
         docker run -d --name {n} --network forge --restart unless-stopped --label forge.db={repo} --env-file \"$F/env/{n}.env\" -v {n}-data:{vol} {img} {cmd} >/dev/null || fail \"{n} didn't start\"\n\
         echo \"{kind}: started ({n}, data in the volume {n}-data)\"\nfi\n\
         i=0\nuntil docker exec {n} sh -c {ready} >/dev/null 2>&1; do i=$((i+1)); if [ $i -ge 30 ]; then echo \"{kind}: not ready after 60 s, going on\"; break; fi; sleep 2; done\n",
        kind = db.kind,
        vol = db.volume_path,
        img = db.image,
        cmd = cmd.join(" "),
        ready = sq(db.ready),
    ));
    s
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppRun<'a> {
    pub repo: &'a str,
    pub version: &'a str,
    pub image: &'a str,
    /// The port it listens on in its container; None: a worker (no route, no answer to wait for).
    pub port: Option<u16>,
    pub health: &'a str,
    pub site: &'a str,
    pub http_port: u16,
    pub env_body: &'a str,
}

/// Start the new version next to the old one, wait until it answers on the network, switch Caddy to it, then remove
/// the old containers (images of the last five versions stay, for Go back).
pub fn app_script(a: &AppRun) -> String {
    let (repo, version, image) = (a.repo, a.version, sq(a.image));
    let mut s = HEAD.to_string();
    s.push_str(RELOAD);
    s.push_str(&proxy_script(a.http_port));
    s.push_str(&write_file(&format!("\"$F/env/{repo}.env\""), a.env_body));
    s.push_str(&format!(
        "IMG={image}\nNEW={repo}-{version}\n\
         docker image inspect \"$IMG\" >/dev/null 2>&1 || docker pull \"$IMG\" || fail \"the image $IMG is not on the machine\"\n\
         docker rm -f \"$NEW\" >/dev/null 2>&1\n\
         bad() {{ echo \"FORGE_FAIL $*\"; docker logs --tail 40 \"$NEW\" 2>&1; docker rm -f \"$NEW\" >/dev/null 2>&1; exit 3; }}\n\
         docker run -d --name \"$NEW\" --network forge --restart unless-stopped --label forge.app={repo} --label forge.version={version} --env-file \"$F/env/{repo}.env\"{port_env} \"$IMG\" >/dev/null || fail \"the new container didn't start\"\n\
         echo \"Started $NEW\"\n",
        port_env = a.port.map(|p| format!(" -e PORT={p}")).unwrap_or_default(),
    ));
    match a.port {
        Some(p) => {
            s.push_str(&format!(
                "i=0\nuntil docker exec forge-caddy wget -q -O /dev/null -T 3 {url} 2>/dev/null; do\n\
                 [ \"$(docker inspect -f '{{{{.State.Running}}}}' \"$NEW\" 2>/dev/null)\" = true ] || bad \"the new container stopped\"\n\
                 i=$((i+1)); [ $i -ge 40 ] && bad \"no answer on {health} in 2 minutes\"\n\
                 sleep 3\ndone\necho \"$NEW answers on {health}\"\n",
                url = sq(&format!("http://{repo}-{version}:{p}{}", a.health)),
                health = a.health,
            ));
            let site = format!("{} {{\n  reverse_proxy {repo}-{version}:{p}\n}}\n", a.site);
            s.push_str(&switch_site(repo, &site, "docker rm -f \"$NEW\" >/dev/null 2>&1"));
            s.push_str("echo \"Switched: Caddy sends traffic to $NEW\"\n");
        }
        None => s.push_str("sleep 5\n[ \"$(docker inspect -f '{{.State.Running}}' \"$NEW\" 2>/dev/null)\" = true ] || bad \"the new container stopped\"\n"),
    }
    let repo_ref = a.image.rsplit_once(':').map(|x| x.0).unwrap_or(a.image);
    s.push_str(&format!(
        "for c in $(docker ps -aq --filter label=forge.app={repo}); do [ \"$(docker inspect -f '{{{{.Name}}}}' \"$c\")\" = \"/$NEW\" ] || docker rm -f \"$c\" >/dev/null; done\n\
         docker images --format '{{{{.Repository}}}}:{{{{.Tag}}}}' {r} | tail -n +6 | while read -r old; do docker rmi \"$old\" >/dev/null 2>&1; done\n\
         echo FORGE_SWITCHED\n",
        r = sq(repo_ref),
    ));
    s
}

/// Before a static site's files are copied: its folder, without a half-copied earlier try of this version.
pub fn static_prepare_script(repo: &str, version: &str) -> String {
    format!("{HEAD}mkdir -p \"$F/static/{repo}\" || fail \"can't write to $F/static\"\nrm -rf \"$F/static/{repo}/{version}\"\n")
}

/// A static site's switch: `current` points at the version, Caddy serves `current`; the five newest versions stay.
pub fn static_switch_script(repo: &str, version: &str, site_addr: &str, http_port: u16) -> String {
    let mut s = HEAD.to_string();
    s.push_str(RELOAD);
    s.push_str(&proxy_script(http_port));
    s.push_str(&format!(
        "D=\"$F/static/{repo}\"\n[ -d \"$D/{version}\" ] || fail \"version {version} is not on the machine any more\"\n\
         OLD=$(readlink \"$D/current\" 2>/dev/null)\nln -sfn {version} \"$D/current\" || fail \"can't switch $D/current\"\n"
    ));
    let site = format!("{site_addr} {{\n  root * /srv/{repo}/current\n  encode gzip\n  try_files {{path}} {{path}}/ /index.html\n  file_server\n}}\n");
    s.push_str(&switch_site(repo, &site, "if [ -n \"$OLD\" ]; then ln -sfn \"$OLD\" \"$D/current\"; fi"));
    s.push_str(&format!(
        "echo \"Switched: Caddy serves {version}\"\n\
         ls -1t \"$D\" | grep -v '^current$' | tail -n +6 | while read -r v; do [ \"$v\" = {version} ] || [ \"$v\" = \"$OLD\" ] || rm -rf \"$D/$v\"; done\n\
         echo FORGE_SWITCHED\n"
    ));
    s
}

// running ---------------------------------------------------------------------------------------------------------

#[cfg(windows)]
fn quiet(c: &mut Command) {
    use std::os::windows::process::CommandExt;
    c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
}
#[cfg(not(windows))]
fn quiet(_: &mut Command) {}

/// Lines out of a pipe into the sink (`\r` progress redraws keep their last state); `done` fires at EOF.
fn pump(r: impl Read + Send + 'static, sink: Sink, done: mpsc::Sender<()>) {
    std::thread::spawn(move || {
        for line in BufReader::new(r).split(b'\n').map_while(Result::ok) {
            let text = String::from_utf8_lossy(&line);
            let last = text.split('\r').rfind(|x| !x.trim().is_empty()).unwrap_or("");
            if !last.trim().is_empty() {
                sink(last.trim_end());
            }
        }
        let _ = done.send(());
    });
}

enum Handle {
    Tree(platform::Tree),
    Child(Child),
}

impl Handle {
    fn child(&mut self) -> &mut Child {
        match self {
            Handle::Tree(t) => &mut t.child,
            Handle::Child(c) => c,
        }
    }
    fn kill(&mut self) {
        match self {
            Handle::Tree(t) => t.stop(Duration::from_secs(3)),
            Handle::Child(c) => {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

fn wait_all(hs: &mut [&mut Handle], cancel: &AtomicBool, timeout: Duration) -> Result<Vec<i32>, String> {
    let end = Instant::now() + timeout;
    let mut codes: Vec<Option<i32>> = vec![None; hs.len()];
    loop {
        for (i, h) in hs.iter_mut().enumerate() {
            if codes[i].is_none()
                && let Some(st) = h.child().try_wait().map_err(|e| e.to_string())?
            {
                codes[i] = Some(st.code().unwrap_or(-1));
            }
        }
        if codes.iter().all(Option::is_some) {
            return Ok(codes.into_iter().flatten().collect());
        }
        let why = if cancel.load(Ordering::Relaxed) {
            Some("Stopped".to_string())
        } else if Instant::now() > end {
            Some(format!("timed out after {} min", timeout.as_secs() / 60))
        } else {
            None
        };
        if let Some(w) = why {
            for h in hs.iter_mut() {
                h.kill();
            }
            return Err(w);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn drain(rx: mpsc::Receiver<()>, n: usize) {
    for _ in 0..n {
        if rx.recv_timeout(Duration::from_secs(5)).is_err() {
            break;
        }
    }
}

/// One command, every line into the sink. With `input`, it is written to the command's stdin (scripts, env files);
/// without, the command runs as a process tree (a build's `npm -> node` stops whole on Stop).
pub fn stream(mut cmd: Command, input: Option<Vec<u8>>, cancel: &AtomicBool, timeout: Duration, sink: Sink) -> Result<i32, String> {
    let what = format!("{:?}", cmd.get_program());
    let mut h = match &input {
        None => Handle::Tree(platform::spawn_tree(cmd).map_err(|e| format!("could not run {what}: {e}"))?),
        Some(_) => {
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            quiet(&mut cmd);
            Handle::Child(cmd.spawn().map_err(|e| format!("could not run {what}: {e}"))?)
        }
    };
    if let Some(bytes) = input
        && let Some(mut si) = h.child().stdin.take()
    {
        std::thread::spawn(move || {
            let _ = si.write_all(&bytes);
        });
    }
    let (tx, rx) = mpsc::channel();
    if let Some(o) = h.child().stdout.take() {
        pump(o, sink.clone(), tx.clone());
    }
    if let Some(e) = h.child().stderr.take() {
        pump(e, sink, tx);
    }
    let codes = wait_all(&mut [&mut h], cancel, timeout)?;
    drain(rx, 2);
    Ok(codes[0])
}

/// `a | b` without a shell: a's stdout becomes b's stdin (works the same on Windows). Both stderrs and b's stdout go
/// to the sink. Returns both exit codes.
pub fn pipe(mut a: Command, mut b: Command, cancel: &AtomicBool, timeout: Duration, sink: Sink) -> Result<(i32, i32), String> {
    a.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    quiet(&mut a);
    let mut ca = a.spawn().map_err(|e| format!("could not run {:?}: {e}", a.get_program()))?;
    let Some(out) = ca.stdout.take() else {
        let _ = ca.kill();
        return Err("no output to pipe".into());
    };
    b.stdin(Stdio::from(out)).stdout(Stdio::piped()).stderr(Stdio::piped());
    quiet(&mut b);
    let cb = match b.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = ca.kill();
            let _ = ca.wait();
            return Err(format!("could not run {:?}: {e}", b.get_program()));
        }
    };
    let (mut ha, mut hb) = (Handle::Child(ca), Handle::Child(cb));
    let (tx, rx) = mpsc::channel();
    for o in [ha.child().stderr.take().map(|x| Box::new(x) as Box<dyn Read + Send>), hb.child().stdout.take().map(|x| Box::new(x) as Box<dyn Read + Send>), hb.child().stderr.take().map(|x| Box::new(x) as Box<dyn Read + Send>)]
        .into_iter()
        .flatten()
    {
        pump(o, sink.clone(), tx.clone());
    }
    drop(tx);
    let codes = wait_all(&mut [&mut ha, &mut hb], cancel, timeout)?;
    drain(rx, 3);
    Ok((codes[0], codes[1]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn ssh() -> Ssh {
        Ssh::new("deploy", "pc.tail.ts.net", 2222, Some("forge_test_key")).unwrap()
    }

    #[test]
    fn ssh_and_scp_lines() {
        let s = ssh();
        let a = s.ssh_args(true, SH);
        assert_eq!(&a[..8], &["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "-o", "StrictHostKeyChecking=accept-new", "-o", "ServerAliveInterval=15"]);
        let i = a.iter().position(|x| x == "-i").unwrap();
        assert!(a[i + 1].ends_with("forge_test_key") && a[i + 1].contains(".ssh"));
        assert_eq!(a[i + 3], "IdentitiesOnly=yes");
        assert_eq!(&a[a.len() - 6..], &["-p", "2222", "-C", "deploy@pc.tail.ts.net", "sh", "-s"]);
        let c = s.scp_args("dist", "forge/static/shop/abc");
        assert_eq!(&c[c.len() - 5..], &["-r", "-P", "2222", "dist", "deploy@pc.tail.ts.net:forge/static/shop/abc"]);
        let plain = Ssh::new("root", "10.0.0.5", 22, None).unwrap();
        assert!(!plain.ssh_args(false, LOAD).iter().any(|x| x == "-i" || x == "-C"));
        assert_eq!(plain.ssh_args(false, LOAD).last().unwrap(), "load");
        assert!(Ssh::new("root", "-oProxyCommand=x", 22, None).is_err());
        assert!(Ssh::new("root", "h", 22, Some("../k")).is_err());
    }

    #[test]
    fn docker_lines() {
        let b = build_args("shop-web:abc", Path::new("tmp/Dockerfile"), Path::new("proj/web"), "shop-web", "shop", "arm64");
        assert_eq!(b[..3], ["build", "--platform", "linux/arm64"]);
        assert!(b.windows(2).any(|w| w == ["--label", "forge.app=shop-web"]));
        assert!(b.windows(2).any(|w| w == ["-t", "shop-web:abc"]));
        assert_eq!(b.last().unwrap(), &Path::new("proj/web").to_string_lossy());
        assert_eq!(save_args("x:1"), ["save", "x:1"]);
        assert_eq!(push_args("r/x:1"), ["push", "r/x:1"]);
    }

    #[test]
    fn scripts_hold_values_only_in_heredocs() {
        let db = plan::prod_db("postgres", "shop-api").unwrap();
        let (body, _) = plan::env_file(&db.env_with("pw-SECRET-1"));
        let s = db_script(&db, "shop-api", &body);
        let d = s.lines().find(|l| l.contains("<<'FORGE_EOF_")).unwrap();
        let delim = d.rsplit("<<'").next().unwrap().trim_end_matches('\'').to_string();
        assert!(s.contains(&format!("\n{delim}\n)")), "heredoc closes");
        let pw_line = s.lines().position(|l| l.contains("pw-SECRET-1")).unwrap();
        let open = s.lines().position(|l| l.contains("<<'FORGE_EOF_")).unwrap();
        assert_eq!(pw_line, open + 3, "the password sits inside the heredoc only");
        assert_eq!(s.matches("pw-SECRET-1").count(), 1);
        assert!(s.contains("--label forge.db=shop-api") && s.contains("-v shop-api-postgres-data:/var/lib/postgresql/data"));
        assert!(s.contains("pg_isready"));

        let a = app_script(&AppRun { repo: "shop-web", version: "abc123", image: "shop-web:abc123", port: Some(3000), health: "/up", site: "http://shop.x.dev", http_port: 80, env_body: "API_KEY=k-SECRET\n" });
        assert_eq!(a.matches("k-SECRET").count(), 1);
        assert!(a.contains("NEW=shop-web-abc123") && a.contains("-e PORT=3000") && a.contains("'http://shop-web-abc123:3000/up'"));
        assert!(a.contains("http://shop.x.dev {\n  reverse_proxy shop-web-abc123:3000\n}"));
        assert!(a.contains("-p 80:80") && a.contains("forge-caddy") && a.contains("FORGE_SWITCHED"));
        assert!(a.contains("{{.State.Running}}") && a.contains("tail -n +6"));
        let w = app_script(&AppRun { repo: "shop-worker", version: "v1", image: "r.io/shop-worker:v1", port: None, health: "/", site: ":80", http_port: 8080, env_body: "" });
        assert!(!w.contains("reverse_proxy") && w.contains("sleep 5") && w.contains("'r.io/shop-worker'"));

        let st = static_switch_script("shop", "abc", ":80", 80);
        assert!(st.contains("ln -sfn abc \"$D/current\"") && st.contains("root * /srv/shop/current") && st.contains("try_files"));
        assert!(static_prepare_script("shop", "abc").contains("rm -rf \"$F/static/shop/abc\""));
        assert!(test_script().contains("FORGE_NOT_IN_GROUP"));
        assert_eq!(sq("it's"), r"'it'\''s'");
    }

    fn echo(text: &str) -> Command {
        platform::shell(&format!("echo {text}"))
    }

    #[test]
    fn stream_and_pipe_run_local_commands() {
        let got = Arc::new(Mutex::new(Vec::<String>::new()));
        let g = got.clone();
        let sink: Sink = Arc::new(move |l: &str| g.lock().unwrap().push(l.to_string()));
        let no = AtomicBool::new(false);
        assert_eq!(stream(echo("hello-forge"), None, &no, Duration::from_secs(20), sink.clone()).unwrap(), 0);
        assert!(got.lock().unwrap().iter().any(|l| l.contains("hello-forge")));
        // stdin goes through: `sort` reads it on every OS.
        let code = stream(Command::new("sort"), Some(b"zeta\nalpha\n".to_vec()), &no, Duration::from_secs(20), sink.clone()).unwrap();
        assert_eq!(code, 0);
        assert!(got.lock().unwrap().iter().any(|l| l == "alpha"));
        // a | b with two processes: echo's output reaches sort's stdin.
        let (ca, cb) = pipe(echo("piped-through"), Command::new("sort"), &no, Duration::from_secs(20), sink.clone()).unwrap();
        assert_eq!((ca, cb), (0, 0));
        assert!(got.lock().unwrap().iter().any(|l| l.contains("piped-through")));
        let stop = AtomicBool::new(true);
        let slow = platform::shell(if cfg!(windows) { "ping -n 20 127.0.0.1 >NUL" } else { "sleep 20" });
        assert_eq!(stream(slow, None, &stop, Duration::from_secs(30), sink).unwrap_err(), "Stopped");
    }
}
