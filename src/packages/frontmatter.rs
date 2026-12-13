//! Markdown with YAML front matter (PLAN-v5 §0.4): the package config files. A small YAML subset of our own, no
//! YAML crate: what config front matter needs and nothing more.
//!
//! Read: scalars (strings plain, 'single' or "double" quoted, integers, floats, true/false, null / ~ / empty),
//! flow lists `[a, b]`, flow maps `{ a: 1, b: [x] }`, block lists (`- item`), nested block maps by indentation and
//! `#` comments. Anchors, tags, multi-line scalars and multiple documents are refused with a message.
//!
//! Written: `package`, `version` and `status` first, then the keys in the order given (the package's schema), then
//! any other key in name order. Lists and maps are written in flow style on one line; a string that would read back
//! as anything else is double quoted. `parse(&write(x)) == x` for every value `write` accepts. The body (everything
//! after the closing `---` line) is kept byte for byte.

use serde_json::{Map, Number, Value};

/// A config file: its front matter as a JSON object and its Markdown body.
#[derive(Clone, Debug, PartialEq)]
pub struct Doc {
    pub front: Map<String, Value>,
    pub body: String,
}

/// Splits a file into its front matter and body and parses the front matter. A file without front matter is an
/// empty map and the whole text as the body.
pub fn parse_doc(text: &str) -> Result<Doc, String> {
    let Some(rest) = text.strip_prefix("---\n").or_else(|| text.strip_prefix("---\r\n")) else {
        return Ok(Doc { front: Map::new(), body: text.to_string() });
    };
    let mut at = 0;
    for line in rest.split_inclusive('\n') {
        let l = line.trim_end_matches(['\n', '\r']);
        if l == "---" || l == "..." {
            let front = parse(&rest[..at])?;
            return Ok(Doc { front, body: rest[at + line.len()..].to_string() });
        }
        at += line.len();
    }
    Err("front matter has no closing `---` line".into())
}

/// The whole file again: front matter (keys in `order` first) and the body as it was.
pub fn write_doc(doc: &Doc, order: &[&str]) -> String {
    format!("---\n{}---\n{}", write(&doc.front, order), doc.body)
}

// reading ---------------------------------------------------------------------------------------------------------

struct Line<'a> {
    no: usize,
    indent: usize,
    text: &'a str,
}

/// Parses front matter text (without the `---` lines) into a JSON object.
pub fn parse(src: &str) -> Result<Map<String, Value>, String> {
    let mut lines = vec![];
    for (i, raw) in src.lines().enumerate() {
        if raw[..raw.len() - raw.trim_start().len()].contains('\t') {
            return Err(format!("line {}: indent with spaces, not tabs", i + 1));
        }
        let text = strip_comment(raw).trim_end();
        let t = text.trim_start();
        if t.is_empty() {
            continue;
        }
        lines.push(Line { no: i + 1, indent: text.len() - t.len(), text: t });
    }
    if lines.is_empty() {
        return Ok(Map::new());
    }
    let mut i = 0;
    let v = block(&lines, &mut i, lines[0].indent)?;
    if i < lines.len() {
        return Err(format!("line {}: unexpected indentation", lines[i].no));
    }
    match v {
        Value::Object(m) => Ok(m),
        _ => Err("front matter must be `key: value` lines".into()),
    }
}

/// A block (map or list) whose lines are indented by exactly `ind`.
fn block(lines: &[Line], i: &mut usize, ind: usize) -> Result<Value, String> {
    let list = lines[*i].text == "-" || lines[*i].text.starts_with("- ");
    if list {
        let mut out = vec![];
        while *i < lines.len() && lines[*i].indent == ind && (lines[*i].text == "-" || lines[*i].text.starts_with("- ")) {
            let l = &lines[*i];
            let item = l.text.strip_prefix("- ").map(str::trim).unwrap_or("");
            *i += 1;
            if item.is_empty() {
                out.push(child(lines, i, ind)?);
            } else if let Some((k, v)) = split_key(item) {
                // `- key: value` starts a map item; its other keys sit under the first one.
                let mut m = Map::new();
                m.insert(k, if v.is_empty() { child(lines, i, ind)? } else { scalar_or_flow(v, l.no)? });
                if *i < lines.len() && lines[*i].indent > ind {
                    let more_ind = lines[*i].indent;
                    if let Value::Object(more) = block(lines, i, more_ind)? {
                        m.extend(more);
                    } else {
                        return Err(format!("line {}: expected more `key: value` of the same item", l.no));
                    }
                }
                out.push(Value::Object(m));
            } else {
                out.push(scalar_or_flow(item, l.no)?);
            }
        }
        return Ok(Value::Array(out));
    }
    let mut m = Map::new();
    while *i < lines.len() && lines[*i].indent == ind {
        let l = &lines[*i];
        let Some((k, v)) = split_key(l.text) else { return Err(format!("line {}: expected `key: value`", l.no)) };
        if m.contains_key(&k) {
            return Err(format!("line {}: `{k}` appears twice", l.no));
        }
        *i += 1;
        let val = if v.is_empty() { child(lines, i, ind)? } else { scalar_or_flow(v, l.no)? };
        m.insert(k, val);
    }
    Ok(Value::Object(m))
}

/// The nested block under a `key:` or `-` line, or null when nothing is indented under it.
fn child(lines: &[Line], i: &mut usize, parent: usize) -> Result<Value, String> {
    if *i < lines.len() && lines[*i].indent > parent {
        let ind = lines[*i].indent;
        return block(lines, i, ind);
    }
    // A list may sit at the same indentation as its key (`key:\n- a`), as YAML allows.
    if *i < lines.len() && lines[*i].indent == parent && (lines[*i].text == "-" || lines[*i].text.starts_with("- ")) && parent_is_map(lines, *i) {
        return block(lines, i, parent);
    }
    Ok(Value::Null)
}

fn parent_is_map(lines: &[Line], i: usize) -> bool {
    i > 0 && !lines[i - 1].text.starts_with('-') && lines[i - 1].text.ends_with(':')
}

/// `key: rest` -> (key, rest). Keys are plain or quoted; `rest` may be empty.
fn split_key(t: &str) -> Option<(String, &str)> {
    let (key, rest) = if t.starts_with('"') || t.starts_with('\'') {
        let end = quoted_end(t)?;
        let rest = t[end..].strip_prefix(':')?;
        (unquote(&t[..end]).ok()?, rest)
    } else {
        let mut cut = None;
        for (j, c) in t.char_indices() {
            if c == ':' && (t[j + 1..].is_empty() || t[j + 1..].starts_with(' ')) {
                cut = Some(j);
                break;
            }
            if matches!(c, '[' | '{' | '"' | '\'') {
                return None;
            }
        }
        let j = cut?;
        (t[..j].trim().to_string(), &t[j + 1..])
    };
    (!key.is_empty()).then_some((key, rest.trim()))
}

/// Removes a `#` comment that starts a line or follows a space, outside quoted strings.
fn strip_comment(s: &str) -> &str {
    let mut q: Option<char> = None;
    let mut esc = false;
    let mut prev = ' ';
    for (j, c) in s.char_indices() {
        if esc {
            esc = false;
        } else {
            match q {
                Some('"') if c == '\\' => esc = true,
                Some(x) if c == x => q = None,
                Some(_) => {}
                None if c == '"' || c == '\'' => q = Some(c),
                None if c == '#' && prev == ' ' => return &s[..j],
                None => {}
            }
        }
        prev = c;
    }
    s
}

/// The byte index just after the closing quote of the quoted string `t` starts with.
fn quoted_end(t: &str) -> Option<usize> {
    let q = t.chars().next()?;
    let b = t.as_bytes();
    let mut j = 1;
    while j < b.len() {
        if q == '"' && b[j] == b'\\' {
            j += 2;
            continue;
        }
        if b[j] == q as u8 {
            if q == '\'' && b.get(j + 1) == Some(&b'\'') {
                j += 2;
                continue;
            }
            return Some(j + 1);
        }
        j += 1;
    }
    None
}

fn unquote(t: &str) -> Result<String, String> {
    let inner = &t[1..t.len() - 1];
    if t.starts_with('\'') {
        return Ok(inner.replace("''", "'"));
    }
    let mut out = String::new();
    let mut it = inner.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('0') => out.push('\0'),
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('/') => out.push('/'),
            Some('u') => {
                let hex: String = it.by_ref().take(4).collect();
                let n = u32::from_str_radix(&hex, 16).map_err(|_| format!("bad escape \\u{hex}"))?;
                out.push(char::from_u32(n).ok_or_else(|| format!("bad escape \\u{hex}"))?);
            }
            other => return Err(format!("bad escape \\{}", other.map(String::from).unwrap_or_default())),
        }
    }
    Ok(out)
}

fn scalar_or_flow(v: &str, no: usize) -> Result<Value, String> {
    let v = v.trim();
    if v.starts_with(['&', '*', '!']) {
        return Err(format!("line {no}: anchors, aliases and tags are not supported"));
    }
    if v.starts_with(['|', '>']) {
        return Err(format!("line {no}: multi-line strings are not supported in front matter; put long text in the body"));
    }
    let mut p = Flow { s: v, at: 0 };
    let val = p.value().map_err(|m| format!("line {no}: {m}"))?;
    p.ws();
    if p.at != v.len() {
        return Err(format!("line {no}: unexpected `{}`", &v[p.at..]));
    }
    Ok(val)
}

/// One inline value: a scalar, `[...]` or `{...}`.
struct Flow<'a> {
    s: &'a str,
    at: usize,
}

impl Flow<'_> {
    fn ws(&mut self) {
        while self.s[self.at..].starts_with(' ') {
            self.at += 1;
        }
    }
    fn peek(&self) -> Option<char> {
        self.s[self.at..].chars().next()
    }
    fn value(&mut self) -> Result<Value, String> {
        self.ws();
        match self.peek() {
            Some('[') => {
                self.at += 1;
                let mut out = vec![];
                loop {
                    self.ws();
                    if self.peek() == Some(']') {
                        self.at += 1;
                        return Ok(Value::Array(out));
                    }
                    out.push(self.value()?);
                    self.ws();
                    match self.peek() {
                        Some(',') => self.at += 1,
                        Some(']') => {}
                        _ => return Err("expected `,` or `]`".into()),
                    }
                }
            }
            Some('{') => {
                self.at += 1;
                let mut m = Map::new();
                loop {
                    self.ws();
                    if self.peek() == Some('}') {
                        self.at += 1;
                        return Ok(Value::Object(m));
                    }
                    let k = match self.scalar(true)? {
                        Value::String(s) => s,
                        other => other.to_string(),
                    };
                    self.ws();
                    if self.peek() != Some(':') {
                        return Err(format!("expected `:` after `{k}`"));
                    }
                    self.at += 1;
                    self.ws();
                    let v = if matches!(self.peek(), Some(',') | Some('}')) { Value::Null } else { self.value()? };
                    m.insert(k, v);
                    self.ws();
                    match self.peek() {
                        Some(',') => self.at += 1,
                        Some('}') => {}
                        _ => return Err("expected `,` or `}`".into()),
                    }
                }
            }
            _ => self.scalar(false),
        }
    }
    /// A scalar up to the end, or (inside flow) up to `,` `]` `}` (and `:` for a key).
    fn scalar(&mut self, key: bool) -> Result<Value, String> {
        let rest = &self.s[self.at..];
        if rest.starts_with('"') || rest.starts_with('\'') {
            let end = quoted_end(rest).ok_or("a quoted string is not closed")?;
            self.at += end;
            return unquote(&rest[..end]).map(Value::String);
        }
        let in_flow = self.s.starts_with(['[', '{']);
        let mut end = rest.len();
        if in_flow {
            for (j, c) in rest.char_indices() {
                if matches!(c, ',' | ']' | '}') || (key && c == ':') || (c == ':' && rest[j + 1..].starts_with(' ')) {
                    end = j;
                    break;
                }
            }
        }
        let word = rest[..end].trim();
        self.at += end;
        Ok(if key { Value::String(word.to_string()) } else { plain(word) })
    }
}

/// A plain (unquoted) scalar's value.
fn plain(w: &str) -> Value {
    match w {
        "" | "~" | "null" | "Null" | "NULL" => return Value::Null,
        "true" | "True" | "TRUE" => return Value::Bool(true),
        "false" | "False" | "FALSE" => return Value::Bool(false),
        _ => {}
    }
    if let Ok(n) = w.parse::<i64>()
        && !(w.len() > 1 && w.starts_with('0'))
        && !w.starts_with('+')
    {
        return Value::Number(n.into());
    }
    if w.chars().any(|c| c.is_ascii_digit())
        && w.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | '-' | 'e' | 'E' | '+'))
        && !w.starts_with('+')
        && let Ok(f) = w.parse::<f64>()
        && let Some(n) = Number::from_f64(f)
    {
        return Value::Number(n);
    }
    Value::String(w.to_string())
}

// writing ---------------------------------------------------------------------------------------------------------

/// Front matter text for a JSON object (one `key: value` line each), keys in `order` first.
pub fn write(m: &Map<String, Value>, order: &[&str]) -> String {
    let mut keys: Vec<&String> = vec![];
    for k in ["package", "version", "status"].iter().chain(order) {
        if let Some((key, _)) = m.get_key_value(*k)
            && !keys.contains(&key)
        {
            keys.push(key);
        }
    }
    let mut rest: Vec<&String> = m.keys().filter(|k| !keys.contains(k)).collect();
    rest.sort();
    keys.extend(rest);
    let mut out = String::new();
    for k in keys {
        out.push_str(&format!("{}: {}\n", key_text(k), inline(&m[k.as_str()])));
    }
    out
}

fn key_text(k: &str) -> String {
    if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) { k.to_string() } else { quote(k) }
}

/// One value on one line.
pub fn inline(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => string_text(s),
        Value::Array(a) => format!("[{}]", a.iter().map(inline).collect::<Vec<_>>().join(", ")),
        Value::Object(m) if m.is_empty() => "{}".into(),
        Value::Object(m) => format!("{{ {} }}", m.iter().map(|(k, v)| format!("{}: {}", key_text(k), inline(v))).collect::<Vec<_>>().join(", ")),
    }
}

/// A string plain when it reads back as the same string, else double quoted.
fn string_text(s: &str) -> String {
    let safe = !s.is_empty()
        && s.trim() == s
        && !s.starts_with(['-', '?', ':', '&', '*', '!', '|', '>', '%', '@', '`', '"', '\'', '[', '{', '#', '~'])
        && !s.chars().any(|c| matches!(c, ',' | '[' | ']' | '{' | '}' | '#' | '"' | '\\') || c.is_control())
        && !s.contains(": ")
        && !s.ends_with(':')
        && plain(s) == Value::String(s.to_string());
    if safe { s.to_string() } else { quote(s) }
}

fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Parses one inline YAML value (a schema default such as `{ dev: develop }`).
pub fn parse_inline(v: &str) -> Result<Value, String> {
    scalar_or_flow(v, 1)
}
