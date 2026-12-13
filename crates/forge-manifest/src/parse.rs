//! Reading `forge.toml`, with a line number for every key.

use std::fmt;
use std::ops::Range;
use std::path::Path;

use crate::model::Manifest;

/// The file name Forge looks for in a project root.
pub const FILE_NAME: &str = "forge.toml";

/// One thing wrong with a setup file, in plain words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// 1-based line in `forge.toml`; 0 when the manifest was not read from a file.
    pub line: usize,
    /// Dotted key path, like `app.api.port` or `env.sandbox.resources`. Empty for the whole file.
    pub path: String,
    /// What is wrong.
    pub message: String,
    /// The one thing to do next.
    pub fix: String,
}

impl Problem {
    pub fn new(line: usize, path: impl Into<String>, message: impl Into<String>, fix: impl Into<String>) -> Self {
        Problem { line, path: path.into(), message: message.into(), fix: fix.into() }
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(f, "Line {}: ", self.line)?;
        }
        write!(f, "{}", self.message)?;
        if !self.fix.is_empty() {
            write!(f, " {}", self.fix)?;
        }
        Ok(())
    }
}

/// Where each key sits in the source. Paths are dotted (`app.api.port`); array items are `needs[0]`.
#[derive(Debug, Clone, Default)]
pub struct Spans {
    entries: Vec<(String, Range<usize>, usize)>,
}

impl Spans {
    /// Line of `path`, or of its nearest parent that has one; 0 when unknown.
    pub fn line(&self, path: &str) -> usize {
        let mut p = path;
        loop {
            if let Some((_, _, line)) = self.entries.iter().find(|(k, _, _)| k == p) {
                return *line;
            }
            match p.rfind(['.', '[']) {
                Some(i) => p = &p[..i],
                None => return 0,
            }
        }
    }

    /// The deepest path whose key or value covers byte `offset`.
    fn path_at(&self, offset: usize) -> Option<&str> {
        self.entries
            .iter()
            .filter(|(_, r, _)| r.start <= offset && offset <= r.end)
            .max_by_key(|(k, _, _)| k.len())
            .or_else(|| self.entries.iter().filter(|(_, r, _)| r.start <= offset).max_by_key(|(_, r, _)| r.start))
            .map(|(k, _, _)| k.as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Read and type-check a setup file. Unknown keys are errors naming the key.
/// The returned manifest has not been validated yet: call [`Manifest::validate`].
pub fn parse(src: &str) -> Result<Manifest, Problem> {
    let spans = collect_spans(src).map_err(|e| {
        let line = e.span().map(|r| line_at(src, r.start)).unwrap_or(0);
        Problem::new(
            line,
            "",
            format!("Forge can't read this file: {}.", first_line(e.message())),
            "Fix the TOML syntax on that line.",
        )
    })?;
    match toml::from_str::<Manifest>(src) {
        Ok(mut m) => {
            m.spans = spans;
            Ok(m)
        }
        Err(e) => {
            let start = e.span().map(|r| r.start).unwrap_or(0);
            let line = if e.span().is_some() { line_at(src, start) } else { 0 };
            let path = spans.path_at(start).unwrap_or("").to_string();
            Err(friendly(line, path, e.message()))
        }
    }
}

/// Parse `<project_root>/forge.toml`.
pub fn load(project_root: &Path) -> Result<Manifest, Problem> {
    let file = project_root.join(FILE_NAME);
    let src = std::fs::read_to_string(&file).map_err(|e| {
        Problem::new(
            0,
            "",
            format!("Forge can't open {}: {e}.", file.display()),
            "Create it with `forge init`, or check the folder.",
        )
    })?;
    parse(&src)
}

/// Parse and validate in one go: every problem, or an empty list when the file is fine.
pub fn check(src: &str) -> Vec<Problem> {
    match parse(src) {
        Ok(m) => m.validate(),
        Err(p) => vec![p],
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("").trim().trim_end_matches('.')
}

fn friendly(line: usize, path: String, msg: &str) -> Problem {
    let msg = first_line(msg);
    let where_ = if path.is_empty() { String::new() } else { format!(" in `{}`", parent(&path)) };
    if let Some(rest) = msg.strip_prefix("unknown field `") {
        let (key, tail) = rest.split_once('`').unwrap_or((rest, ""));
        let known: Vec<&str> = tail.split('`').skip(1).step_by(2).collect();
        let fix = if known.is_empty() {
            "Remove it or check the spelling.".to_string()
        } else {
            format!("Check the spelling. Allowed here: {}.", known.join(", "))
        };
        return Problem::new(line, path, format!("`{key}` is not a setting Forge knows{where_}."), fix);
    }
    if let Some(rest) = msg.strip_prefix("missing field `") {
        let key = rest.split('`').next().unwrap_or(rest);
        let at = if path.is_empty() { String::new() } else { format!("`{path}` ") };
        return Problem::new(line, path.clone(), format!("{at}needs `{key}`."), format!("Add `{key} = ...` to it."));
    }
    if let Some(rest) = msg.strip_prefix("unknown variant `") {
        let (val, tail) = rest.split_once('`').unwrap_or((rest, ""));
        let known: Vec<&str> = tail.split('`').skip(1).step_by(2).collect();
        return Problem::new(
            line,
            path,
            format!("`{val}` is not a choice here."),
            format!("Use one of: {}.", known.join(", ")),
        );
    }
    Problem::new(line, path, format!("This value is not right{where_}: {msg}."), "Fix the value on that line.")
}

fn parent(path: &str) -> &str {
    match path.rfind('.') {
        Some(i) => &path[..i],
        None => path,
    }
}

pub(crate) fn line_at(src: &str, offset: usize) -> usize {
    src.as_bytes()[..offset.min(src.len())].iter().filter(|b| **b == b'\n').count() + 1
}

fn collect_spans(src: &str) -> Result<Spans, toml_edit::TomlError> {
    let doc = toml_edit::Document::parse(src)?;
    let mut out = Vec::new();
    walk_table(doc.as_table(), "", src, &mut out);
    Ok(Spans { entries: out })
}

fn join(prefix: &str, key: &str) -> String {
    if prefix.is_empty() { key.to_string() } else { format!("{prefix}.{key}") }
}

fn push(out: &mut Vec<(String, Range<usize>, usize)>, path: String, span: Option<Range<usize>>, src: &str) {
    if let Some(r) = span {
        let line = line_at(src, r.start);
        out.push((path, r, line));
    }
}

fn walk_table(t: &toml_edit::Table, prefix: &str, src: &str, out: &mut Vec<(String, Range<usize>, usize)>) {
    for (k, item) in t.iter() {
        let path = join(prefix, k);
        let key_span = t.key(k).and_then(|k| k.span());
        let item_span = item.span();
        let span = match (key_span, item_span) {
            (Some(a), Some(b)) => Some(a.start..b.end.max(a.end)),
            (a, b) => a.or(b),
        };
        push(out, path.clone(), span, src);
        walk_item(item, &path, src, out);
    }
}

fn walk_item(item: &toml_edit::Item, path: &str, src: &str, out: &mut Vec<(String, Range<usize>, usize)>) {
    match item {
        toml_edit::Item::Table(t) => walk_table(t, path, src, out),
        toml_edit::Item::Value(v) => walk_value(v, path, src, out),
        _ => {}
    }
}

fn walk_value(v: &toml_edit::Value, path: &str, src: &str, out: &mut Vec<(String, Range<usize>, usize)>) {
    match v {
        toml_edit::Value::InlineTable(it) => {
            for (k, val) in it.iter() {
                let p = join(path, k);
                let span = it.key(k).and_then(|k| k.span()).or_else(|| val.span());
                push(out, p.clone(), span, src);
                walk_value(val, &p, src, out);
            }
        }
        toml_edit::Value::Array(a) => {
            for (i, val) in a.iter().enumerate() {
                let p = format!("{path}[{i}]");
                push(out, p.clone(), val.span(), src);
                walk_value(val, &p, src, out);
            }
        }
        _ => {}
    }
}
