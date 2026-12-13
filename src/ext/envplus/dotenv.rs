//! Env files as bytes: one parser for names, values and where each sits in the file, and a merge that writes today's
//! values into the file's own text (comments, order, quotes and line endings kept). Pure: no I/O.
//!
//! Rules, where dotenv 16, python-dotenv, Vite and Next agree: `KEY=value`, `export KEY=value`, spaces around `=`.
//! Double quotes take `\n \r \t \" \\` escapes and may span lines (PEM keys); single quotes and backticks are literal
//! and may span lines too. Unquoted values end at ` #` (an inline comment) and are trimmed. The last of a duplicate
//! name wins (what dotenv does). Problems carry a line number and a kind, never the line's text.

use std::collections::BTreeMap;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quote {
    None,
    Single,
    Double,
    Backtick,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    /// The value after unquoting; None when its bytes aren't UTF-8 (then it isn't imported).
    pub value: Option<String>,
    /// First line, 1-based.
    #[cfg_attr(not(test), allow(dead_code))]
    pub line: usize,
    /// The whole assignment with its line ending (multi-line values included).
    pub span: Range<usize>,
    /// The value as written, quotes included.
    pub value_span: Range<usize>,
    pub quote: Quote,
    pub export: bool,
    /// An inline ` # ...` after the value.
    #[cfg_attr(not(test), allow(dead_code))]
    pub comment: bool,
    pub multiline: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Entry(usize),
    Comment,
    Blank,
    Other,
}

/// Every line (or multi-line entry) in file order.
#[derive(Clone, Debug)]
pub struct Item {
    pub kind: ItemKind,
    pub line: usize,
    pub span: Range<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Shape {
    /// lf | crlf | mixed | none
    pub eol: String,
    pub bom: bool,
    pub final_newline: bool,
    pub lines: usize,
    pub multiline: Vec<String>,
    pub dups: Vec<String>,
    pub export: bool,
    pub utf8: bool,
    pub refs: Vec<String>,
    pub encrypted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Problem {
    pub line: usize,
    pub kind: &'static str,
}

#[derive(Clone, Debug, Default)]
pub struct Doc {
    pub entries: Vec<Entry>,
    pub items: Vec<Item>,
    pub shape: Shape,
    pub problems: Vec<Problem>,
}

impl Doc {
    /// Names in file order, a duplicate once.
    pub fn names(&self) -> Vec<String> {
        let mut out: Vec<String> = vec![];
        for e in &self.entries {
            if !out.contains(&e.name) {
                out.push(e.name.clone());
            }
        }
        out
    }

    /// Name -> value, the last one winning (what the app sees). Values that aren't UTF-8 are left out.
    pub fn values(&self) -> BTreeMap<String, String> {
        let mut m = BTreeMap::new();
        for e in &self.entries {
            match &e.value {
                Some(v) => {
                    m.insert(e.name.clone(), v.clone());
                }
                None => {
                    m.remove(&e.name);
                }
            }
        }
        m
    }

    /// The index of the entry that wins for `name` (the last one).
    fn last_of(&self, name: &str) -> Option<usize> {
        self.entries.iter().rposition(|e| e.name == name)
    }
}

fn valid_name(n: &str) -> bool {
    crate::vault::valid_name(n)
}

/// End of the line starting at or after `i`: (content end, end including the line ending).
fn line_end(b: &[u8], i: usize) -> (usize, usize) {
    match b[i..].iter().position(|&c| c == b'\n') {
        Some(k) => {
            let nl = i + k;
            let content = if nl > i && b[nl - 1] == b'\r' { nl - 1 } else { nl };
            (content, nl + 1)
        }
        None => (b.len(), b.len()),
    }
}

fn is_ws(c: u8) -> bool {
    c == b' ' || c == b'\t'
}

pub fn parse(bytes: &[u8]) -> Doc {
    let b = bytes;
    let mut d = Doc::default();
    let bom = b.starts_with(&[0xEF, 0xBB, 0xBF]);
    let mut i = if bom { 3 } else { 0 };
    let mut line = 1usize;
    let count_lines = |r: Range<usize>| b[r].iter().filter(|&&c| c == b'\n').count();
    while i < b.len() {
        let start = i;
        let (content_end, end) = line_end(b, i);
        let mut j = i;
        while j < content_end && is_ws(b[j]) {
            j += 1;
        }
        if j == content_end {
            d.items.push(Item { kind: ItemKind::Blank, line, span: start..end });
            line += count_lines(start..end);
            i = end;
            continue;
        }
        if b[j] == b'#' {
            d.items.push(Item { kind: ItemKind::Comment, line, span: start..end });
            line += count_lines(start..end);
            i = end;
            continue;
        }
        // `export ` prefix (only when a name follows).
        let mut export = false;
        if b[j..content_end].starts_with(b"export") && j + 6 < content_end && is_ws(b[j + 6]) {
            let mut k = j + 6;
            while k < content_end && is_ws(b[k]) {
                k += 1;
            }
            if k < content_end && b[k] != b'=' {
                export = true;
                j = k;
            }
        }
        let name_start = j;
        while j < content_end && b[j] != b'=' && !is_ws(b[j]) {
            j += 1;
        }
        let name = String::from_utf8_lossy(&b[name_start..j]).into_owned();
        let mut k = j;
        while k < content_end && is_ws(b[k]) {
            k += 1;
        }
        let other = |d: &mut Doc, kind: &'static str| {
            d.problems.push(Problem { line, kind });
            d.items.push(Item { kind: ItemKind::Other, line, span: start..end });
        };
        if k >= content_end || b[k] != b'=' {
            other(&mut d, "not KEY=value");
            line += count_lines(start..end);
            i = end;
            continue;
        }
        if !valid_name(&name) {
            other(&mut d, "not a valid name");
            line += count_lines(start..end);
            i = end;
            continue;
        }
        k += 1;
        while k < content_end && is_ws(b[k]) {
            k += 1;
        }
        let vs = k;
        let q = if vs < content_end { b[vs] } else { 0 };
        let quote = match q {
            b'"' => Quote::Double,
            b'\'' => Quote::Single,
            b'`' => Quote::Backtick,
            _ => Quote::None,
        };
        let mut entry_end = end;
        let (value_span, raw_value, comment, quote): (Range<usize>, Vec<u8>, bool, Quote) = 'v: {
            if quote != Quote::None {
                // Closing quote, maybe lines later (a backslash escapes in double quotes only).
                let mut p = vs + 1;
                let mut close = None;
                while p < b.len() {
                    let c = b[p];
                    if quote == Quote::Double && c == b'\\' && p + 1 < b.len() {
                        p += 2;
                        continue;
                    }
                    if c == q {
                        close = Some(p);
                        break;
                    }
                    p += 1;
                }
                if let Some(cl) = close {
                    let (ce, e2) = line_end(b, cl);
                    let mut r = cl + 1;
                    while r < ce && is_ws(b[r]) {
                        r += 1;
                    }
                    // Anything but a comment after the closing quote: not this kind of value after all.
                    if r == ce || b[r] == b'#' {
                        entry_end = e2;
                        let inner = &b[vs + 1..cl];
                        let v = if quote == Quote::Double { unescape(&strip_cr(inner)) } else { strip_cr(inner) };
                        break 'v (vs..cl + 1, v, r < ce, quote);
                    }
                }
                d.problems.push(Problem { line, kind: "quote not closed" });
            }
            // Unquoted: up to an inline comment (whitespace then #), trimmed.
            let mut p = vs;
            let mut stop = content_end;
            while p < content_end {
                if b[p] == b'#' && p > vs && is_ws(b[p - 1]) {
                    stop = p;
                    break;
                }
                p += 1;
            }
            let mut ve = stop;
            while ve > vs && is_ws(b[ve - 1]) {
                ve -= 1;
            }
            (vs..ve, b[vs..ve].to_vec(), stop < content_end, Quote::None)
        };
        let multiline = b[value_span.clone()].contains(&b'\n');
        let value = String::from_utf8(raw_value).ok();
        if value.is_none() {
            d.problems.push(Problem { line, kind: "value is not UTF-8" });
        }
        let idx = d.entries.len();
        d.entries.push(Entry { name, value, line, span: start..entry_end, value_span, quote, export, comment, multiline });
        d.items.push(Item { kind: ItemKind::Entry(idx), line, span: start..entry_end });
        line += count_lines(start..entry_end);
        i = entry_end;
    }
    // Shape: names and counts only.
    let mut s = Shape { bom, utf8: std::str::from_utf8(b).is_ok(), ..Default::default() };
    let (mut crlf, mut lf) = (0, 0);
    for (n, &c) in b.iter().enumerate() {
        if c == b'\n' {
            if n > 0 && b[n - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }
    s.eol = match (crlf, lf) {
        (0, 0) => "none",
        (_, 0) => "crlf",
        (0, _) => "lf",
        _ => "mixed",
    }
    .into();
    let body = if bom { &b[3..] } else { b };
    s.final_newline = body.last() == Some(&b'\n');
    s.lines = body.iter().filter(|&&c| c == b'\n').count() + usize::from(!body.is_empty() && !s.final_newline);
    let mut seen: Vec<&str> = vec![];
    for e in &d.entries {
        if seen.contains(&e.name.as_str()) {
            if !s.dups.contains(&e.name) {
                s.dups.push(e.name.clone());
            }
        } else {
            seen.push(&e.name);
        }
        if e.multiline && !s.multiline.contains(&e.name) {
            s.multiline.push(e.name.clone());
        }
        s.export |= e.export;
        if let Some(v) = &e.value {
            if v.contains("${") && !s.refs.contains(&e.name) {
                s.refs.push(e.name.clone());
            }
            s.encrypted |= v.starts_with("encrypted:");
        }
    }
    d.shape = s;
    d
}

/// `\r\n` inside a value is a line break like `\n` (the value never holds the file's `\r`).
fn strip_cr(v: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len());
    for (i, &c) in v.iter().enumerate() {
        if c == b'\r' && v.get(i + 1) == Some(&b'\n') {
            continue;
        }
        out.push(c);
    }
    out
}

fn unescape(v: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(v.len());
    let mut i = 0;
    while i < v.len() {
        if v[i] == b'\\' && i + 1 < v.len() {
            let r = match v[i + 1] {
                b'n' => Some(b'\n'),
                b'r' => Some(b'\r'),
                b't' => Some(b'\t'),
                b'"' => Some(b'"'),
                b'\\' => Some(b'\\'),
                _ => None,
            };
            if let Some(r) = r {
                out.push(r);
                i += 2;
                continue;
            }
        }
        out.push(v[i]);
        i += 1;
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct MergeReport {
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    pub added: Vec<String>,
}

fn plain(v: &str) -> bool {
    v.chars().all(|c| !c.is_whitespace() && !matches!(c, '#' | '"' | '\'' | '`' | '\\'))
}

/// The value written back in the entry's own style where it can be.
fn encode(v: &str, e: &Entry, eol: &str) -> String {
    let double = |v: &str| {
        let mut s = String::from("\"");
        for c in v.chars() {
            match c {
                '\\' => s.push_str("\\\\"),
                '"' => s.push_str("\\\""),
                '\n' if e.multiline => s.push_str(eol),
                '\n' => s.push_str("\\n"),
                '\r' => s.push_str("\\r"),
                c => s.push(c),
            }
        }
        s.push('"');
        s
    };
    let multi_ok = e.multiline || !v.contains('\n');
    match e.quote {
        Quote::Single if !v.contains('\'') && multi_ok => format!("'{}'", if eol == "\r\n" { v.replace('\n', "\r\n") } else { v.to_string() }),
        Quote::Backtick if !v.contains('`') && multi_ok => format!("`{}`", if eol == "\r\n" { v.replace('\n', "\r\n") } else { v.to_string() }),
        Quote::None if plain(v) => v.to_string(),
        _ => double(v),
    }
}

/// The file with `now`'s values: every byte outside a changed value stays. Names `now` no longer has lose their
/// line (only names the file gave a value: lines Forge couldn't read are kept). With `add_new`, names only `now`
/// has go at the end under one comment.
pub fn render_merged(original: &[u8], doc: &Doc, now: &BTreeMap<String, String>, add_new: bool) -> (Vec<u8>, MergeReport) {
    let eol = if doc.shape.eol == "crlf" { "\r\n" } else { "\n" };
    let mut rep = MergeReport::default();
    let had = doc.values();
    // (range, replacement), non-overlapping.
    let mut edits: Vec<(Range<usize>, Vec<u8>)> = vec![];
    for (i, e) in doc.entries.iter().enumerate() {
        match now.get(&e.name) {
            None if had.contains_key(&e.name) => {
                edits.push((e.span.clone(), vec![]));
                if !rep.removed.contains(&e.name) {
                    rep.removed.push(e.name.clone());
                }
            }
            Some(v) if doc.last_of(&e.name) == Some(i) && e.value.as_deref() != Some(v.as_str()) => {
                edits.push((e.value_span.clone(), encode(v, e, eol).into_bytes()));
                rep.changed.push(e.name.clone());
            }
            _ => {}
        }
    }
    edits.sort_by_key(|x| x.0.start);
    let mut out = Vec::with_capacity(original.len() + 64);
    let mut at = 0;
    for (r, rep_bytes) in edits {
        out.extend_from_slice(&original[at..r.start]);
        out.extend_from_slice(&rep_bytes);
        at = r.end;
    }
    out.extend_from_slice(&original[at..]);
    if add_new {
        let names = doc.names();
        let new: Vec<(&String, &String)> = now.iter().filter(|(k, _)| !names.contains(k)).collect();
        if !new.is_empty() {
            if !out.is_empty() && !out.ends_with(b"\n") {
                out.extend_from_slice(eol.as_bytes());
            }
            out.extend_from_slice(format!("# Added in Forge{eol}").as_bytes());
            let blank = Entry { name: String::new(), value: None, line: 0, span: 0..0, value_span: 0..0, quote: Quote::None, export: false, comment: false, multiline: false };
            for (k, v) in new {
                out.extend_from_slice(format!("{k}={}{eol}", encode(v, &blank, eol)).as_bytes());
                rep.added.push(k.clone());
            }
        }
    }
    (out, rep)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files people really have: every shape the parser must leave alone.
    pub fn corpus() -> Vec<(&'static str, Vec<u8>)> {
        let pem = "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7\nVJTUt9Us8cKjMzEfYyjiWA4R4/M2bS1GB4t7NXp98C3SC6dVMvDuictGeurT8jNbvJZHtCSuYEvu\n-----END PRIVATE KEY-----";
        vec![
            ("comments and blanks", b"# Stripe test keys\n\nSTRIPE_KEY=sk_test_abc123\n\n# db\nDATABASE_URL=postgres://u:p@localhost/db # local\n".to_vec()),
            ("export and quotes", b"export API_URL=http://localhost:3000\nNAME='single quoted'\nGREETING=\"say \\\"hi\\\"\\n\"\nTICK=`back tick`\nEQ=a=b=c\nEMPTY=\nSPACES = spaced \n".to_vec()),
            ("crlf", b"# win\r\nA=1\r\nB=\"two words\"\r\n\r\nC=3\r\n".to_vec()),
            ("mixed eol", b"A=1\r\nB=2\nC=3\r\n".to_vec()),
            ("bom", b"\xef\xbb\xbfA=1\nB=2\n".to_vec()),
            ("no final newline", b"A=1\nB=last".to_vec()),
            ("tabs and unicode", b"\tA=caf\xc3\xa9\nB=\xe2\x9c\x93 ok\t# note\n".to_vec()),
            ("pem double", format!("TLS_KEY=\"{pem}\"\nAFTER=1\n").into_bytes()),
            ("pem single crlf", format!("TLS_KEY='{}'\r\nAFTER=1\r\n", pem.replace('\n', "\r\n")).into_bytes()),
            ("duplicates", b"API_URL=http://a\nX=1\nAPI_URL=http://b\n".to_vec()),
            ("not utf8", b"A=1\nB=\xff\xfe\nC=3\n".to_vec()),
            ("junk lines", b"just words\n1BAD=x\nGOOD=1\nKEY: value\n".to_vec()),
            ("refs and dotenvx", b"HOST=localhost\nURL=http://${HOST}:3000\nSECRET=\"encrypted:BDb7t...\"\n".to_vec()),
            ("empty", b"".to_vec()),
            ("only comments", b"# nothing here\n# yet\n".to_vec()),
            ("hash inside quotes", b"COLOR=\"#ff0000\" # red\nBARE=a#b\n".to_vec()),
        ]
    }

    #[test]
    fn round_trip_is_byte_exact() {
        let dir = std::env::temp_dir().join(format!("forge-dotenv-{}", crate::vault::random_hex(4)));
        let s = crate::vault::Sealer::load(&dir).unwrap();
        for (what, x) in corpus() {
            let sealed = s.seal_bytes(&x, b"forge-envfile\0p\0.env");
            assert_eq!(s.open_bytes(&sealed, b"forge-envfile\0p\0.env").as_deref(), Some(x.as_slice()), "seal: {what}");
            let d = parse(&x);
            let (back, rep) = render_merged(&x, &d, &d.values(), false);
            assert_eq!(back, x, "merge with the same values: {what}");
            assert_eq!(rep, MergeReport::default(), "{what}");
            // The spans cover the file: nothing is lost between items.
            let covered: usize = d.items.iter().map(|i| i.span.len()).sum();
            assert_eq!(covered + if d.shape.bom { 3 } else { 0 }, x.len(), "items cover every byte: {what}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parser() {
        let all: BTreeMap<_, _> = corpus().into_iter().collect();
        let d = parse(&all["export and quotes"]);
        let v = d.values();
        assert_eq!(v["API_URL"], "http://localhost:3000");
        assert_eq!(v["NAME"], "single quoted");
        assert_eq!(v["GREETING"], "say \"hi\"\n");
        assert_eq!(v["TICK"], "back tick");
        assert_eq!(v["EQ"], "a=b=c");
        assert_eq!(v["EMPTY"], "");
        assert_eq!(v["SPACES"], "spaced");
        assert!(d.shape.export && d.entries[0].export);
        assert_eq!(d.entries[1].quote, Quote::Single);
        let d = parse(&all["duplicates"]);
        assert_eq!(d.values()["API_URL"], "http://b", "last wins");
        assert_eq!(d.shape.dups, vec!["API_URL"]);
        assert_eq!(d.names(), vec!["API_URL", "X"]);
        let d = parse(&all["pem double"]);
        assert!(d.values()["TLS_KEY"].starts_with("-----BEGIN PRIVATE KEY-----\nMIIE"));
        assert_eq!(d.shape.multiline, vec!["TLS_KEY"]);
        assert_eq!(d.entries[1].line, 5, "line numbers count the value's lines");
        let d = parse(&all["pem single crlf"]);
        assert!(!d.values()["TLS_KEY"].contains('\r'), "no \\r in a value");
        assert_eq!(d.shape.eol, "crlf");
        let d = parse(&all["comments and blanks"]);
        assert_eq!(d.values()["DATABASE_URL"], "postgres://u:p@localhost/db");
        assert!(d.entries[1].comment);
        let d = parse(&all["hash inside quotes"]);
        assert_eq!(d.values()["COLOR"], "#ff0000");
        assert_eq!(d.values()["BARE"], "a#b");
        let d = parse(&all["not utf8"]);
        assert_eq!(d.values().keys().collect::<Vec<_>>(), vec!["A", "C"]);
        assert!(!d.shape.utf8);
        assert_eq!(d.problems, vec![Problem { line: 2, kind: "value is not UTF-8" }]);
        let d = parse(&all["junk lines"]);
        assert_eq!(d.names(), vec!["GOOD"]);
        assert_eq!(d.problems.iter().map(|p| p.line).collect::<Vec<_>>(), vec![1, 2, 4]);
        // A problem names the line, never its text.
        let d = parse(b"oops sk_live_supersecret123456\n");
        assert!(!format!("{:?}", d.problems).contains("sk_live"));
        let d = parse(&all["refs and dotenvx"]);
        assert_eq!(d.shape.refs, vec!["URL"]);
        assert!(d.shape.encrypted);
        let d = parse(&all["bom"]);
        assert!(d.shape.bom && d.values()["A"] == "1");
        let d = parse(&all["no final newline"]);
        assert!(!d.shape.final_newline && d.shape.lines == 2 && d.values()["B"] == "last");
        assert_eq!(parse(&all["mixed eol"]).shape.eol, "mixed");
        assert_eq!(parse(b"export=1\n").values()["export"], "1", "a name called export");
        assert_eq!(parse(b"A=\"never closed\nB=2\n").values()["B"], "2", "an unclosed quote stays on its line");
    }

    #[test]
    fn merge() {
        let x = b"# keys\r\nexport API_KEY='old' # rotate me\r\nPORT=3000\r\nOLD_FLAG=1\r\nAPI_URL=http://a\r\nAPI_URL=http://b\r\n".to_vec();
        let d = parse(&x);
        let mut now = d.values();
        now.insert("API_KEY".into(), "new value".into());
        now.insert("PORT".into(), "4000".into());
        now.remove("OLD_FLAG");
        now.insert("API_URL".into(), "http://c".into());
        now.insert("NEW_ONE".into(), "it's #1".into());
        let (out, rep) = render_merged(&x, &d, &now, false);
        assert_eq!(String::from_utf8(out.clone()).unwrap(), "# keys\r\nexport API_KEY='new value' # rotate me\r\nPORT=4000\r\nAPI_URL=http://a\r\nAPI_URL=http://c\r\n");
        assert_eq!(rep.changed, vec!["API_KEY", "PORT", "API_URL"]);
        assert_eq!(rep.removed, vec!["OLD_FLAG"]);
        assert!(rep.added.is_empty());
        let (out2, rep) = render_merged(&x, &d, &now, true);
        assert!(String::from_utf8(out2).unwrap().ends_with("API_URL=http://c\r\n# Added in Forge\r\nNEW_ONE=\"it's #1\"\r\n"));
        assert_eq!(rep.added, vec!["NEW_ONE"]);
        // Quote styles: bare -> double when needed, single -> double with a ', multi-line stays multi-line.
        let x = b"A=bare\nB='s'\nK=\"l1\nl2\"\n".to_vec();
        let d = parse(&x);
        let now: BTreeMap<String, String> = [("A", "two words"), ("B", "it's"), ("K", "m1\nm2")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        let (out, _) = render_merged(&x, &d, &now, false);
        assert_eq!(String::from_utf8(out.clone()).unwrap(), "A=\"two words\"\nB=\"it's\"\nK=\"m1\nm2\"\n");
        assert_eq!(parse(&out).values(), now, "what was written reads back");
        // Lines Forge couldn't read stay.
        let x = b"A=1\nB=\xff\n".to_vec();
        let (out, _) = render_merged(&x, &parse(&x), &BTreeMap::new(), false);
        assert_eq!(out, b"B=\xff\n");
    }
}
