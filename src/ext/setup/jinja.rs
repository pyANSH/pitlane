//! The slice of Copier's template language Forge's own templates use: `{{ name }}`, string literals, `.method()` and
//! `| filter` chains (lower, upper, title, replace, strip, capitalize, to_nice_yaml), `{{-` / `-}}` whitespace control,
//! and copier.yml's questions with Jinja defaults. Hand-written: no template engine crate. When `copier` itself is on
//! PATH Forge uses it instead (templates.rs), so a project can take template updates later.

use std::collections::BTreeMap;

pub type Vars = BTreeMap<String, String>;

/// Renders `src` with `vars`. An unknown variable, filter or a broken tag is an error, never silently empty.
pub fn render(src: &str, vars: &Vars) -> Result<String, String> {
    let mut out = String::with_capacity(src.len());
    let mut rest = src;
    while let Some(i) = rest.find("{{") {
        out.push_str(&rest[..i]);
        let mut body = &rest[i + 2..];
        if let Some(b) = body.strip_prefix('-') {
            body = b;
            let t = out.trim_end().len();
            out.truncate(t);
        }
        let end = close_of(body).ok_or_else(|| format!("unclosed {{{{ near `{}`", snippet(&rest[i..])))?;
        let mut expr = &body[..end];
        let mut after = &body[end + 2..];
        if let Some(e) = expr.trim_end().strip_suffix('-') {
            expr = e;
            after = after.trim_start();
        }
        out.push_str(&eval(expr, vars)?);
        rest = after;
    }
    out.push_str(rest);
    Ok(out)
}

fn snippet(s: &str) -> String {
    s.chars().take(40).collect()
}

/// Where the tag's `}}` is, skipping quoted strings (`{{ '}}' }}`).
fn close_of(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut q: Option<u8> = None;
    let mut i = 0;
    while i < b.len() {
        match (q, b[i]) {
            (Some(c), x) if x == c => q = None,
            (Some(_), b'\\') => i += 1,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => q = Some(b[i]),
            (None, b'}') if b.get(i + 1) == Some(&b'}') => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

struct P<'a> {
    s: &'a [u8],
    i: usize,
}

impl P<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }
    fn ident(&mut self) -> Option<String> {
        let start = self.i;
        while self.i < self.s.len() && (self.s[self.i].is_ascii_alphanumeric() || self.s[self.i] == b'_') {
            self.i += 1;
        }
        (self.i > start && !self.s[start].is_ascii_digit()).then(|| String::from_utf8_lossy(&self.s[start..self.i]).into_owned())
    }
    fn literal(&mut self) -> Result<String, String> {
        let q = self.s[self.i];
        self.i += 1;
        let mut out = Vec::new();
        while self.i < self.s.len() {
            let c = self.s[self.i];
            self.i += 1;
            if c == q {
                return Ok(String::from_utf8_lossy(&out).into_owned());
            }
            if c == b'\\' && self.i < self.s.len() {
                let n = self.s[self.i];
                self.i += 1;
                out.push(match n {
                    b'n' => b'\n',
                    b't' => b'\t',
                    x => x,
                });
                continue;
            }
            out.push(c);
        }
        Err("unclosed string".into())
    }
    fn args(&mut self) -> Result<Vec<String>, String> {
        let mut v = vec![];
        self.ws();
        if self.peek() != Some(b'(') {
            return Ok(v);
        }
        self.i += 1;
        loop {
            self.ws();
            match self.peek() {
                Some(b')') => {
                    self.i += 1;
                    return Ok(v);
                }
                Some(b',') => self.i += 1,
                Some(b'\'' | b'"') => v.push(self.literal()?),
                Some(c) if c.is_ascii_digit() || c == b'-' => {
                    let start = self.i;
                    self.i += 1;
                    while self.peek().is_some_and(|c| c.is_ascii_digit() || c == b'.') {
                        self.i += 1;
                    }
                    v.push(String::from_utf8_lossy(&self.s[start..self.i]).into_owned());
                }
                _ => return Err("bad argument list".into()),
            }
        }
    }
}

fn eval(expr: &str, vars: &Vars) -> Result<String, String> {
    let mut p = P { s: expr.as_bytes(), i: 0 };
    p.ws();
    let mut val = match p.peek() {
        Some(b'\'' | b'"') => p.literal()?,
        _ => {
            let name = p.ident().ok_or_else(|| format!("can't read `{}`", expr.trim()))?;
            vars.get(&name).cloned().ok_or_else(|| format!("unknown variable `{name}`"))?
        }
    };
    loop {
        p.ws();
        match p.peek() {
            None => return Ok(val),
            Some(b'.') | Some(b'|') => {
                p.i += 1;
                p.ws();
                let f = p.ident().ok_or("expected a filter or method name")?;
                let args = p.args()?;
                val = apply(&f, &val, &args)?;
            }
            Some(c) => return Err(format!("unexpected `{}` in `{}`", c as char, expr.trim())),
        }
    }
}

fn apply(f: &str, v: &str, a: &[String]) -> Result<String, String> {
    Ok(match (f, a) {
        ("lower", []) => v.to_lowercase(),
        ("upper", []) => v.to_uppercase(),
        ("title", []) => title(v),
        ("capitalize", []) => {
            let l = v.to_lowercase();
            let mut c = l.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        }
        ("strip" | "trim", []) => v.trim().to_string(),
        ("replace", [from, to]) if !from.is_empty() => v.replace(from.as_str(), to),
        ("default", [d]) => if v.is_empty() { d.clone() } else { v.to_string() },
        ("to_nice_yaml", []) => v.to_string(), // `_copier_answers` already holds YAML
        _ => return Err(format!("unsupported filter `{f}`")),
    })
}

/// Python's str.title(): the first letter of each run of letters upper-case, the rest lower-case.
pub fn title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_alpha = false;
    for c in s.chars() {
        if c.is_alphabetic() {
            if prev_alpha { out.extend(c.to_lowercase()) } else { out.extend(c.to_uppercase()) }
            prev_alpha = true;
        } else {
            out.push(c);
            prev_alpha = false;
        }
    }
    out
}

// copier.yml -----------------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub name: String,
    pub kind: String,
    pub default: String,
    pub help: String,
    /// `when: false`: computed, never asked and not saved in the answers file.
    pub computed: bool,
}

/// The questions of a copier.yml (top-level keys not starting with `_`), in order.
pub fn questions(yml: &str) -> Vec<Question> {
    let mut out: Vec<Question> = vec![];
    for line in yml.lines() {
        if line.trim_start().starts_with('#') || line.trim().is_empty() {
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');
        if !indented {
            let key = line.split(':').next().unwrap_or("").trim();
            if !key.starts_with('_') && !key.is_empty() && line.trim_end().ends_with(':') {
                out.push(Question { name: key.into(), kind: "str".into(), default: String::new(), help: String::new(), computed: false });
            } else {
                out.push(Question { name: String::new(), kind: String::new(), default: String::new(), help: String::new(), computed: false });
            }
            continue;
        }
        let Some(q) = out.last_mut().filter(|q| !q.name.is_empty()) else { continue };
        let t = line.trim();
        let Some((k, v)) = t.split_once(':') else { continue };
        let v = unquote(v.trim());
        match k.trim() {
            "type" => q.kind = v,
            "default" => q.default = v,
            "help" => q.help = v,
            "when" => q.computed = v == "false",
            _ => {}
        }
    }
    out.retain(|q| !q.name.is_empty());
    out
}

fn unquote(v: &str) -> String {
    if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) {
        let inner = &v[1..v.len() - 1];
        if v.starts_with('"') { inner.replace("\\\"", "\"").replace("\\\\", "\\") } else { inner.replace("''", "'") }
    } else {
        v.to_string()
    }
}

/// Every question answered: what was given, else its default rendered with the answers so far.
pub fn answers(qs: &[Question], given: &Vars) -> Result<Vars, String> {
    let mut vars = Vars::new();
    for q in qs {
        let v = match given.get(&q.name) {
            Some(v) if !q.computed => v.clone(),
            _ => render(&q.default, &vars)?,
        };
        if q.kind == "int" && v.parse::<i64>().is_err() {
            return Err(format!("{} must be a number, not `{v}`", q.name));
        }
        vars.insert(q.name.clone(), v);
    }
    Ok(vars)
}

/// The answers file body (what Copier's `to_nice_yaml` writes): the asked questions, sorted, plus `_src_path`.
pub fn answers_yaml(qs: &[Question], vars: &Vars, src: &str) -> String {
    let mut out = format!("_src_path: {}\n", yaml_scalar(src, true));
    let mut asked: Vec<&Question> = qs.iter().filter(|q| !q.computed).collect();
    asked.sort_by(|a, b| a.name.cmp(&b.name));
    for q in asked {
        if let Some(v) = vars.get(&q.name) {
            out.push_str(&format!("{}: {}\n", q.name, yaml_scalar(v, q.kind != "int")));
        }
    }
    out
}

pub fn yaml_scalar(v: &str, is_str: bool) -> String {
    let special = v.is_empty()
        || v.starts_with(|c: char| "-?:,[]{}#&*!|>'\"%@` ".contains(c))
        || v.ends_with(' ')
        || v.contains(": ")
        || v.contains(" #")
        || v.contains('\n')
        || (is_str && (v.parse::<f64>().is_ok() || ["true", "false", "yes", "no", "null", "~", "on", "off"].contains(&v.to_lowercase().as_str())));
    if special { format!("'{}'", v.replace('\'', "''")) } else { v.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(kv: &[(&str, &str)]) -> Vars {
        kv.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn expressions() {
        let v = vars(&[("project_name", "My-Shop.app"), ("port", "5173")]);
        assert_eq!(render("{{ project_name }}:{{port}}", &v).unwrap(), "My-Shop.app:5173");
        assert_eq!(render("{{ project_name | lower | replace('-', '_') | replace('.', '_') }}", &v).unwrap(), "my_shop_app");
        assert_eq!(
            render("{{ project_name.replace('-', ' ').replace('_', ' ').replace('.', ' ').title().replace(' ', '') }}", &v).unwrap(),
            "MyShopApp"
        );
        assert_eq!(render("style={{ '{{' }} a: 1 {{ '}}' }}", &v).unwrap(), "style={{ a: 1 }}");
        assert_eq!(render("[mod: { {{- project_name | lower }}.App]", &v).unwrap(), "[mod: {my-shop.app.App]");
        assert_eq!(render("x\n{{ port -}}\n\ny", &v).unwrap(), "x\n5173y");
        assert!(render("{{ nope }}", &v).is_err());
        assert!(render("{{ port | frobnicate }}", &v).is_err());
        assert!(render("{{ port", &v).is_err());
        assert_eq!(title("hello wORLD 2go"), "Hello World 2Go");
    }

    #[test]
    fn copier_questions_and_answers() {
        let yml = "# c\n_min_copier_version: \"9.0.0\"\n_exclude:\n  - copier.yml\nproject_name:\n  type: str\n  help: Name\n  default: app\nport:\n  type: int\n  default: 4000\napp_name:\n  type: str\n  default: \"{{ project_name | lower | replace('-', '_') }}\"\n  when: false\n";
        let qs = questions(yml);
        assert_eq!(qs.iter().map(|q| q.name.as_str()).collect::<Vec<_>>(), ["project_name", "port", "app_name"]);
        assert!(qs[2].computed && qs[1].kind == "int");
        let a = answers(&qs, &vars(&[("project_name", "Big-Shop"), ("app_name", "ignored")])).unwrap();
        assert_eq!(a["port"], "4000");
        assert_eq!(a["app_name"], "big_shop");
        assert_eq!(answers_yaml(&qs, &a, "forge:phoenix"), "_src_path: forge:phoenix\nport: 4000\nproject_name: Big-Shop\n");
        assert!(answers(&qs, &vars(&[("port", "abc")])).is_err());
        assert_eq!(yaml_scalar("123", true), "'123'");
        assert_eq!(yaml_scalar("a: b", true), "'a: b'");
    }
}
