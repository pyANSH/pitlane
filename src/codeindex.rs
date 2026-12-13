//! Code index for `code_search` / `code_outline`: SQLite FTS5 over symbol-sized chunks, plus a symbol table.
//! Replaces the Postgres trigram + tsvector index. Incremental: a file is re-read only when its size or mtime moved.
//! Symbols come from line patterns per language (fn, def, class, func, struct, interface, export const X = (...)).

use crate::store::{Project, Store};
use rusqlite::params;
use serde::Serialize;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

const MAX_FILE: u64 = 512 * 1024;
const MAX_FILES: usize = 20_000;
const SKIP: &[&str] = &[
    "node_modules", ".git", "dist", "build", ".next", ".nuxt", "target", "vendor", ".venv", "venv", "__pycache__",
    "coverage", ".turbo", ".cache", "out", ".svelte-kit", ".output", "Pods", ".gradle", "bin", "obj",
];

fn lang(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next()?;
    Some(match ext {
        "ts" | "tsx" | "mts" | "cts" => "typescript",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "py" => "python",
        "rs" => "rust",
        "go" => "go",
        "java" | "kt" | "kts" => "jvm",
        "rb" => "ruby",
        "php" => "php",
        "cs" => "csharp",
        "ex" | "exs" => "elixir",
        "swift" => "swift",
        "c" | "h" | "cc" | "cpp" | "hpp" => "c",
        "vue" | "svelte" | "astro" => "web",
        "sql" => "sql",
        "md" => "markdown",
        "toml" | "yaml" | "yml" | "json" => "config",
        "sh" | "ps1" => "shell",
        _ => return None,
    })
}

/// (kind, name) when a line declares something.
pub fn symbol(line: &str) -> Option<(&'static str, String)> {
    let t = line.trim_start();
    let t = ["export default ", "export ", "pub(crate) ", "pub ", "async ", "public ", "private ", "protected ", "static ", "abstract ", "override "]
        .iter()
        .fold(t, |acc, p| acc.strip_prefix(p).unwrap_or(acc));
    let t = t.strip_prefix("async ").unwrap_or(t);
    let word = |s: &str| -> String { s.chars().take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$').collect() };
    for (kw, kind) in [
        ("function* ", "function"), ("function ", "function"), ("fn ", "function"), ("def ", "function"), ("func ", "function"),
        ("class ", "class"), ("struct ", "struct"), ("enum ", "enum"), ("trait ", "trait"), ("interface ", "interface"),
        ("impl ", "impl"), ("type ", "type"), ("module ", "module"), ("defmodule ", "module"), ("mod ", "module"),
    ] {
        if let Some(rest) = t.strip_prefix(kw) {
            // Go methods: func (r *T) Name(
            let rest = if kw == "func " && rest.starts_with('(') { rest.split_once(')').map(|x| x.1.trim_start()).unwrap_or(rest) } else { rest };
            let rest = if kw == "impl " { rest.trim_start_matches(|c: char| c == '<' || c.is_alphanumeric() || c == '>' || c == ',' || c == ' ').trim_start() } else { rest };
            let n = word(if kw == "impl " { t.strip_prefix("impl ").unwrap_or("").trim_start_matches('<').trim_start() } else { rest });
            let _ = rest;
            if !n.is_empty() && n.chars().next().is_some_and(|c| !c.is_ascii_digit()) {
                return Some((kind, n));
            }
        }
    }
    for kw in ["const ", "let "] {
        if let Some(rest) = t.strip_prefix(kw) {
            let n = word(rest);
            let after = rest[n.len()..].trim_start();
            let after = after.strip_prefix(':').map(|a| a.split_once('=').map(|x| x.1).unwrap_or("")).unwrap_or(after.strip_prefix('=').unwrap_or(""));
            let a = after.trim_start();
            if !n.is_empty() && (a.starts_with('(') || a.starts_with("async") || a.starts_with("function") || a.contains("=>")) {
                return Some(("function", n));
            }
        }
    }
    None
}

fn walk(root: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>, ignore: &[String]) {
    if out.len() >= MAX_FILES {
        return;
    }
    let Ok(rd) = fs::read_dir(root.join(rel)) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') && name != ".github" {
            continue;
        }
        let r = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
        if ignored(&name, &r, ignore) || holds_values(&name) {
            continue;
        }
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            if !SKIP.contains(&name.as_str()) {
                walk(root, &r, out, ignore);
            }
        } else if ft.is_file() && lang(&name).is_some() && !name.ends_with(".min.js") && !name.ends_with(".lock") && name != "package-lock.json" {
            out.push((r, e.path()));
        }
    }
}

/// Files that hold values and must never reach `code_search`, whatever their language: the hook's list (`.env*`,
/// `.npmrc`, `secrets.json` ...), env-like names (`prod.env`), key and certificate files, and config files (json, yaml,
/// toml, ini) named for secrets or credentials. Source code about secrets (`secrets.ts`) is still indexed.
fn holds_values(name: &str) -> bool {
    let l = name.to_lowercase();
    if crate::hook::touches_env(name) || l.ends_with(".env") || l.contains(".env.") {
        return true;
    }
    if [".pem", ".key", ".p12", ".pfx", ".jks", ".keystore", ".kdbx"].iter().any(|x| l.ends_with(x)) || l.starts_with("id_rsa") || l.starts_with("id_ed25519") || l.starts_with("id_ecdsa") {
        return true;
    }
    let config = ["json", "yaml", "yml", "toml", "ini", "cfg", "conf", "properties"].iter().any(|x| l.ends_with(&format!(".{x}")));
    if config && ["secret", "credential", "password", "private", "token", "service-account", "serviceaccount"].iter().any(|x| l.contains(x)) {
        return true;
    }
    // Files that hold values by convention whatever they're called (L12): Terraform variables and state, .NET and
    // Spring settings, netrc, Firebase app configs, Cloudflare's wrangler file, database password files.
    [".tfvars", ".tfvars.json", ".tfstate", ".tfstate.backup"].iter().any(|x| l.ends_with(x))
        || (l.starts_with("appsettings") && l.ends_with(".json"))
        || ((l.starts_with("application") || l.starts_with("bootstrap")) && [".yml", ".yaml", ".properties"].iter().any(|x| l.ends_with(x)))
        || [
            "wrangler.toml", "wrangler.json", "wrangler.jsonc", "google-services.json", "googleservice-info.plist", ".netrc", "_netrc", ".pgpass", ".my.cnf", ".git-credentials", ".dockercfg", "credentials",
            "credentials.json", "secrets.yml", "secrets.yaml", "local.settings.json",
        ]
        .contains(&l.as_str())
}

/// .gitignore lines, comments and negations dropped. Kept as written (a trailing `/` is dropped; a leading `/` stays:
/// it anchors the pattern to the project root).
fn gitignore(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join(".gitignore"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().trim_end_matches('/').to_string())
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with('!'))
        .collect()
}

/// Does a .gitignore line hide this entry? `name` is the last segment, `rel` the path from the project root. A pattern
/// with a slash in it (or a leading one) is matched against the whole path; any other against the name, at any depth.
/// `*`, `?`, `[a]` and `{a,b}` work inside one segment; a `**` segment stands for any number of folders.
fn ignored(name: &str, rel: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| {
        let anchored = p.contains('/');
        let p = p.trim_start_matches('/');
        if !anchored {
            return crate::hook::glob_match(&p.chars().collect::<Vec<_>>(), &name.chars().collect::<Vec<_>>());
        }
        let (ps, rs): (Vec<&str>, Vec<&str>) = (p.split('/').collect(), rel.split('/').collect());
        path_match(&ps, &rs)
    })
}

fn path_match(pat: &[&str], path: &[&str]) -> bool {
    match pat.first() {
        None => path.is_empty(),
        Some(&"**") => (0..=path.len()).any(|i| path_match(&pat[1..], &path[i..])),
        Some(seg) => path.first().is_some_and(|s| crate::hook::glob_match(&seg.chars().collect::<Vec<_>>(), &s.chars().collect::<Vec<_>>())) && path_match(&pat[1..], &path[1..]),
    }
}

#[derive(Serialize)]
pub struct IndexRun {
    pub files: usize,
    pub changed: usize,
    pub symbols: usize,
    pub ms: u128,
}

type IndexQueue = std::sync::Mutex<(std::collections::VecDeque<(Store, String)>, bool)>;

fn queue() -> &'static IndexQueue {
    static Q: std::sync::OnceLock<IndexQueue> = std::sync::OnceLock::new();
    Q.get_or_init(Default::default)
}

/// Queues a project for indexing on the one background worker (FIFO, each project once). Importing 70 projects
/// starts one thread, not 70.
pub fn enqueue(store: &Store, project: &str) {
    let mut g = queue().lock().unwrap();
    if !g.0.iter().any(|(s, p)| p == project && s.same(store)) {
        g.0.push_back((store.clone(), project.to_string()));
    }
    if g.1 {
        return;
    }
    g.1 = true;
    std::thread::spawn(move || {
        loop {
            let next = {
                let mut g = queue().lock().unwrap();
                match g.0.pop_front() {
                    Some(x) => x,
                    None => {
                        g.1 = false;
                        return;
                    }
                }
            };
            if let Some(p) = next.0.project(&next.1) {
                let _ = index(&next.0, &p, false);
            }
        }
    });
}

/// Projects waiting for the index worker.
#[cfg(test)]
pub fn queued(store: &Store) -> Vec<String> {
    queue().lock().unwrap().0.iter().filter(|(s, _)| s.same(store)).map(|(_, p)| p.clone()).collect()
}

pub fn index(store: &Store, p: &Project, full: bool) -> Result<IndexRun, String> {
    let t0 = Instant::now();
    let root = PathBuf::from(&p.path);
    let mut files = vec![];
    walk(&root, "", &mut files, &gitignore(&root));
    let known: std::collections::HashMap<String, String> = store.with(|c| {
        let mut st = c.prepare("SELECT path, hash FROM code_files WHERE project_id=?")?;
        st.query_map([&p.id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    })?;
    let mut changed = 0;
    let mut nsym = 0;
    let present: std::collections::HashSet<&str> = files.iter().map(|(r, _)| r.as_str()).collect();
    let gone: Vec<&String> = known.keys().filter(|k| !present.contains(k.as_str())).collect();
    store.with(|c| {
        let tx = c.unchecked_transaction()?;
        for g in &gone {
            tx.execute("DELETE FROM code_files WHERE project_id=? AND path=?", params![p.id, g])?;
            tx.execute("DELETE FROM code_symbols WHERE project_id=? AND path=?", params![p.id, g])?;
            tx.execute("DELETE FROM code_chunks WHERE project_id=? AND path=?", params![p.id, g])?;
        }
        tx.commit()
    })?;
    for (rel, abs) in &files {
        let Ok(m) = fs::metadata(abs) else { continue };
        if m.len() > MAX_FILE {
            continue;
        }
        let mt = m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
        let hash = format!("{}-{mt}", m.len());
        if !full && known.get(rel) == Some(&hash) {
            continue;
        }
        let Ok(text) = fs::read_to_string(abs) else { continue };
        changed += 1;
        let lines: Vec<&str> = text.lines().collect();
        let mut syms: Vec<(usize, &str, String, String)> = vec![];
        for (i, l) in lines.iter().enumerate() {
            if let Some((k, n)) = symbol(l) {
                syms.push((i + 1, k, n, l.trim().chars().take(160).collect()));
            }
        }
        nsym += syms.len();
        // Chunks: from each symbol to the next (max 60 lines); files without symbols in 60-line windows.
        let mut chunks: Vec<(usize, usize, String)> = vec![];
        if syms.is_empty() {
            let mut s = 1;
            while s <= lines.len() {
                chunks.push((s, (s + 59).min(lines.len()), String::new()));
                s += 60;
            }
        } else {
            if syms[0].0 > 1 {
                chunks.push((1, (syms[0].0 - 1).min(60), String::new()));
            }
            for (i, s) in syms.iter().enumerate() {
                let end = syms.get(i + 1).map(|n| n.0 - 1).unwrap_or(lines.len()).min(s.0 + 59).max(s.0);
                chunks.push((s.0, end, s.2.clone()));
            }
        }
        store.with(|c| {
            let tx = c.unchecked_transaction()?;
            tx.execute("DELETE FROM code_symbols WHERE project_id=? AND path=?", params![p.id, rel])?;
            tx.execute("DELETE FROM code_chunks WHERE project_id=? AND path=?", params![p.id, rel])?;
            tx.execute(
                "INSERT INTO code_files(project_id,path,hash,lang,lines) VALUES(?,?,?,?,?) ON CONFLICT(project_id,path) DO UPDATE SET hash=excluded.hash, lines=excluded.lines",
                params![p.id, rel, hash, lang(rel).unwrap_or("text"), lines.len() as i64],
            )?;
            for (line, kind, name, sig) in &syms {
                tx.execute("INSERT INTO code_symbols(project_id,path,line,kind,name,signature) VALUES(?,?,?,?,?,?)", params![p.id, rel, *line as i64, kind, name, sig])?;
            }
            for (s, e, sym) in &chunks {
                let body = lines[s - 1..*e].join("\n");
                tx.execute(
                    "INSERT INTO code_chunks(content,symbol,project_id,path,start_line,end_line) VALUES(?,?,?,?,?,?)",
                    params![format!("{rel}\n{body}"), sym, p.id, rel, *s as i64, *e as i64],
                )?;
            }
            tx.commit()
        })?;
    }
    Ok(IndexRun { files: files.len(), changed, symbols: nsym, ms: t0.elapsed().as_millis() })
}

/// FTS5 query from free text: each word as a prefix term, OR'd, so `start server` finds `startServer` chunks too.
fn fts_query(q: &str) -> String {
    let mut terms: Vec<String> = vec![];
    for w in q.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if w.len() < 2 {
            continue;
        }
        // split camelCase and snake_case into parts too
        let mut part = String::new();
        let mut parts = vec![];
        for (i, ch) in w.chars().enumerate() {
            if ch == '_' || (ch.is_uppercase() && i > 0 && !part.is_empty()) {
                if !part.is_empty() {
                    parts.push(std::mem::take(&mut part));
                }
                if ch == '_' {
                    continue;
                }
            }
            part.push(ch.to_ascii_lowercase());
        }
        if !part.is_empty() {
            parts.push(part);
        }
        for p in parts {
            if p.len() >= 2 {
                terms.push(format!("\"{p}\"*"));
            }
        }
    }
    terms.join(" OR ")
}

pub fn search(store: &Store, query: &str, project: Option<&str>, limit: usize, full: bool) -> Result<Value, String> {
    let fq = fts_query(query);
    if fq.is_empty() {
        return Ok(json!({"results": []}));
    }
    let rows: Vec<Value> = store.with(|c| {
        let mut st = c.prepare(
            "SELECT project_id, path, start_line, end_line, symbol, content, bm25(code_chunks, 1.0, 4.0) AS score
             FROM code_chunks WHERE code_chunks MATCH ?1 AND (?2 IS NULL OR project_id = ?2)
             ORDER BY score LIMIT ?3",
        )?;
        st.query_map(params![fq, project, limit as i64], |r| {
            let content: String = r.get(5)?;
            let body = content.split_once('\n').map(|x| x.1).unwrap_or("");
            let excerpt: String = if full { body.to_string() } else { body.lines().take(12).collect::<Vec<_>>().join("\n") };
            Ok(json!({
                "projectId": r.get::<_, String>(0)?, "path": r.get::<_, String>(1)?,
                "startLine": r.get::<_, i64>(2)?, "endLine": r.get::<_, i64>(3)?,
                "symbol": r.get::<_, String>(4)?, "excerpt": excerpt
            }))
        })?
        .collect()
    })?;
    Ok(json!({"results": rows}))
}

pub fn outline(store: &Store, project: &str, path: Option<&str>) -> Result<Value, String> {
    store.with(|c| match path {
        Some(p) => {
            let mut st = c.prepare("SELECT line, kind, name, signature FROM code_symbols WHERE project_id=? AND path=? ORDER BY line")?;
            let syms: Vec<Value> = st
                .query_map(params![project, p], |r| Ok(json!({"line": r.get::<_, i64>(0)?, "kind": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?, "signature": r.get::<_, String>(3)?})))?
                .collect::<Result<_, _>>()?;
            Ok(json!({"path": p, "symbols": syms}))
        }
        None => {
            let mut st = c.prepare(
                "SELECT f.path, f.lines, (SELECT group_concat(name, ', ') FROM (SELECT name FROM code_symbols s WHERE s.project_id=f.project_id AND s.path=f.path AND s.kind IN ('class','struct','function','interface','trait','enum','type') ORDER BY line LIMIT 12))
                 FROM code_files f WHERE f.project_id=? ORDER BY f.path",
            )?;
            let files: Vec<Value> = st
                .query_map([project], |r| Ok(json!({"path": r.get::<_, String>(0)?, "lines": r.get::<_, i64>(1)?, "symbols": r.get::<_, Option<String>>(2)?.unwrap_or_default()})))?
                .collect::<Result<_, _>>()?;
            Ok(json!({"files": files}))
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn symbols() {
        assert_eq!(symbol("export async function startServer(port) {"), Some(("function", "startServer".into())));
        assert_eq!(symbol("pub fn open(path: &Path)"), Some(("function", "open".into())));
        assert_eq!(symbol("    def handle(self):"), Some(("function", "handle".into())));
        assert_eq!(symbol("func (s *Srv) Listen() error {"), Some(("function", "Listen".into())));
        assert_eq!(symbol("export const useThing = () => {"), Some(("function", "useThing".into())));
        assert_eq!(symbol("export const LIMIT = 5"), None);
        assert_eq!(symbol("class Foo extends Bar {"), Some(("class", "Foo".into())));
        assert_eq!(symbol("impl Engine {"), Some(("impl", "Engine".into())));
    }
    #[test]
    fn index_and_search() {
        let d = std::env::temp_dir().join(format!("forge-ci-{}", crate::vault::random_hex(4)));
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("node_modules/x")).unwrap();
        fs::write(d.join("src/server.ts"), "import x from 'y'\nexport function startServer(port: number) {\n  return listen(port)\n}\nexport class UserRepo {\n  find() {}\n}\n").unwrap();
        fs::write(d.join("node_modules/x/index.js"), "function startServer(){}").unwrap();
        let s = Store::memory();
        let p = Project { id: "p".into(), name: "p".into(), path: d.to_string_lossy().into(), stack: "node".into(), stacks: vec![], kind: "app".into(), group_id: None, run_env: "dev".into(), folder: "personal".into(), created_at: 0 };
        s.insert_project(&p).unwrap();
        let r = index(&s, &p, false).unwrap();
        assert_eq!(r.files, 1);
        assert_eq!(index(&s, &p, false).unwrap().changed, 0, "unchanged files are skipped");
        let hits = search(&s, "start server", Some("p"), 5, false).unwrap();
        assert_eq!(hits["results"][0]["symbol"], "startServer");
        assert_eq!(hits["results"][0]["startLine"], 2);
        let o = outline(&s, "p", Some("src/server.ts")).unwrap();
        assert_eq!(o["symbols"].as_array().unwrap().len(), 2);
        let _ = fs::remove_dir_all(d);
    }

    /// L12: files that hold values by convention are left out by name; ordinary code and config are not.
    #[test]
    fn conventional_value_files_are_left_out() {
        for n in ["terraform.tfvars", "prod.auto.tfvars.json", "terraform.tfstate", "appsettings.Production.json", "application.yml", "application-prod.properties", "wrangler.toml", "google-services.json", "credentials.json", "local.settings.json"] {
            assert!(holds_values(n), "{n}");
        }
        for n in ["main.tf", "package.json", "tsconfig.json", "app.yml", "settings.py", "docker-compose.yml", "Cargo.toml", "appsettings.ts"] {
            assert!(!holds_values(n), "{n}");
        }
    }

    #[test]
    fn value_files_are_not_indexed_and_gitignore_globs_are_honoured() {
        let d = std::env::temp_dir().join(format!("forge-ci-{}", crate::vault::random_hex(4)));
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("gen/deep")).unwrap();
        fs::create_dir_all(d.join("config")).unwrap();
        let canary = "CANARY_value_7f3a";
        let code = "export function visible() { return 1 }\n";
        fs::write(d.join("src/app.ts"), code).unwrap();
        fs::write(d.join("src/secrets.ts"), "export function loadSecrets() { return 2 }\n").unwrap();
        for f in ["secrets.json", "config/credentials.yaml", "prod.env", "server.key", "src/service-account.json", ".npmrc"] {
            fs::write(d.join(f), format!("{{\"k\": \"{canary}\"}}")).unwrap();
        }
        fs::write(d.join("gen/deep/out.ts"), "export function generated() { return 3 }\n").unwrap();
        fs::write(d.join("src/app.generated.ts"), "export function viaGlob() { return 4 }\n").unwrap();
        fs::write(d.join("src/keep.ts"), "export function kept() { return 5 }\n").unwrap();
        fs::write(d.join(".gitignore"), "# c\n*.generated.ts\n/gen\n!src/keep.ts\nsrc/**/nothing\n").unwrap();
        let s = Store::memory();
        let p = Project { id: "p".into(), name: "p".into(), path: d.to_string_lossy().into(), stack: "node".into(), stacks: vec![], kind: "app".into(), group_id: None, run_env: "dev".into(), folder: "personal".into(), created_at: 0 };
        s.insert_project(&p).unwrap();
        index(&s, &p, true).unwrap();
        let listed = outline(&s, "p", None).unwrap();
        let paths: Vec<&str> = listed["files"].as_array().unwrap().iter().filter_map(|f| f["path"].as_str()).collect();
        assert_eq!(paths, vec!["src/app.ts", "src/keep.ts", "src/secrets.ts"], "{paths:?}");
        let hits = search(&s, canary, Some("p"), 10, false).unwrap();
        assert!(hits["results"].as_array().unwrap().is_empty(), "a value file was served: {hits}");
        assert!(ignored("x.generated.ts", "a/x.generated.ts", &["*.generated.ts".to_string()]));
        assert!(!ignored("gen", "src/gen", &["/gen".to_string()]));
        assert!(ignored("c.ts", "a/b/c.ts", &["a/**/c.ts".to_string()]));
        let _ = fs::remove_dir_all(d);
    }
}
