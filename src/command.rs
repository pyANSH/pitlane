//! What a service command needs to run on this OS (pure: no files, no processes; tests run on every OS).
//!
//! Linux and macOS run every command as typed through `$SHELL -lc`, so nothing here changes them. Windows runs
//! commands through `cmd.exe`, which doesn't understand what a command written on a Mac (or by a coding agent) often
//! uses: `PORT=3000 next dev`, `bash x.sh`, `./x.sh`, `$VAR`, `export`, `'quotes'`, `;`, a trailing `&`. A command is
//! classified into a [`Plan`]: run as typed, run with its leading `NAME=value` pairs moved into the environment, or
//! hand it to a POSIX shell (Git for Windows' bash). [`launch`] turns that into what to start.

/// How a command can run on Windows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plan {
    /// Nothing Unix-specific: `cmd.exe` runs it as typed.
    Plain,
    /// Leading `NAME=value` pairs (also after `&&`, and after `env`): they go into the child's environment and `rest`
    /// runs as typed.
    EnvPrefix { vars: Vec<(String, String)>, rest: String },
    /// Needs a POSIX shell. `sure: false` means `cmd.exe` may still manage (parentheses, single quotes): with no POSIX
    /// shell around it runs as today instead of failing.
    NeedsPosix { why: String, sure: bool },
}

/// What the supervisor starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Launch {
    /// `platform::shell(line)` with `vars` added to the environment last (they win, as in a shell).
    Shell { line: String, vars: Vec<(String, String)> },
    /// `<posix shell> -lc <line>`.
    Posix { line: String, why: String },
    /// Can't run here; the sentence says why and the two ways out.
    Fail(String),
}

/// Programs Windows doesn't have (or has with a different meaning: `find`, `sort`, `time`, `date`, `timeout`).
const UNIX_ONLY: &[&str] = &[
    "export", "unset", "source", ".", "alias", "exec", "nohup", "trap", "wait", "sleep", "kill", "killall", "pkill", "rm",
    "cp", "mv", "ln", "cat", "ls", "touch", "chmod", "chown", "grep", "egrep", "fgrep", "sed", "awk", "gawk", "xargs",
    "head", "tail", "tee", "sort", "uniq", "wc", "cut", "tr", "find", "test", "[", "[[", "true", "false", "printf",
    "readlink", "dirname", "basename", "realpath", "which", "command", "eval", "uname", "envsubst", "sudo", "open", "time",
    "nice", "ionice", "timeout", "yes", "seq", "date", "pwd", "let", "local", "declare", "read", "shift", "ulimit",
    "umask", "lsof", "ps",
];

/// POSIX shells: the command is a script for one of them.
const SHELLS: &[&str] = &["bash", "sh", "zsh", "dash", "ksh", "ash"];

/// Programs whose double-quoted arguments are another interpreter's text (a container's shell, PowerShell, cmd):
/// `$` inside those quotes is theirs, not ours. Forge itself builds `docker exec … sh -c "eval \"$X\""` on Windows.
const PASSTHROUGH: &[&str] = &["docker", "podman", "nerdctl", "kubectl", "ssh", "wsl", "powershell", "pwsh", "cmd"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    And,
    Or,
    Pipe,
    Semi,
    Amp,
    Paren,
    /// `>file`, `<file`: a target word follows.
    Redir,
    /// `>&2`, `2>&1`: no target.
    Dup,
    HereDoc,
    BashOnly,
    Newline,
    Comment,
}

#[derive(Clone, Debug, Default)]
struct Word {
    /// After quote removal (POSIX rules; a backslash outside quotes stays: it is a Windows path separator).
    text: String,
    start: usize,
    end: usize,
    single: bool,
    /// `$x`, `${x}`, `$(…)` or a backtick outside double quotes.
    var: bool,
    /// The same inside double quotes.
    dq_var: bool,
    /// `~` or `~/…` at the start, unquoted.
    tilde: bool,
}

impl Word {
    /// `NAME=` at the start, unquoted: the length of `NAME`.
    fn assign(&self, line: &str) -> Option<usize> {
        let raw = &line[self.start..self.end];
        let n = raw.find('=')?;
        let name = &raw[..n];
        let ok = !name.is_empty() && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        ok.then_some(n)
    }
}

#[derive(Clone, Debug)]
enum Tok {
    W(Word),
    Op(Op),
}

/// Splits a command line into words and operators. `None`: an unfinished quote (left to `cmd.exe`, as today).
fn lex(line: &str) -> Option<Vec<Tok>> {
    let b: Vec<(usize, char)> = line.char_indices().collect();
    let n = b.len();
    let at = |i: usize| b.get(i).map(|x| x.1);
    let pos = |i: usize| b.get(i).map(|x| x.0).unwrap_or(line.len());
    let mut toks = vec![];
    let mut cur: Option<Word> = None;
    let flush = |cur: &mut Option<Word>, toks: &mut Vec<Tok>, end: usize| {
        if let Some(mut w) = cur.take() {
            w.end = end;
            toks.push(Tok::W(w));
        }
    };
    let start_word = |cur: &mut Option<Word>, p: usize| {
        if cur.is_none() {
            *cur = Some(Word { start: p, ..Default::default() });
        }
    };
    let var_start = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || "_{(?@*#!$".contains(c));
    // A file-descriptor number glued to a redirection (`2>`, `1>&2`): not a word of its own.
    let fd_only = |cur: &Option<Word>, line: &str, p: usize| cur.as_ref().is_some_and(|w| !line[w.start..p].is_empty() && line[w.start..p].chars().all(|c| c.is_ascii_digit()));
    let mut i = 0;
    while i < n {
        let (p, c) = b[i];
        match c {
            ' ' | '\t' | '\r' => {
                flush(&mut cur, &mut toks, p);
                i += 1;
            }
            '\n' => {
                flush(&mut cur, &mut toks, p);
                toks.push(Tok::Op(Op::Newline));
                i += 1;
            }
            '\'' => {
                start_word(&mut cur, p);
                let close = (i + 1..n).find(|&j| b[j].1 == '\'')?;
                let w = cur.as_mut().unwrap();
                w.single = true;
                w.text.extend(b[i + 1..close].iter().map(|x| x.1));
                i = close + 1;
            }
            '"' => {
                start_word(&mut cur, p);
                let w = cur.as_mut().unwrap();
                i += 1;
                loop {
                    let c2 = at(i)?;
                    match c2 {
                        '"' => {
                            i += 1;
                            break;
                        }
                        '\\' if at(i + 1).is_some_and(|x| "$`\"\\\n".contains(x)) => {
                            w.text.push(at(i + 1).unwrap());
                            i += 2;
                        }
                        '$' if var_start(at(i + 1)) => {
                            w.dq_var = true;
                            w.text.push('$');
                            i += 1;
                        }
                        '`' => {
                            w.dq_var = true;
                            w.text.push('`');
                            i += 1;
                        }
                        _ => {
                            w.text.push(c2);
                            i += 1;
                        }
                    }
                }
            }
            '$' | '`' => {
                start_word(&mut cur, p);
                let w = cur.as_mut().unwrap();
                if c == '`' || var_start(at(i + 1)) {
                    w.var = true;
                }
                w.text.push(c);
                i += 1;
            }
            '~' if cur.is_none() && at(i + 1).is_none_or(|x| x == '/' || x == '\\' || x.is_whitespace()) => {
                start_word(&mut cur, p);
                let w = cur.as_mut().unwrap();
                w.tilde = true;
                w.text.push('~');
                i += 1;
            }
            '#' if cur.is_none() => {
                toks.push(Tok::Op(Op::Comment));
                return Some(toks);
            }
            '&' => {
                flush(&mut cur, &mut toks, p);
                match at(i + 1) {
                    Some('&') => {
                        toks.push(Tok::Op(Op::And));
                        i += 2;
                    }
                    Some('>') => {
                        toks.push(Tok::Op(Op::BashOnly)); // `&>file`
                        i += 2;
                        if at(i) == Some('>') {
                            i += 1;
                        }
                    }
                    _ => {
                        toks.push(Tok::Op(Op::Amp));
                        i += 1;
                    }
                }
            }
            '|' => {
                flush(&mut cur, &mut toks, p);
                match at(i + 1) {
                    Some('|') => {
                        toks.push(Tok::Op(Op::Or));
                        i += 2;
                    }
                    Some('&') => {
                        toks.push(Tok::Op(Op::BashOnly)); // `|&`
                        i += 2;
                    }
                    _ => {
                        toks.push(Tok::Op(Op::Pipe));
                        i += 1;
                    }
                }
            }
            ';' => {
                flush(&mut cur, &mut toks, p);
                toks.push(Tok::Op(Op::Semi));
                i += 1;
                while at(i) == Some(';') {
                    i += 1;
                }
            }
            '(' | ')' => {
                flush(&mut cur, &mut toks, p);
                toks.push(Tok::Op(Op::Paren));
                i += 1;
            }
            '<' => {
                if fd_only(&cur, line, p) {
                    cur = None;
                }
                flush(&mut cur, &mut toks, p);
                if at(i + 1) == Some('<') {
                    toks.push(Tok::Op(Op::HereDoc));
                    i += 2;
                    while matches!(at(i), Some('<' | '-')) {
                        i += 1;
                    }
                } else if at(i + 1) == Some('(') {
                    toks.push(Tok::Op(Op::BashOnly)); // `<(…)` process substitution
                    i += 1;
                } else {
                    toks.push(Tok::Op(Op::Redir));
                    i += 1;
                }
            }
            '>' => {
                if fd_only(&cur, line, p) {
                    cur = None;
                }
                flush(&mut cur, &mut toks, p);
                i += 1;
                if matches!(at(i), Some('>' | '|')) {
                    i += 1;
                }
                if at(i) == Some('(') {
                    toks.push(Tok::Op(Op::BashOnly));
                    continue;
                }
                if at(i) == Some('&') {
                    i += 1;
                    while at(i).is_some_and(|x| x.is_ascii_digit() || x == '-') {
                        i += 1;
                    }
                    toks.push(Tok::Op(Op::Dup));
                } else {
                    toks.push(Tok::Op(Op::Redir));
                }
            }
            _ => {
                start_word(&mut cur, p);
                cur.as_mut().unwrap().text.push(c);
                i += 1;
            }
        }
    }
    flush(&mut cur, &mut toks, pos(n));
    Some(toks)
}

/// A program's bare name: lower case, no folder, no `.exe`.
fn bare(p: &str) -> String {
    let l = p.rsplit(['/', '\\']).next().unwrap_or(p).to_ascii_lowercase();
    l.strip_suffix(".exe").map(String::from).unwrap_or(l)
}

/// `C:\…`, `C:/…`, `\\server\…`: a Windows path, which `cmd.exe` runs.
fn windows_path(p: &str) -> bool {
    let c: Vec<char> = p.chars().take(3).collect();
    (c.len() >= 2 && c[0].is_ascii_alphabetic() && c[1] == ':') || p.starts_with("\\\\")
}

/// One command between `&&`, `||`, `|`, `;`, `&`, newlines.
struct Segment<'a> {
    /// The operator before it (`None` for the first).
    after: Option<Op>,
    words: Vec<&'a Word>,
    /// Redirection targets before the program (`>out cmd`): checked, never the program.
    pre: Vec<&'a Word>,
}

fn segments(toks: &[Tok]) -> (Vec<Segment<'_>>, Vec<Op>) {
    let mut segs = vec![Segment { after: None, words: vec![], pre: vec![] }];
    let mut ops = vec![];
    let mut target = false; // the next word is a redirection's target or a here-doc word
    for t in toks {
        match t {
            Tok::W(w) => {
                let seg = segs.last_mut().unwrap();
                if std::mem::take(&mut target) && seg.words.is_empty() {
                    seg.pre.push(w);
                } else {
                    seg.words.push(w);
                }
            }
            Tok::Op(o @ (Op::And | Op::Or | Op::Pipe | Op::Semi | Op::Amp | Op::Newline)) => {
                ops.push(*o);
                target = false;
                segs.push(Segment { after: Some(*o), words: vec![], pre: vec![] });
            }
            Tok::Op(o @ (Op::Redir | Op::HereDoc)) => {
                ops.push(*o);
                target = true;
            }
            Tok::Op(o) => ops.push(*o),
        }
    }
    (segs, ops)
}

/// Where a segment's leading `NAME=value` words may go on Windows.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// The whole line is this one command: into the child's environment.
    Hoist,
    /// The last command, after `&&`: `set "K=V"&& ` in front of it has the same meaning in cmd.exe (nothing follows
    /// that could see it). Still a POSIX shell first when there is one.
    SetBefore,
    /// Anywhere else a pair applies to its own command only, which cmd.exe can't express.
    Posix,
}

/// Leading `NAME=value` words of a command (POSIX: they apply to that command only). True when there was one.
fn take_assigns(line: &str, scope: Scope, w: &mut std::iter::Peekable<std::slice::Iter<&Word>>, f: &mut Found) -> bool {
    let mut any = false;
    while let Some(x) = w.peek() {
        let Some(n) = x.assign(line) else { break };
        any = true;
        // bash expands an unquoted `~` at the start of a value and after each `:` (`A=x:~/y`); cmd.exe doesn't.
        let raw = &line[x.start + n + 1..x.end];
        let (k, v) = (x.text[..n].to_string(), x.text[n + 1..].to_string());
        if x.var || x.dq_var || x.tilde || raw.starts_with('~') || raw.contains(":~") {
            f.sure("a variable whose value uses `$` or `~`");
        } else {
            match scope {
                Scope::Hoist => {
                    match f.vars.iter().find(|(a, _)| *a == k) {
                        Some((_, old)) if *old != v => f.sure(format!("{k} set twice")),
                        Some(_) => {}
                        None => f.vars.push((k, v)),
                    }
                    f.edits.push((x.start, cut_end(line, x.end), String::new()));
                }
                Scope::SetBefore if !v.contains(['%', '"', '\n']) => {
                    f.unsure("a `NAME=value` in front of a later command");
                    f.quotes.push((x.start, cut_end(line, x.end), format!("set \"{k}={v}\"&& ")));
                }
                _ => f.sure("a `NAME=value` that belongs to one command of several"),
            }
        }
        w.next();
    }
    any
}

/// What [`analyse`] found.
#[derive(Default, Debug)]
struct Found {
    vars: Vec<(String, String)>,
    /// Byte ranges to drop (hoisted `NAME=value` words and `env`) or replace (single quotes for cmd).
    edits: Vec<(usize, usize, String)>,
    /// Rewrites only for cmd.exe when no POSIX shell is there (`'x'` -> `"x"`, `set "K=V"&& `).
    quotes: Vec<(usize, usize, String)>,
    sure: Option<String>,
    unsure: Option<String>,
}

impl Found {
    fn sure(&mut self, why: impl Into<String>) {
        if self.sure.is_none() {
            self.sure = Some(why.into());
        }
    }
    fn unsure(&mut self, why: impl Into<String>) {
        if self.unsure.is_none() {
            self.unsure = Some(why.into());
        }
    }
}

/// End of a word plus the blanks after it: what to cut when the word goes.
fn cut_end(line: &str, end: usize) -> usize {
    end + line[end..].len() - line[end..].trim_start_matches([' ', '\t']).len()
}

fn analyse(line: &str) -> Option<Found> {
    let toks = lex(line)?;
    let (segs, ops) = segments(&toks);
    let mut f = Found::default();
    for o in ops {
        match o {
            Op::Semi => f.sure("`;` between commands"),
            Op::Amp => f.sure("`&` (runs something in the background)"),
            Op::HereDoc => f.sure("a here-document (`<<`)"),
            Op::BashOnly => f.sure("bash-only redirection"),
            Op::Newline => f.sure("several lines"),
            Op::Comment => f.sure("a `#` comment"),
            Op::Paren => f.unsure("parentheses"),
            Op::And | Op::Or | Op::Pipe | Op::Redir | Op::Dup => {}
        }
    }
    let last = segs.len() - 1;
    for (i, seg) in segs.iter().enumerate() {
        let mut w = seg.words.iter().peekable();
        let scope = match (seg.after, i == last) {
            (None, true) => Scope::Hoist,
            (Some(Op::And), true) => Scope::SetBefore,
            _ => Scope::Posix,
        };
        let assigned = take_assigns(line, scope, &mut w, &mut f);
        let Some(prog) = w.next() else {
            if assigned {
                f.sure("it only sets variables");
            }
            continue;
        };
        let mut prog = *prog;
        if bare(&prog.text) == "env" && !prog.var && !prog.dq_var {
            if scope == Scope::Hoist {
                f.edits.push((prog.start, cut_end(line, prog.end), String::new()));
            } else {
                f.sure("`env` in front of one command of several");
            }
            take_assigns(line, scope, &mut w, &mut f);
            match w.next() {
                Some(p) if !p.text.starts_with('-') => prog = p,
                _ => {
                    f.sure("`env`, which Windows doesn't have");
                    continue;
                }
            }
        }
        let name = bare(&prog.text);
        let t = prog.text.as_str();
        if SHELLS.contains(&name.as_str()) {
            f.sure(format!("it runs {name}"));
        } else if name.ends_with(".sh") {
            f.sure("it runs a .sh script");
        } else if (t.contains('/') && !windows_path(t)) || prog.tilde {
            f.sure(format!("it runs `{t}` by a Unix path"));
        } else if UNIX_ONLY.contains(&name.as_str()) && !prog.single && !(name == "." && t != ".") {
            f.sure(format!("`{name}`, which Windows doesn't have"));
        } else if name == "mkdir" && seg.words.iter().any(|x| x.text == "-p") {
            f.sure("`mkdir -p`");
        } else if name == "set" && seg.words.get(1).is_some_and(|x| x.text.starts_with(['-', '+'])) {
            f.sure("`set` with shell options");
        }
        let passthrough = PASSTHROUGH.contains(&name.as_str());
        for x in std::iter::once(&prog).chain(w).chain(seg.pre.iter()) {
            if x.var || (x.dq_var && !passthrough) {
                f.sure("`$` variables");
            }
            if x.tilde {
                f.sure("`~` for the home folder");
            }
            if x.text.starts_with("/dev/") {
                f.sure("`/dev/null`");
            }
            if x.single {
                match cmd_arg(&x.text) {
                    Some(q) => {
                        f.unsure("single quotes");
                        f.quotes.push((x.start, x.end, q));
                    }
                    // cmd.exe would hand the program something else (`%` expands even in quotes): never that.
                    None => f.sure("single quotes around text cmd.exe would change (`%`, or `\"` next to `&|<>^`)"),
                }
            }
        }
    }
    Some(f)
}

/// A single-quoted word in double quotes for cmd.exe and the program's own argument parsing (`'x y'` -> `"x y"`,
/// `'say "hi"'` -> `"say \"hi\""`). `None` when cmd.exe would still act on part of it: `%VAR%` expands even inside
/// quotes, and `\"` ends cmd's quoting, which would leave a `&`, `|`, `<`, `>` or `^` outside.
fn cmd_arg(text: &str) -> Option<String> {
    if text.contains('%') {
        return None;
    }
    let q = crate::platform::msvc_quote(text);
    let mut inside = false;
    for c in q.chars() {
        match c {
            '"' => inside = !inside,
            '&' | '|' | '<' | '>' | '^' if !inside => return None,
            _ => {}
        }
    }
    Some(q)
}

/// Windows only: why a service can't start here (it needs a Unix shell and there is none), for `diagnose`.
pub fn shell_hint(cmd: &str, windows: bool, exists: &dyn Fn(&str) -> bool, have_posix: &mut dyn FnMut() -> bool) -> Option<String> {
    if !windows {
        return None;
    }
    match launch(cmd, true, exists, have_posix) {
        Launch::Fail(s) => Some(s),
        _ => None,
    }
}

/// The line with `edits` applied (sorted, non-overlapping by construction).
fn apply(line: &str, edits: &[(usize, usize, String)]) -> String {
    let mut e: Vec<&(usize, usize, String)> = edits.iter().collect();
    e.sort_by_key(|x| x.0);
    let mut out = String::new();
    let mut at = 0;
    for (s, end, with) in e {
        if *s < at {
            continue;
        }
        out.push_str(&line[at..*s]);
        out.push_str(with);
        at = *end;
    }
    out.push_str(&line[at..]);
    out.trim().to_string()
}

/// How `cmd` can run on Windows (the analysis is the same on every OS; [`launch`] only uses it on Windows).
pub fn classify(cmd: &str) -> Plan {
    let Some(f) = analyse(cmd) else { return Plan::Plain };
    if let Some(why) = f.sure {
        return Plan::NeedsPosix { why, sure: true };
    }
    if let Some(why) = f.unsure {
        return Plan::NeedsPosix { why, sure: false };
    }
    if f.vars.is_empty() {
        return Plan::Plain;
    }
    Plan::EnvPrefix { rest: apply(cmd, &f.edits), vars: f.vars }
}

/// For a command that might need a POSIX shell (`sure: false`) when there is none: what `cmd.exe` runs instead
/// (`'x'` becomes `"x"`, leading `NAME=value` pairs go into the environment).
fn cmd_fallback(cmd: &str) -> (Vec<(String, String)>, String) {
    match analyse(cmd) {
        Some(f) => (f.vars.clone(), apply(cmd, &[f.edits, f.quotes].concat())),
        None => (vec![], cmd.to_string()),
    }
}

/// `./gradlew bootRun`, `node_modules/.bin/vite`, `bin/dev`: a program named by a Unix-style relative path. When a
/// Windows twin is there (`gradlew.bat`, `vite.cmd`, `dev.exe`), name that one with backslashes so `cmd.exe` runs it.
/// `exists` answers for a path relative to the service's folder.
pub fn windows_twins(cmd: &str, exists: &dyn Fn(&str) -> bool) -> String {
    let Some(toks) = lex(cmd) else { return cmd.to_string() };
    let (segs, _) = segments(&toks);
    let mut edits = vec![];
    for seg in &segs {
        let Some(p) = seg.words.iter().find(|w| w.assign(cmd).is_none() && bare(&w.text) != "env") else { continue };
        let t = &p.text;
        if !t.contains('/') || t.starts_with('/') || windows_path(t) || p.var || p.dq_var || p.tilde || t.to_ascii_lowercase().ends_with(".sh") {
            continue;
        }
        let win = t.replace('/', "\\");
        let low = win.to_ascii_lowercase();
        let found = if [".exe", ".cmd", ".bat", ".com"].iter().any(|e| low.ends_with(e)) {
            exists(&win).then(|| win.clone())
        } else {
            [".cmd", ".bat", ".exe", ".com"].iter().map(|e| format!("{win}{e}")).find(|p| exists(p))
        };
        if let Some(w) = found {
            edits.push((p.start, p.end, if w.contains(' ') { format!("\"{w}\"") } else { w }));
        }
    }
    if edits.is_empty() { cmd.to_string() } else { apply(cmd, &edits) }
}

/// The sentence a start fails with when a command needs a POSIX shell and this computer has none.
pub fn no_shell_sentence(why: &str) -> String {
    format!(
        "This command needs a Unix shell ({why}) and this computer has none: install Git for Windows (it brings bash), or let Forge run your projects inside WSL: Settings > Where Forge runs"
    )
}

/// What to start for `cmd`. `windows: false` is always "as typed" (Linux and macOS never change). `exists` checks a
/// path relative to the service's folder; `have_posix` is asked only when a POSIX shell would be used.
pub fn launch(cmd: &str, windows: bool, exists: &dyn Fn(&str) -> bool, have_posix: &mut dyn FnMut() -> bool) -> Launch {
    if !windows {
        return Launch::Shell { line: cmd.to_string(), vars: vec![] };
    }
    let twin = windows_twins(cmd, exists);
    match classify(&twin) {
        Plan::Plain => Launch::Shell { line: twin, vars: vec![] },
        Plan::EnvPrefix { vars, rest } => Launch::Shell { line: rest, vars },
        Plan::NeedsPosix { why, sure } => {
            if have_posix() {
                // The original text: the backslash twins are for cmd, bash would read `.\x` as `.x`.
                Launch::Posix { line: cmd.to_string(), why }
            } else if !sure {
                let (vars, line) = cmd_fallback(&twin);
                Launch::Shell { line, vars }
            } else {
                Launch::Fail(no_shell_sentence(&why))
            }
        }
    }
}

/// Package.json scripts a command runs through npm, pnpm or yarn (`npm run dev`, `npm start`, `pnpm dev`,
/// `yarn run dev`), each with the folder it runs in relative to the command's own (`cd web && npm run dev` -> `web`).
/// Bun runs scripts in its own shell, which understands them already.
fn script_runs(cmd: &str) -> Vec<(String, String)> {
    const NOT_SCRIPTS: &[&str] = &["install", "i", "ci", "add", "exec", "dlx", "x", "create", "workspace", "workspaces", "remove", "rm", "up", "upgrade", "update", "why", "list", "ls", "init", "link", "outdated", "audit", "config", "info"];
    let Some(toks) = lex(cmd) else { return vec![] };
    let (segs, _) = segments(&toks);
    let mut dir = String::new();
    let mut out = vec![];
    for seg in &segs {
        let words: Vec<&str> = seg.words.iter().filter(|w| w.assign(cmd).is_none()).map(|w| w.text.as_str()).collect();
        if words.first().map(|w| bare(w)).as_deref() == Some("cd") {
            if let Some(d) = words[1..].iter().rev().find(|w| !w.starts_with('/') || w.len() > 2) {
                let d = d.replace('\\', "/");
                dir = if dir.is_empty() || d.starts_with('/') || windows_path(&d) { d } else { format!("{dir}/{d}") };
            }
            continue;
        }
        let mut w = words.iter().copied().filter(|t| !t.starts_with('-'));
        let tool = w.next().map(bare);
        let (a, b) = (w.next(), w.next());
        let script = match (tool.as_deref(), a, b) {
            (Some("npm" | "pnpm" | "yarn"), Some("run" | "run-script"), Some(s)) => s,
            (Some("npm"), Some(s @ ("start" | "test" | "restart" | "stop")), _) => s,
            (Some("pnpm" | "yarn"), Some(s), _) if !NOT_SCRIPTS.contains(&s) => s,
            _ => continue,
        };
        out.push((dir.clone(), script.to_string()));
    }
    out
}

/// The package.json script a command runs (the last one: `npm install && npm run dev`) and its folder relative to
/// the command's (`""` = the same).
pub fn package_script(cmd: &str) -> Option<(String, String)> {
    script_runs(cmd).pop()
}

/// The scripts npm runs for `start`: itself, its `pre`/`post` hooks, and the scripts those run in the same folder
/// (`npm run build && npm run serve`), each once.
pub fn reachable_scripts(scripts: &std::collections::BTreeMap<String, String>, start: &str) -> Vec<(String, String)> {
    let mut todo = vec![start.to_string()];
    let mut out: Vec<(String, String)> = vec![];
    while let Some(n) = todo.pop() {
        for name in [format!("pre{n}"), n.clone(), format!("post{n}")] {
            if out.iter().any(|(x, _)| *x == name) {
                continue;
            }
            if let Some(body) = scripts.get(&name) {
                out.push((name.clone(), body.clone()));
                todo.extend(script_runs(body).into_iter().filter(|(d, _)| d.is_empty()).map(|(_, s)| s));
            }
        }
        if out.len() > 50 {
            break;
        }
    }
    out
}

/// A script written for cmd.exe: `set X=1&& …`, `%VAR%`, `.\x`, a `.cmd`/`.bat`, or a cmd builtin like `del`,
/// `copy`, `if exist`. Under a POSIX shell it would mean something else.
pub fn cmd_style(body: &str) -> bool {
    const CMD_ONLY: &[&str] = &["del", "erase", "copy", "xcopy", "robocopy", "rmdir", "rd", "move", "ren", "rename", "type", "if", "call", "start", "md", "cls", "title", "setlocal", "endlocal"];
    let has_pct_var = |t: &str| {
        let parts: Vec<&str> = t.split('%').collect();
        parts.len() >= 3 && parts[1..parts.len() - 1].iter().any(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    };
    let Some(toks) = lex(body) else { return body.contains('%') };
    let (segs, _) = segments(&toks);
    segs.iter().any(|seg| {
        let Some(p) = seg.words.first() else { return false };
        let name = bare(&p.text);
        (name == "set" && seg.words.get(1).is_some_and(|w| w.text.contains('=') && !w.text.starts_with(['-', '+'])))
            || CMD_ONLY.contains(&name.as_str())
            || name.ends_with(".cmd")
            || name.ends_with(".bat")
            || p.text.starts_with(".\\")
            || seg.words.iter().any(|w| has_pct_var(&w.text))
    })
}

/// Whether npm should run a package's scripts with a POSIX shell (`npm_config_script_shell`), which then applies to
/// every script it runs, hooks and nested runs included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptShell {
    /// Every reachable script runs in cmd.exe as it is.
    NotNeeded,
    /// `script` needs a Unix shell (`why`) and none of the reachable scripts is written for cmd.exe.
    Needed { script: String, why: String },
    /// `script` needs a Unix shell but `cmd_script` is written for cmd.exe: setting it would break that one.
    Mixed { script: String, why: String, cmd_script: String },
}

pub fn script_shell(scripts: &std::collections::BTreeMap<String, String>, start: &str) -> ScriptShell {
    let reach = reachable_scripts(scripts, start);
    let needs = reach.iter().find_map(|(n, b)| match classify(b) {
        Plan::Plain => None,
        Plan::EnvPrefix { .. } => Some((n.clone(), "`NAME=value` before the command".to_string())),
        Plan::NeedsPosix { why, .. } => Some((n.clone(), why)),
    });
    let Some((script, why)) = needs else { return ScriptShell::NotNeeded };
    match reach.iter().find(|(_, b)| cmd_style(b)) {
        Some((c, _)) => ScriptShell::Mixed { script, why, cmd_script: c.clone() },
        None => ScriptShell::Needed { script, why },
    }
}

/// The program a command runs, after any `NAME=value` pairs and `env` (for "is it installed?" checks).
pub fn program(cmd: &str) -> Option<String> {
    let toks = lex(cmd)?;
    let (segs, _) = segments(&toks);
    let w = segs.first()?.words.iter().find(|w| w.assign(cmd).is_none() && w.text != "env")?;
    Some(w.text.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    /// (command, expected): "plain", "env:<rest>", "posix" (sure), "maybe" (unsure).
    const TABLE: &[(&str, &str)] = &[
        ("npm run dev", "plain"),
        ("npm start", "plain"),
        ("pnpm dev", "plain"),
        ("pnpm --filter web dev", "plain"),
        ("yarn dev", "plain"),
        ("yarn workspace api start", "plain"),
        ("bun run dev", "plain"),
        ("bun --hot src/index.ts", "plain"),
        ("npx vite --host 127.0.0.1", "plain"),
        ("npm run dev -- --port 5180 --strictPort", "plain"),
        ("npm install && npm run dev", "plain"),
        ("npm ci && npm run build && npm start", "plain"),
        ("cd web && npm run dev", "plain"),
        ("cd apps/api && pnpm dev", "plain"),
        ("next dev -p 3005", "plain"),
        ("vite", "plain"),
        ("node server.js", "plain"),
        ("node --watch src/index.js", "plain"),
        ("node -e \"console.log(process.env.MSG)\"", "plain"),
        ("node -e \"console.log('hi there')\"", "plain"),
        ("tsx watch src/index.ts", "plain"),
        ("npx cross-env NODE_ENV=development node app.js", "plain"),
        ("uvicorn main:app --reload --host 127.0.0.1 --port 8002", "plain"),
        ("uv run uvicorn app.main:app --reload", "plain"),
        ("poetry run python manage.py runserver", "plain"),
        ("python manage.py runserver 127.0.0.1:8001", "plain"),
        ("python -m http.server 8090 --bind 127.0.0.1 --directory public", "plain"),
        ("flask --app app run --debug --port 5001", "plain"),
        ("streamlit run app.py --server.port 8501", "plain"),
        ("go run .", "plain"),
        ("go run ./cmd/server", "plain"),
        ("air", "plain"),
        ("cargo run", "plain"),
        ("cargo run --bin api -- --port 4000", "plain"),
        ("cargo watch -x run", "plain"),
        ("docker compose up", "plain"),
        ("docker compose -f compose.dev.yml up --build", "plain"),
        ("php artisan serve --port 8010", "plain"),
        ("php -S 127.0.0.1:8011 -t public", "plain"),
        ("rails s", "plain"),
        ("bundle exec rails server -p 3010", "plain"),
        ("ruby bin/rails server -p 3010", "plain"),
        ("mix phx.server", "plain"),
        ("dotnet watch", "plain"),
        ("dotnet watch run --project src/Api", "plain"),
        ("gradlew.bat bootRun", "plain"),
        ("mvnw.cmd spring-boot:run", "plain"),
        ("hugo server --port 1313", "plain"),
        ("deno task dev", "plain"),
        ("jupyter lab --no-browser --port 8888 --ServerApp.token=\"\"", "plain"),
        ("\"C:\\Program Files\\nodejs\\node.exe\" server.js", "plain"),
        ("C:\\tools\\redis\\redis-server.exe --port 6390", "plain"),
        ("node \"C:\\Users\\Me\\My Projects\\app\\server.js\"", "plain"),
        ("node \"/home/me/my app/server.js\"", "plain"),
        ("set NODE_ENV=production&& node server.js", "plain"),
        ("echo %PATH%", "plain"),
        ("npm run dev > out.log 2>&1", "plain"),
        ("npm run dev 2>&1 | findstr ready", "plain"),
        ("mkdir logs && node app.js", "plain"),
        ("echo hello", "plain"),
        // Forge's own lines (devtools, AWS tunnels) on Windows.
        ("docker exec -i -e FORGE_DC=web -e FORGE_DC_CMD abc123 sh -c \"eval \\\"$FORGE_DC_CMD\\\"\"", "plain"),
        ("\"C:\\Program Files\\Amazon\\AWSCLIV2\\aws.exe\" ssm start-session --target i-1 --parameters \"{\\\"portNumber\\\":[\\\"5432\\\"]}\"", "plain"),
        ("powershell -NoProfile -Command \"$env:FOO; Start-Sleep 5\"", "plain"),
        ("PORT=3000 next dev", "env:next dev"),
        ("NODE_ENV=development node app.js", "env:node app.js"),
        ("FOO=bar npm run dev", "env:npm run dev"),
        ("A=1 B=\"two words\" C='x y' node app.js", "env:node app.js"),
        ("EMPTY= node app.js", "env:node app.js"),
        ("EMPTY=\"\" node app.js", "env:node app.js"),
        ("env PORT=4000 node app.js", "env:node app.js"),
        // A pair in front of a later command applies to that command only (P2 review item 1).
        ("npm install && PORT=3000 next dev", "maybe"),
        ("cd web && VITE_API=http://127.0.0.1:4000 npm run dev", "maybe"),
        ("npm ci && NODE_ENV=production next build", "maybe"),
        ("NODE_ENV=production npm ci && next build", "posix"),
        ("npm ci && NODE_ENV=production next build | tee b.log", "posix"),
        ("npm ci || NODE_ENV=production next build", "posix"),
        ("npm ci && env NODE_ENV=production next build", "posix"),
        ("npm ci && A=\"say \\\"hi\\\"\" node a.js", "posix"),
        ("A=x:~/y node app.js", "posix"),
        ("A=~ node app.js", "posix"),
        ("A='~/y' node app.js", "env:node app.js"),
        ("A=x~y node app.js", "env:node app.js"),
        // Single quotes cmd.exe can't pass on unchanged (item 3).
        ("node -e 'console.log(\"100%\")'", "posix"),
        ("echo '%PATH%'", "posix"),
        ("node -e 'say \"hi > there'", "posix"),
        ("DATABASE_URL=postgres://u:p@127.0.0.1:5432/db?sslmode=disable uvicorn main:app", "env:uvicorn main:app"),
        ("PYTHONPATH=src python -m app", "env:python -m app"),
        ("bash ../.local-dev/api.sh", "posix"),
        ("LINKS_SCHEMA=a LINKS_TENANT_ID=b bash ../x.sh", "posix"),
        ("sh -c \"npm run dev\"", "posix"),
        ("zsh start.zsh", "posix"),
        ("./x.sh", "posix"),
        ("scripts/dev.sh --watch", "posix"),
        ("start.sh", "posix"),
        ("./gradlew bootRun", "posix"),
        ("./mvnw spring-boot:run", "posix"),
        ("bin/rails server -p 3010", "posix"),
        ("bin/dev", "posix"),
        ("/usr/local/bin/redis-server --port 6390", "posix"),
        ("~/bin/serve", "posix"),
        ("export A=b && npm run dev", "posix"),
        ("source .venv/bin/activate && python app.py", "posix"),
        (". venv/bin/activate && flask run", "posix"),
        ("npm run build ; npm start", "posix"),
        ("npm run worker & npm run web", "posix"),
        ("npm run dev &", "posix"),
        ("node app.js --port $PORT", "posix"),
        ("python3 -m http.server ${PORT:-8080}", "posix"),
        ("node \"$HOME/app/server.js\"", "posix"),
        ("PORT=$API_PORT node app.js", "posix"),
        ("API=\"http://localhost:$PORT\" node app.js", "posix"),
        ("node -e \"console.log(`hi`)\"", "posix"),
        ("echo $(date) && npm start", "posix"),
        ("npm run dev | grep -v warn", "posix"),
        ("npm run dev 2>&1 | tee dev.log", "posix"),
        ("find . -name '*.log' | xargs rm", "posix"),
        ("rm -rf .next && next dev", "posix"),
        ("mkdir -p tmp && node app.js", "posix"),
        ("sleep 5 && npm start", "posix"),
        ("npm start > /dev/null", "posix"),
        ("npm start &> dev.log", "posix"),
        ("cat <<EOF > x.txt", "posix"),
        ("nohup node app.js", "posix"),
        ("set -e && npm start", "posix"),
        ("env", "posix"),
        ("FOO=bar", "posix"),
        ("npm start # dev server", "posix"),
        ("npm install\nnpm start", "posix"),
        ("npm run a || FOO=1 npm run b", "posix"),
        ("redis-server --port 6390 --save ''", "maybe"),
        ("jupyter lab --no-browser --port 8888 --ServerApp.token=''", "maybe"),
        ("node -e 'console.log(1)'", "maybe"),
        ("(cd web && npm run dev)", "maybe"),
    ];

    #[test]
    fn table_of_real_commands() {
        assert!(TABLE.len() >= 60);
        for (cmd, want) in TABLE {
            let got = classify(cmd);
            let ok = match (*want, &got) {
                ("plain", Plan::Plain) => true,
                ("posix", Plan::NeedsPosix { sure: true, .. }) => true,
                ("maybe", Plan::NeedsPosix { sure: false, .. }) => true,
                (w, Plan::EnvPrefix { rest, .. }) => w.strip_prefix("env:") == Some(rest.as_str()),
                _ => false,
            };
            assert!(ok, "{cmd:?}: wanted {want}, got {got:?}");
        }
    }

    #[test]
    fn unix_never_changes() {
        for (cmd, _) in TABLE {
            let got = launch(cmd, false, &|_| true, &mut || panic!("no shell lookup on Unix"));
            assert_eq!(got, Launch::Shell { line: cmd.to_string(), vars: vec![] }, "{cmd:?}");
        }
    }

    #[test]
    fn env_prefix_values() {
        assert_eq!(
            classify("A=1 B=\"two words\" C='x y' D= E=\"\" F=a=b G=\"q\\\"t\" node app.js"),
            Plan::EnvPrefix { vars: vars(&[("A", "1"), ("B", "two words"), ("C", "x y"), ("D", ""), ("E", ""), ("F", "a=b"), ("G", "q\"t")]), rest: "node app.js".into() }
        );
        assert_eq!(classify("P=C:\\x\\y node a.js"), Plan::EnvPrefix { vars: vars(&[("P", "C:\\x\\y")]), rest: "node a.js".into() });
        // Same name twice with the same value is fine; different values need a shell.
        assert!(matches!(classify("A=1 x"), Plan::EnvPrefix { .. }));
        assert!(matches!(classify("A=1 x && A=2 y"), Plan::NeedsPosix { sure: true, .. }));
        // Not an assignment: quoted name, a flag, `==`.
        assert_eq!(classify("node app.js --name=x"), Plan::Plain);
        assert_eq!(classify("\"A\"=1 node"), Plan::Plain);
    }

    #[test]
    fn windows_launch() {
        let none = |_: &str| false;
        let yes = &mut || true;
        let no = &mut || false;
        assert_eq!(launch("npm run dev", true, &none, no), Launch::Shell { line: "npm run dev".into(), vars: vec![] });
        assert_eq!(launch("PORT=3000 next dev", true, &none, no), Launch::Shell { line: "next dev".into(), vars: vars(&[("PORT", "3000")]) });
        assert_eq!(launch("bash ../x.sh", true, &none, yes), Launch::Posix { line: "bash ../x.sh".into(), why: "it runs bash".into() });
        match launch("bash ../x.sh", true, &none, no) {
            Launch::Fail(s) => assert!(s.contains("install Git for Windows") && s.contains("Settings > Where Forge runs"), "{s}"),
            x => panic!("{x:?}"),
        }
        // Unsure without a shell: cmd gets double quotes instead of single ones.
        assert_eq!(launch("redis-server --port 6390 --save ''", true, &none, no), Launch::Shell { line: "redis-server --port 6390 --save \"\"".into(), vars: vec![] });
        assert_eq!(launch("X=1 redis-server --save ''", true, &none, no), Launch::Shell { line: "redis-server --save \"\"".into(), vars: vars(&[("X", "1")]) });
        assert!(matches!(launch("redis-server --save ''", true, &none, yes), Launch::Posix { .. }));
        // A later command's pair: bash runs the original; without bash it is scoped with `set` (nothing follows it).
        let later = "npm ci && NODE_ENV=production next build";
        assert_eq!(launch(later, true, &none, no), Launch::Shell { line: "npm ci && set \"NODE_ENV=production\"&& next build".into(), vars: vec![] });
        assert!(matches!(launch(later, true, &none, yes), Launch::Posix { ref line, .. } if line == later));
        assert!(matches!(launch("NODE_ENV=production npm ci && next build", true, &none, no), Launch::Fail(_)));
        assert!(matches!(launch("A=x:~/y node a.js", true, &none, no), Launch::Fail(_)));
        // A single-quoted `%` never reaches cmd.exe changed or literally quoted.
        assert!(matches!(launch("echo '100%'", true, &none, no), Launch::Fail(_)));
        assert!(matches!(launch("echo '100%'", true, &none, yes), Launch::Posix { .. }));
        // A Windows twin of a Unix-path program wins over bash.
        let twins = |p: &str| p == ".\\gradlew.bat" || p == "node_modules\\.bin\\vite.cmd";
        assert_eq!(launch("./gradlew bootRun", true, &twins, yes), Launch::Shell { line: ".\\gradlew.bat bootRun".into(), vars: vec![] });
        assert_eq!(launch("PORT=5 node_modules/.bin/vite --port 5", true, &twins, no), Launch::Shell { line: "node_modules\\.bin\\vite.cmd --port 5".into(), vars: vars(&[("PORT", "5")]) });
        // No twin: bash runs the original text.
        assert_eq!(launch("./mvnw spring-boot:run", true, &twins, yes), Launch::Posix { line: "./mvnw spring-boot:run".into(), why: "it runs `./mvnw` by a Unix path".into() });
        // The shell is looked up only when needed.
        assert!(matches!(launch("npm start", true, &none, &mut || panic!("looked up")), Launch::Shell { .. }));
    }

    #[test]
    fn single_quotes_for_cmd() {
        assert_eq!(cmd_arg("").as_deref(), Some("\"\""));
        assert_eq!(cmd_arg("x y").as_deref(), Some("\"x y\""));
        assert_eq!(cmd_arg("say \"hi\"").as_deref(), Some("\"say \\\"hi\\\"\""));
        assert_eq!(cmd_arg("a > b").as_deref(), Some("\"a > b\""));
        // `\"` closes cmd's quoting: a `>` after it would be a redirection.
        assert_eq!(cmd_arg("say \"hi > there"), None);
        assert!(cmd_arg("\"x\" > b").is_some()); // the `>` sits between the second pair: still quoted for cmd
        assert_eq!(cmd_arg("100%"), None);
        let none = |_: &str| false;
        assert_eq!(
            launch("node -e 'console.log(\"single quotes ok\")'", true, &none, &mut || false),
            Launch::Shell { line: "node -e \"console.log(\\\"single quotes ok\\\")\"".into(), vars: vec![] }
        );
        assert!(shell_hint("bash x.sh", true, &none, &mut || false).unwrap().contains("Where Forge runs"));
        assert_eq!(shell_hint("bash x.sh", true, &none, &mut || true), None);
        assert_eq!(shell_hint("bash x.sh", false, &none, &mut || false), None);
        assert_eq!(shell_hint("npm run dev", true, &none, &mut || false), None);
    }

    #[test]
    fn npm_script_shell_choice() {
        let m = |v: &[(&str, &str)]| v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(script_shell(&m(&[("dev", "vite")]), "dev"), ScriptShell::NotNeeded);
        assert_eq!(script_shell(&m(&[("dev", "vite")]), "nope"), ScriptShell::NotNeeded);
        assert!(matches!(script_shell(&m(&[("dev", "PORT=3000 next dev")]), "dev"), ScriptShell::Needed { ref script, .. } if script == "dev"));
        // A cmd-style hook of the same script: leave npm on cmd.exe.
        assert!(matches!(
            script_shell(&m(&[("dev", "PORT=3000 next dev"), ("predev", "set X=1&& node a.js")]), "dev"),
            ScriptShell::Mixed { ref cmd_script, .. } if cmd_script == "predev"
        ));
        // A nested run that needs a shell, and a cmd-style script nothing reaches.
        let s = m(&[("dev", "npm run a && vite"), ("a", "rm -rf .cache"), ("b", "set X=1&& node b.js")]);
        assert!(matches!(script_shell(&s, "dev"), ScriptShell::Needed { ref script, .. } if script == "a"));
        assert_eq!(reachable_scripts(&s, "dev").into_iter().map(|x| x.0).collect::<Vec<_>>(), vec!["dev", "a"]);
        assert!(matches!(script_shell(&m(&[("dev", "npm run a"), ("a", "bash x.sh"), ("posta", "del /q tmp")]), "dev"), ScriptShell::Mixed { .. }));
        for c in ["set NODE_ENV=production&& node x", "node %APPDATA%\\x.js", "del /q dist", ".\\run.cmd", "build.bat", "if exist x echo y"] {
            assert!(cmd_style(c), "{c}");
        }
        for c in ["vite", "PORT=3000 next dev", "rm -rf x", "set -e && x", "echo 100% done", "node -e \"a%b\""] {
            assert!(!cmd_style(c), "{c}");
        }
    }

    #[test]
    fn package_scripts() {
        let ps = |c: &str| package_script(c).map(|(d, s)| format!("{d}|{s}"));
        assert_eq!(ps("npm run dev").as_deref(), Some("|dev"));
        assert_eq!(ps("npm start").as_deref(), Some("|start"));
        assert_eq!(ps("npm install && npm run dev -- --port 5").as_deref(), Some("|dev"));
        assert_eq!(ps("pnpm dev").as_deref(), Some("|dev"));
        assert_eq!(ps("pnpm --silent run start:dev").as_deref(), Some("|start:dev"));
        assert_eq!(ps("yarn dev").as_deref(), Some("|dev"));
        assert_eq!(ps("PORT=1 npm run dev").as_deref(), Some("|dev"));
        // The folder after a leading `cd` (item 2 of the P2 review).
        assert_eq!(ps("cd web && npm run dev").as_deref(), Some("web|dev"));
        assert_eq!(ps("cd apps && cd api && pnpm dev").as_deref(), Some("apps/api|dev"));
        assert_eq!(ps("cd /d C:\\x\\web && npm start").as_deref(), Some("C:/x/web|start"));
        assert_eq!(package_script("pnpm install"), None);
        assert_eq!(package_script("npm install"), None);
        assert_eq!(package_script("bun run dev"), None);
        assert_eq!(package_script("node x.js"), None);
    }

    #[test]
    fn program_after_prefix() {
        assert_eq!(program("PORT=1 next dev").as_deref(), Some("next"));
        assert_eq!(program("env A=b node x").as_deref(), Some("node"));
        assert_eq!(program("npm run dev").as_deref(), Some("npm"));
        assert_eq!(program("A=1").as_deref(), None);
    }

    #[test]
    fn lexer_edges() {
        // Unfinished quote: left to cmd, as today.
        assert_eq!(classify("node \"C:\\dir\\\" x"), Plan::Plain);
        assert_eq!(classify("echo 'unfinished"), Plan::Plain);
        // `2>&1` is not a background `&`; `>&2` neither.
        assert_eq!(classify("node a.js 2>&1"), Plan::Plain);
        assert_eq!(classify("node a.js 1>&2"), Plan::Plain);
        assert_eq!(classify(""), Plan::Plain);
        assert_eq!(classify("   "), Plan::Plain);
        // An apostrophe inside double quotes is not a single quote.
        assert_eq!(classify("node -e \"console.log('a')\""), Plan::Plain);
        // `$` alone or before a space is literal.
        assert_eq!(classify("echo costs 5 $"), Plan::Plain);
    }
}
