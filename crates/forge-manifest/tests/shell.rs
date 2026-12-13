use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use forge_manifest::shell::{self, Bash, Command, Stream};
use forge_manifest::{RunKind, classify};

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("forge-manifest-shell-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn classify_lines() {
    for ok in [
        "npm run dev",
        "mkdir -p a && echo hi > a/f.txt && cat a/f.txt",
        "export FOO=bar && echo \"v=$FOO\"",
        "PORT=4000 node server.js",
        "test -f x && echo y || echo n",
        "[ -f x ] && echo y",
        "echo one | cat",
        "VAR=$(echo sub) && echo got-$VAR",
        "echo 'if then fi' > notes.txt",
        "uvicorn main:app --reload --host 127.0.0.1 --port $PORT",
        "curl -fsS http://localhost:$PORT/health",
        "echo done",
        "git --version &",
    ] {
        assert_eq!(classify(ok), RunKind::Builtin, "{ok}");
    }
    for bash in [
        "if [ -f x ]; then echo y; fi",
        "for i in 1 2; do echo $i; done",
        "while true; do sleep 1; done",
        "case $X in a) echo a;; esac",
        "f() { echo hi; }; f",
        "echo a > out.log 2>&1",
        "cat <<EOF\nx\nEOF",
        "[[ -f x ]] && echo y",
    ] {
        assert!(matches!(classify(bash), RunKind::NeedsBash(_)), "{bash}: {:?}", classify(bash));
    }
    assert_eq!(
        classify(".forge/scripts/api.sh --fast"),
        RunKind::Script { path: ".forge/scripts/api.sh".into(), args: vec!["--fast".into()] }
    );
    assert_eq!(classify("bash run.bash"), RunKind::Script { path: "run.bash".into(), args: vec![] });
    assert_eq!(classify("echo x.sh"), RunKind::Builtin);
}

#[test]
fn builtin_lines_and_exit_codes() {
    let dir = tmp("builtin");
    let out = Command::new("mkdir -p a/b && echo hello > a/b/f.txt && cat a/b/f.txt").cwd(&dir).output().unwrap();
    assert_eq!(out.code, 0);
    assert_eq!(out.stdout, "hello\n");
    let out = Command::new("echo \"v=$FOO-$PORT\"").cwd(&dir).env("FOO", "bar").env("PORT", "4000").output().unwrap();
    assert_eq!(out.stdout, "v=bar-4000\n");
    let out = Command::new("exit 3").cwd(&dir).output().unwrap();
    assert_eq!(out.code, 3);
    let out = Command::new("false || echo recovered").cwd(&dir).output().unwrap();
    assert_eq!((out.code, out.stdout.as_str()), (0, "recovered\n"));
    let out = Command::new("no-such-tool-forge-xyz --x").cwd(&dir).output().unwrap();
    assert_eq!(out.code, 127);
    assert!(!out.stderr.is_empty());
    let out = Command::new("VAR=$(echo sub) && echo got-$VAR").cwd(&dir).output().unwrap();
    assert_eq!(out.stdout, "got-sub\n");
}

#[test]
fn bracket_is_builtin_test() {
    let dir = tmp("bracket");
    std::fs::write(dir.join("f.txt"), "x").unwrap();
    // No PATH at all: `[` must still work, so it can't be the system's /usr/bin/[.
    let run = |line: &str| Command::new(line).cwd(&dir).inherit_env(false).output().unwrap();
    assert_eq!(run("[ -f f.txt ] && echo yes").stdout, "yes\n");
    assert_eq!(run("[ -d f.txt ] || echo no").stdout, "no\n");
    assert_eq!(run("[ -f f.txt").code, 2);
    assert_eq!(run("test -e f.txt && echo e").stdout, "e\n");
}

#[test]
fn output_lines_arrive_in_order_per_stream() {
    let dir = tmp("lines");
    let got = Arc::new(Mutex::new(Vec::new()));
    let g = got.clone();
    let h = Command::new("echo one && echo two && echo three")
        .cwd(&dir)
        .spawn(move |s, l| g.lock().unwrap().push((s, l.to_string())))
        .unwrap();
    assert_eq!(h.wait(), 0);
    let got = got.lock().unwrap();
    let lines: Vec<&str> = got.iter().filter(|(s, _)| *s == Stream::Stdout).map(|(_, l)| l.as_str()).collect();
    assert_eq!(lines, ["one", "two", "three"]);
}

#[test]
fn kill_stops_a_long_command() {
    let dir = tmp("kill");
    let h = Command::new("sleep 30").cwd(&dir).spawn(|_, _| {}).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert!(h.is_running());
    let t = Instant::now();
    h.kill();
    let code = h.wait();
    assert!(t.elapsed() < Duration::from_secs(5), "took {:?}", t.elapsed());
    assert_ne!(code, 0);
}

/// `sh` is the child, `sleep` a grandchild holding the output pipe. Killing only the child left
/// `sleep` running and `wait()` hung until it ended.
#[cfg(unix)]
#[test]
fn kill_stops_grandchildren_too() {
    let dir = tmp("killtree");
    let h = Command::new("sh -c 'sleep 20 & wait'").cwd(&dir).spawn(|_, _| {}).unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(h.is_running());
    h.kill();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(h.wait());
    });
    assert!(rx.recv_timeout(Duration::from_secs(8)).is_ok(), "wait() hung: a grandchild kept running");
}

/// Output with no line ending must not pile up in memory without limit.
#[cfg(unix)]
#[test]
fn a_line_that_never_ends_arrives_in_pieces() {
    let dir = tmp("longline");
    let lines = Arc::new(Mutex::new(Vec::<usize>::new()));
    let l2 = lines.clone();
    let h = Command::new("sh -c 'yes aaaaaaaaa | tr -d \"\\n\" | head -c 300000'")
        .cwd(&dir)
        .spawn(move |s, l| {
            if s == Stream::Stdout {
                l2.lock().unwrap().push(l.len());
            }
        })
        .unwrap();
    assert_eq!(h.wait(), 0);
    let lines = lines.lock().unwrap();
    assert_eq!(lines.iter().sum::<usize>(), 300_000);
    assert!(lines.iter().all(|n| *n <= shell::MAX_LINE), "{lines:?}");
}

#[test]
fn needs_bash_is_refused_with_a_sentence() {
    let err = Command::new("for i in 1 2; do echo $i; done").spawn(|_, _| {}).err().unwrap();
    assert!(err.contains("Move it to a .sh script"), "{err}");
    let err = Command::new("echo hi").cwd("/definitely/not/here").spawn(|_, _| {}).err().unwrap();
    assert!(err.contains("does not exist"), "{err}");
}

#[test]
fn scripts_run_in_bash() {
    let dir = tmp("script");
    std::fs::write(dir.join("s.sh"), "if [ \"$1\" = go ]; then echo \"went $PORT\"; fi\nexit 4\n").unwrap();
    let out = Command::new("s.sh go").cwd(&dir).env("PORT", "9").output().unwrap();
    assert_eq!(out.stdout, "went 9\n", "{out:?}");
    assert_eq!(out.code, 4);
}

#[test]
fn bash_discovery() {
    match shell::find_bash().unwrap() {
        Bash::Native(p) => assert!(p.is_file()),
        Bash::Wsl(_) => panic!("not on Windows"),
    }
    let none = shell::find_bash_with(&|_| None);
    // On Linux /bin/bash exists even with no PATH.
    assert!(none.is_ok() || none.unwrap_err().contains("bash"));
    let b = Bash::Native(PathBuf::from("/x y/bash"));
    assert_eq!(shell::script_line("bash a.sh 1", &b), "'/x y/bash' a.sh 1");
    assert_eq!(shell::script_line("a.sh", &Bash::Wsl("C:\\W\\wsl.exe".into())), "'C:\\W\\wsl.exe' bash a.sh");
}
