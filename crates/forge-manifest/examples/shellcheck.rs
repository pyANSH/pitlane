//! Cross-platform probe of the built-in shell, `[`, kill, and bash discovery.
//! Prints one line per case: `PASS|FAIL <case> <detail>`; exits 1 if any case fails.

use std::time::{Duration, Instant};

use forge_manifest::shell::{self, Command};

fn main() {
    let dir = std::env::temp_dir().join(format!("forge-shellcheck-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut fails = 0;
    let mut check = |name: &str, ok: bool, detail: String| {
        println!("{} {name} {detail}", if ok { "PASS" } else { "FAIL" });
        if !ok {
            fails += 1;
        }
    };
    let cases: &[(&str, i32, &str)] = &[
        ("mkdir -p t/a && echo hello > t/a/f.txt && cat t/a/f.txt", 0, "hello\n"),
        ("export FOO=bar && echo \"v=$FOO\"", 0, "v=bar\n"),
        ("[ -f t/a/f.txt ] && echo bracket-ok", 0, "bracket-ok\n"),
        ("[ -d t/a/f.txt ] || echo not-dir", 0, "not-dir\n"),
        ("test -e t && echo test-ok", 0, "test-ok\n"),
        ("echo one | cat", 0, "one\n"),
        ("VAR=$(echo sub) && echo got-$VAR", 0, "got-sub\n"),
        ("cp t/a/f.txt t/g.txt && mv t/g.txt t/h.txt && cat t/h.txt", 0, "hello\n"),
        ("rm -rf t && test -e t || echo cleaned", 0, "cleaned\n"),
        ("exit 3", 3, ""),
        ("nosuchtool-forge --x", 127, ""),
    ];
    for (line, code, out) in cases {
        match Command::new(*line).cwd(&dir).env("PORT", "4000").output() {
            Ok(o) => check(line, o.code == *code && o.stdout == *out, format!("code={} out={:?}", o.code, o.stdout)),
            Err(e) => check(line, false, e),
        }
    }
    // `[` with no PATH: must be Forge's own.
    let o = Command::new("[ -d . ] && echo own-bracket").cwd(&dir).inherit_env(false).output().unwrap();
    check("bracket-without-path", o.stdout == "own-bracket\n", format!("{o:?}"));
    // Kill.
    let h = Command::new("sleep 30").cwd(&dir).spawn(|_, _| {}).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let t = Instant::now();
    h.kill();
    let code = h.wait();
    check("kill", code != 0 && t.elapsed() < Duration::from_secs(5), format!("code={code} in {:?}", t.elapsed()));
    // Bash.
    match shell::find_bash() {
        Ok(b) => {
            check("find-bash", true, format!("{b:?}"));
            std::fs::write(dir.join("s.sh"), "if [ \"$1\" = go ]; then echo went; fi\nexit 4\n").unwrap();
            match Command::new("s.sh go").cwd(&dir).output() {
                Ok(o) => check("script", o.stdout == "went\n" && o.code == 4, format!("{o:?}")),
                Err(e) => check("script", false, e),
            }
        }
        Err(e) => check("find-bash", false, e),
    }
    let none = shell::find_bash_with(&|_| None);
    println!("INFO no-env find_bash -> {none:?}");
    let _ = std::fs::remove_dir_all(&dir);
    std::process::exit(if fails > 0 { 1 } else { 0 });
}
