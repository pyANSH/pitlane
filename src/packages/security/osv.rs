//! Dependency advisories from OSV (https://osv.dev): the project's lock files are read here (npm, crates.io, PyPI,
//! Go), every (package, version) goes to OSV's batch query in one request, and each advisory found is looked up once
//! for its severity, summary and fixed version (kept in memory for the engine's life). HTTP goes through an [`Http`]
//! function, so tests answer for OSV.

use super::rules::{Finding, Severity};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

/// `(url, body)`: a POST with a JSON body when `body` is set, else a GET. The JSON answer.
pub type Http<'a> = &'a dyn Fn(&str, Option<&Value>) -> Result<Value, String>;

pub const BATCH_URL: &str = "https://api.osv.dev/v1/querybatch";
pub const VULN_URL: &str = "https://api.osv.dev/v1/vulns/";
/// OSV takes up to 1000 queries per batch.
const BATCH_MAX: usize = 1000;
/// Advisories looked up per scan (the rest say "see osv.dev").
const DETAILS_MAX: usize = 60;

/// The real thing: 20 s per request.
pub fn real_http(url: &str, body: Option<&Value>) -> Result<Value, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build().into();
    let mut r = match body {
        Some(b) => agent.post(url).send_json(b),
        None => agent.get(url).call(),
    }
    .map_err(|e| format!("OSV didn't answer: {e}"))?;
    r.body_mut().read_json::<Value>().map_err(|e| format!("OSV's answer couldn't be read: {e}"))
}

/// One dependency: OSV's ecosystem name, the package, its version, and the lock file it came from.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Dep {
    pub ecosystem: &'static str,
    pub name: String,
    pub version: String,
    pub file: String,
}

// lock files -------------------------------------------------------------------------------------------------------------

/// `package-lock.json` (v1 `dependencies`, v2/v3 `packages`).
pub fn npm_lock(text: &str, file: &str) -> Vec<Dep> {
    let Ok(v) = serde_json::from_str::<Value>(text) else { return vec![] };
    let mut out = BTreeSet::new();
    if let Some(p) = v["packages"].as_object() {
        for (k, x) in p {
            let Some(name) = k.rsplit("node_modules/").next().filter(|n| !n.is_empty() && k.contains("node_modules/")) else { continue };
            if let Some(ver) = x["version"].as_str()
                && x["link"] != true
            {
                out.insert(Dep { ecosystem: "npm", name: name.into(), version: ver.into(), file: file.into() });
            }
        }
    } else {
        fn walk(m: &serde_json::Map<String, Value>, file: &str, out: &mut BTreeSet<Dep>) {
            for (k, x) in m {
                if let Some(ver) = x["version"].as_str() {
                    out.insert(Dep { ecosystem: "npm", name: k.clone(), version: ver.into(), file: file.into() });
                }
                if let Some(d) = x["dependencies"].as_object() {
                    walk(d, file, out);
                }
            }
        }
        if let Some(d) = v["dependencies"].as_object() {
            walk(d, file, &mut out);
        }
    }
    out.into_iter().collect()
}

/// `[[package]]` tables with `name = "..."` and `version = "..."` (Cargo.lock, poetry.lock, uv.lock). Cargo.lock: only
/// crates from a registry (`source = "registry+..."`), never the project's own.
pub fn toml_packages(text: &str, file: &str, ecosystem: &'static str) -> Vec<Dep> {
    let mut out = BTreeSet::new();
    let flush = |name: &mut Option<String>, ver: &mut Option<String>, source: &mut Option<String>, out: &mut BTreeSet<Dep>| {
        if let (Some(n), Some(v)) = (name.take(), ver.take()) {
            let own = ecosystem == "crates.io" && !source.as_deref().is_some_and(|s| s.starts_with("registry+"));
            if !own {
                out.insert(Dep { ecosystem, name: n, version: v, file: file.into() });
            }
        }
        *source = None;
    };
    let (mut name, mut ver, mut source) = (None, None, None);
    let mut in_pkg = false;
    for l in text.lines().map(str::trim) {
        if l.starts_with('[') {
            flush(&mut name, &mut ver, &mut source, &mut out);
            in_pkg = l == "[[package]]";
            continue;
        }
        if !in_pkg {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else { continue };
        let v = v.trim().trim_matches('"').to_string();
        match k.trim() {
            "name" => name = Some(v),
            "version" => ver = Some(v),
            "source" => source = Some(v),
            _ => {}
        }
    }
    flush(&mut name, &mut ver, &mut source, &mut out);
    out.into_iter().collect()
}

/// `requirements*.txt`: pinned lines only (`name==1.2.3`, extras and markers dropped).
pub fn requirements(text: &str, file: &str) -> Vec<Dep> {
    text.lines()
        .filter_map(|l| {
            let l = l.split('#').next()?.split(';').next()?.trim();
            let (n, v) = l.split_once("==")?;
            let n = n.split('[').next()?.trim();
            let v = v.split([',', ' ']).next()?.trim();
            (!n.is_empty() && !v.is_empty() && !v.contains('*')).then(|| Dep { ecosystem: "PyPI", name: n.to_string(), version: v.to_string(), file: file.into() })
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// `go.sum`: one entry per module and version (`/go.mod` lines folded in). OSV's Go versions have no `v`.
pub fn go_sum(text: &str, file: &str) -> Vec<Dep> {
    text.lines()
        .filter_map(|l| {
            let mut p = l.split_whitespace();
            let (m, v) = (p.next()?, p.next()?);
            let v = v.trim_end_matches("/go.mod").trim_start_matches('v');
            Some(Dep { ecosystem: "Go", name: m.to_string(), version: v.to_string(), file: file.into() })
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The lock files under `root` (three folders deep, never inside node_modules, .git, target...), parsed.
pub fn deps_of(root: &Path, skip: &dyn Fn(&str) -> bool) -> Vec<Dep> {
    fn walk(root: &Path, rel: &str, depth: usize, skip: &dyn Fn(&str) -> bool, out: &mut Vec<Dep>) {
        let dir = if rel.is_empty() { root.to_path_buf() } else { root.join(rel) };
        let Ok(rd) = std::fs::read_dir(&dir) else { return };
        for f in rd.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            if skip(&child) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(f.path()) else { continue };
            if meta.is_dir() {
                if depth < 3 && !super::checks::SKIP_DIRS.contains(&name.as_str()) {
                    walk(root, &child, depth + 1, skip, out);
                }
                continue;
            }
            if !meta.is_file() || meta.len() > 50 * 1024 * 1024 {
                continue;
            }
            let parse: Option<fn(&str, &str) -> Vec<Dep>> = match name.as_str() {
                "package-lock.json" | "npm-shrinkwrap.json" => Some(npm_lock),
                "Cargo.lock" => Some(|t, f| toml_packages(t, f, "crates.io")),
                "poetry.lock" | "uv.lock" => Some(|t, f| toml_packages(t, f, "PyPI")),
                "go.sum" => Some(go_sum),
                n if n.starts_with("requirements") && n.ends_with(".txt") => Some(requirements),
                _ => None,
            };
            if let Some(p) = parse
                && let Ok(t) = std::fs::read_to_string(f.path())
            {
                out.extend(p(&t, &child));
            }
        }
    }
    let mut out = vec![];
    walk(root, "", 0, skip, &mut out);
    out
}

// OSV --------------------------------------------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct Advisory {
    severity: Option<Severity>,
    summary: String,
    /// package name -> first fixed version
    fixed: BTreeMap<String, String>,
}

fn cache() -> &'static Mutex<HashMap<String, Advisory>> {
    static C: std::sync::OnceLock<Mutex<HashMap<String, Advisory>>> = std::sync::OnceLock::new();
    C.get_or_init(Default::default)
}

/// OSV's severity for an advisory: GitHub's word (`database_specific.severity`), else a CVSS v3 base score's band
/// when OSV gives a number, else unknown.
fn advisory_of(v: &Value) -> Advisory {
    let word = v["database_specific"]["severity"].as_str().map(|s| s.to_ascii_lowercase());
    let severity = match word.as_deref() {
        Some("critical") => Some(Severity::Critical),
        Some("high") => Some(Severity::High),
        Some("moderate" | "medium") => Some(Severity::Medium),
        Some("low") => Some(Severity::Low),
        _ => v["severity"].as_array().and_then(|a| a.iter().find_map(|s| s["score"].as_str().and_then(|x| x.parse::<f64>().ok()))).map(|n| match n {
            n if n >= 9.0 => Severity::Critical,
            n if n >= 7.0 => Severity::High,
            n if n >= 4.0 => Severity::Medium,
            _ => Severity::Low,
        }),
    };
    let mut fixed = BTreeMap::new();
    for a in v["affected"].as_array().into_iter().flatten() {
        let Some(n) = a["package"]["name"].as_str() else { continue };
        for r in a["ranges"].as_array().into_iter().flatten() {
            for ev in r["events"].as_array().into_iter().flatten() {
                if let Some(f) = ev["fixed"].as_str() {
                    fixed.entry(n.to_string()).or_insert_with(|| f.to_string());
                }
            }
        }
    }
    let summary = v["summary"].as_str().or(v["details"].as_str()).unwrap_or("").lines().next().unwrap_or("").chars().take(160).collect();
    Advisory { severity, summary, fixed }
}

/// The advisories for these dependencies, one finding per (advisory, package, version). Errors: OSV didn't answer
/// (the check says so; nothing is guessed).
pub fn check(deps: &[Dep], http: Http) -> Result<Vec<Finding>, String> {
    let mut uniq: Vec<&Dep> = vec![];
    for d in deps {
        if !uniq.iter().any(|u| u.ecosystem == d.ecosystem && u.name == d.name && u.version == d.version) {
            uniq.push(d);
        }
    }
    let mut hits: Vec<(&Dep, String)> = vec![];
    for chunk in uniq.chunks(BATCH_MAX) {
        let queries: Vec<Value> = chunk.iter().map(|d| json!({"package": {"name": d.name, "ecosystem": d.ecosystem}, "version": d.version})).collect();
        let ans = http(BATCH_URL, Some(&json!({"queries": queries})))?;
        let results = ans["results"].as_array().ok_or("OSV's answer had no results")?;
        for (d, r) in chunk.iter().zip(results) {
            for v in r["vulns"].as_array().into_iter().flatten() {
                if let Some(id) = v["id"].as_str() {
                    hits.push((d, id.to_string()));
                }
            }
        }
    }
    let ids: BTreeSet<String> = hits.iter().map(|h| h.1.clone()).collect();
    let mut looked = 0;
    for id in &ids {
        if cache().lock().unwrap().contains_key(id) || looked >= DETAILS_MAX {
            continue;
        }
        looked += 1;
        if let Ok(v) = http(&format!("{VULN_URL}{id}"), None) {
            cache().lock().unwrap().insert(id.clone(), advisory_of(&v));
        }
    }
    let c = cache().lock().unwrap();
    Ok(hits
        .into_iter()
        .map(|(d, id)| {
            let a = c.get(&id).cloned().unwrap_or_default();
            let fix = a.fixed.get(&d.name).map(|f| format!("fixed in {f}")).unwrap_or_else(|| "no fixed version listed".into());
            let about = if a.summary.is_empty() { format!("https://osv.dev/vulnerability/{id}") } else { a.summary.clone() };
            Finding::new(
                "dependencies",
                &id,
                a.severity.unwrap_or(Severity::Medium),
                format!("{} {} ({}): {id}", d.name, d.version, d.ecosystem),
                &d.file,
                0,
                format!("{about} · {fix}"),
                &format!("{}@{}", d.name, d.version),
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_files_are_read() {
        let npm = r#"{"lockfileVersion":3,"packages":{"":{"name":"app"},"node_modules/lodash":{"version":"4.17.20"},"node_modules/a/node_modules/@scope/b":{"version":"1.0.0"},"node_modules/local":{"link":true}}}"#;
        let d = npm_lock(npm, "package-lock.json");
        assert_eq!(d.iter().map(|x| (x.name.as_str(), x.version.as_str())).collect::<Vec<_>>(), [("@scope/b", "1.0.0"), ("lodash", "4.17.20")]);
        let v1 = r#"{"lockfileVersion":1,"dependencies":{"left-pad":{"version":"1.0.0","dependencies":{"x":{"version":"2.0.0"}}}}}"#;
        assert_eq!(npm_lock(v1, "f").len(), 2);
        let cargo = "[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"time\"\nversion = \"0.1.40\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n";
        let c = toml_packages(cargo, "Cargo.lock", "crates.io");
        assert_eq!(c.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["time"]);
        let poetry = "[[package]]\nname = \"django\"\nversion = \"3.2.0\"\n[package.dependencies]\nx = \"1\"\n";
        assert_eq!(toml_packages(poetry, "poetry.lock", "PyPI")[0].name, "django");
        let r = requirements("Django==3.2.0 ; python_version > '3'\nrequests[socks]==2.0.0  # pinned\nflask>=2\n-e .\n", "requirements.txt");
        assert_eq!(r.iter().map(|x| (x.name.as_str(), x.version.as_str())).collect::<Vec<_>>(), [("Django", "3.2.0"), ("requests", "2.0.0")]);
        let g = go_sum("golang.org/x/net v0.1.0 h1:abc=\ngolang.org/x/net v0.1.0/go.mod h1:def=\n", "go.sum");
        assert_eq!(g.len(), 1);
        assert_eq!(g[0].version, "0.1.0");
    }

    #[test]
    fn osv_is_asked_in_one_batch_and_each_advisory_once() {
        let deps = vec![
            Dep { ecosystem: "npm", name: "lodash".into(), version: "4.17.20".into(), file: "package-lock.json".into() },
            Dep { ecosystem: "npm", name: "lodash".into(), version: "4.17.20".into(), file: "web/package-lock.json".into() },
            Dep { ecosystem: "npm", name: "safe".into(), version: "1.0.0".into(), file: "package-lock.json".into() },
        ];
        let calls = Mutex::new(vec![]);
        let http = |url: &str, body: Option<&Value>| -> Result<Value, String> {
            calls.lock().unwrap().push(url.to_string());
            if url == BATCH_URL {
                assert_eq!(body.unwrap()["queries"].as_array().unwrap().len(), 2, "duplicates asked once");
                return Ok(json!({"results": [{"vulns": [{"id": "GHSA-test-osv-1"}]}, {}]}));
            }
            assert!(url.ends_with("GHSA-test-osv-1"));
            Ok(json!({"summary": "Prototype pollution", "database_specific": {"severity": "HIGH"}, "affected": [{"package": {"name": "lodash"}, "ranges": [{"events": [{"introduced": "0"}, {"fixed": "4.17.21"}]}]}]}))
        };
        let f = check(&deps, &http).unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!((f[0].rule.as_str(), f[0].severity), ("GHSA-test-osv-1", Severity::High));
        assert!(f[0].detail.contains("Prototype pollution") && f[0].detail.contains("fixed in 4.17.21"), "{}", f[0].detail);
        // Again: the advisory comes from memory.
        let n = calls.lock().unwrap().len();
        check(&deps, &http).unwrap();
        assert_eq!(calls.lock().unwrap().len(), n + 1);
        // OSV down: an error, never "no advisories".
        assert!(check(&deps, &|_: &str, _: Option<&Value>| Err("offline".to_string())).is_err());
    }
}
