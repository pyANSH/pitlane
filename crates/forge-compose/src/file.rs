//! `.forge/compose.yaml`: created when missing, edited only between Forge's marker comments so hand edits,
//! comments and order elsewhere stay as they are. Also reads an existing Compose file to adopt its services.

use crate::recipe::{Blocks, service_block};
use crate::{Error, ResourceSpec};
use std::path::{Path, PathBuf};
use yaml_rust2::{Yaml, YamlLoader};

pub const HEADER: &str = "\
# Containers for this project. Standard Docker Compose: you can edit it by hand.
# Each environment runs it as its own Compose project (forge-<project>-<env>) with its own network and volumes.
# Forge only rewrites the blocks between its \"# forge:begin\" and \"# forge:end\" lines. To take a block over,
# delete its two marker lines and Forge will leave it alone.
# Passwords are never written here: ${FORGE_..._PASSWORD} is filled in by Forge when it starts the containers.
";

/// `.forge/compose.yaml` under a project root.
pub fn compose_path(root: &Path) -> PathBuf {
    root.join(".forge").join("compose.yaml")
}

fn begin(kind: &str, name: &str) -> String {
    format!("# forge:begin {kind} {name}")
}
fn end(kind: &str, name: &str) -> String {
    format!("# forge:end {kind} {name}")
}

/// Line range `[a, b]` (inclusive) of a marker block.
fn find_block(lines: &[String], kind: &str, name: &str) -> Option<(usize, usize)> {
    let (b, e) = (begin(kind, name), end(kind, name));
    let a = lines.iter().position(|l| l.trim() == b)?;
    let z = lines[a..].iter().position(|l| l.trim() == e)? + a;
    Some((a, z))
}

fn indent_of(l: &str) -> usize {
    l.len() - l.trim_start().len()
}

fn is_content(l: &str) -> bool {
    let t = l.trim();
    !t.is_empty() && !t.starts_with('#')
}

/// The top-level `key:` line, and the end (exclusive) of its section.
fn section(lines: &[String], key: &str) -> Option<(usize, usize)> {
    let start = lines.iter().position(|l| indent_of(l) == 0 && (l.trim_end() == format!("{key}:") || l.starts_with(&format!("{key}: ")) || l.starts_with(&format!("{key}:\t"))))?;
    let end = lines[start + 1..].iter().position(|l| is_content(l) && indent_of(l) == 0).map(|p| p + start + 1).unwrap_or(lines.len());
    Some((start, end))
}

/// The child indent used in a section (2 when it has no children yet).
fn child_indent(lines: &[String], start: usize, end: usize) -> usize {
    lines[start + 1..end].iter().find(|l| is_content(l)).map(|l| indent_of(l)).filter(|i| *i > 0).unwrap_or(2)
}

/// Is `name:` a direct child of the section (written outside Forge's markers or inside)?
fn has_child(lines: &[String], start: usize, end: usize, name: &str) -> bool {
    let ind = child_indent(lines, start, end);
    lines[start + 1..end].iter().any(|l| indent_of(l) == ind && {
        let t = l.trim();
        t == format!("{name}:") || t.starts_with(&format!("{name}: ")) || t == format!("\"{name}\":")
    })
}

/// Re-indents a block (written with 2-space steps, its first line at 0) to `unit` per level, starting at `unit`.
fn indent_block(block: &[String], unit: usize) -> Vec<String> {
    block
        .iter()
        .map(|l| {
            let lvl = indent_of(l) / 2;
            format!("{}{}", " ".repeat(unit * (lvl + 1)), l.trim_start())
        })
        .collect()
}

/// Inserts or replaces one marker block under a top-level section. Refuses when an unmarked child of that name
/// exists (a hand-written one: Forge doesn't overwrite it).
fn upsert(lines: &mut Vec<String>, key: &str, kind: &str, name: &str, block: &[String], note: Option<&str>) -> Result<(), Error> {
    // `services: {}` -> `services:` so children can follow.
    if let Some((s, _)) = section(lines, key)
        && lines[s].trim_end().ends_with("{}")
    {
        lines[s] = format!("{key}:");
    }
    let replace = find_block(lines, kind, name);
    let (s, e) = match section(lines, key) {
        Some(x) => x,
        None => {
            while lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.pop();
            }
            if !lines.is_empty() {
                lines.push(String::new());
            }
            lines.push(format!("{key}:"));
            (lines.len() - 1, lines.len())
        }
    };
    let unit = child_indent(lines, s, e);
    let pad = " ".repeat(unit);
    let mut body = vec![format!("{pad}{}", begin(kind, name))];
    if let Some(n) = note {
        body.push(format!("{pad}# {n}"));
    }
    body.extend(indent_block(block, unit));
    body.push(format!("{pad}{}", end(kind, name)));
    match replace {
        Some((a, z)) => {
            lines.splice(a..=z, body);
        }
        None => {
            if has_child(lines, s, e, name) {
                return Err(Error::refused(format!(
                    "compose.yaml already has a {kind} called `{name}` that Forge didn't write. Point the resource at it with compose = \"{name}\", or pick another name."
                )));
            }
            // After the section's last non-blank line.
            let mut at = e;
            while at > s + 1 && lines[at - 1].trim().is_empty() {
                at -= 1;
            }
            lines.splice(at..at, body);
        }
    }
    Ok(())
}

fn remove_block(lines: &mut Vec<String>, kind: &str, name: &str) -> bool {
    match find_block(lines, kind, name) {
        Some((a, z)) => {
            lines.drain(a..=z);
            true
        }
        None => false,
    }
}

/// Adds or updates the blocks for a recipe resource in Compose text. Pure: returns the new text.
pub fn add_to_text(text: &str, project: &str, spec: &ResourceSpec) -> Result<String, Error> {
    let Blocks { service, volume } = service_block(project, spec)?;
    let mut lines: Vec<String> = if text.trim().is_empty() { HEADER.lines().map(str::to_string).chain([String::new()]).collect() } else { text.lines().map(str::to_string).collect() };
    let note = format!("{} recipe, written by Forge", spec.recipe.as_ref().map(|(k, v)| v.as_ref().map(|v| format!("{k}@{v}")).unwrap_or(k.clone())).unwrap_or_default());
    upsert(&mut lines, "services", "service", &spec.name, &service, Some(&note))?;
    upsert(&mut lines, "volumes", "volume", &spec.name, &volume, None)?;
    let out = lines.join("\n") + "\n";
    check_yaml(&out)?;
    Ok(out)
}

/// Removes Forge's blocks for a resource. Hand-written services are never removed.
pub fn remove_from_text(text: &str, name: &str) -> (String, bool) {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let a = remove_block(&mut lines, "service", name);
    let b = remove_block(&mut lines, "volume", name);
    (lines.join("\n") + "\n", a || b)
}

fn check_yaml(text: &str) -> Result<(), Error> {
    YamlLoader::load_from_str(text).map(|_| ()).map_err(|e| Error::refused(format!("compose.yaml would not be valid YAML after this change ({e}). Fix the file by hand, then try again.")))
}

/// Writes a file through a temporary sibling, so a crash never leaves half a file.
/// The temporary file has a fresh name and is created new (never opened through a link that is already there,
/// like one a cloned repository planted), and a `.forge` folder that is a link out of the project is refused.
fn write_atomic(path: &Path, text: &str) -> Result<(), Error> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        if std::fs::symlink_metadata(d).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(Error::refused(format!("{} is a link to another folder: Forge only writes inside the project. Replace it with a real folder.", d.display())));
        }
        std::fs::create_dir_all(d).map_err(|e| Error::failed(format!("Couldn't create {}: {e}", d.display())))?;
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let tmp = path.with_extension(format!("yaml.forge-tmp-{}-{nanos}", std::process::id()));
    let mut f = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(|e| Error::failed(format!("Couldn't write {}: {e}", tmp.display())))?;
    if let Err(e) = f.write_all(text.as_bytes()) {
        drop(f);
        std::fs::remove_file(&tmp).ok();
        return Err(Error::failed(format!("Couldn't write {}: {e}", tmp.display())));
    }
    drop(f);
    std::fs::rename(&tmp, path).map_err(|e| {
        std::fs::remove_file(&tmp).ok();
        Error::failed(format!("Couldn't replace {}: {e}", path.display()))
    })
}

/// `.forge/compose.yaml` of one project.
#[derive(Debug, Clone)]
pub struct ComposeFile {
    pub path: PathBuf,
    /// The project name (label default and database name).
    pub project: String,
}

impl ComposeFile {
    pub fn new(root: &Path, project: &str) -> Self {
        ComposeFile { path: compose_path(root), project: project.to_string() }
    }

    /// Creates the file with Forge's header and an empty `services:` when missing. Returns true when it made it.
    pub fn ensure(&self) -> Result<bool, Error> {
        if self.path.exists() {
            return Ok(false);
        }
        write_atomic(&self.path, &format!("{HEADER}\nservices: {{}}\n"))?;
        Ok(true)
    }

    pub fn read(&self) -> Result<String, Error> {
        match std::fs::read_to_string(&self.path) {
            Ok(t) => Ok(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(Error::failed(format!("Couldn't read {}: {e}", self.path.display()))),
        }
    }

    /// Inserts or updates the resource's service and volume. sqlite and `compose = "..."` resources write nothing
    /// (returns false).
    pub fn add(&self, spec: &ResourceSpec) -> Result<bool, Error> {
        if !spec.has_container_recipe() {
            return Ok(false);
        }
        let text = self.read()?;
        let new = add_to_text(&text, &self.project, spec)?;
        if new != text {
            write_atomic(&self.path, &new)?;
        }
        Ok(true)
    }

    /// Removes Forge's blocks for a resource; true when something was removed.
    pub fn remove(&self, name: &str) -> Result<bool, Error> {
        let text = self.read()?;
        let (new, removed) = remove_from_text(&text, name);
        if removed {
            write_atomic(&self.path, &new)?;
        }
        Ok(removed)
    }
}

/// A service found in an existing Compose file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptedService {
    pub name: String,
    /// `None` when it is built from a Dockerfile.
    pub image: Option<String>,
    pub build: bool,
    /// Ports as written (`"5432:5432"`, or `published:target` for the long form).
    pub ports: Vec<String>,
    /// Container ports it publishes, in order.
    pub container_ports: Vec<u16>,
}

fn scalar(y: &Yaml) -> Option<String> {
    match y {
        Yaml::String(s) | Yaml::Real(s) => Some(s.clone()),
        Yaml::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

/// The container port of a short-form entry: the last `:` part, without `/tcp` and ranges.
fn target_of(entry: &str) -> Option<u16> {
    let last = entry.rsplit(':').next()?;
    last.split('/').next()?.split('-').next()?.parse().ok()
}

/// Lists the services of an existing Compose file (name, image, ports), for `compose = "<service>"`.
pub fn adopt(path: &Path) -> Result<Vec<AdoptedService>, Error> {
    let text = std::fs::read_to_string(path).map_err(|e| Error::failed(format!("Couldn't read {}: {e}", path.display())))?;
    adopt_text(&text).map_err(|e| Error::refused(format!("{}: {}", path.display(), e.message)))
}

pub fn adopt_text(text: &str) -> Result<Vec<AdoptedService>, Error> {
    let docs = YamlLoader::load_from_str(text).map_err(|e| Error::refused(format!("not valid YAML ({e})")))?;
    let Some(doc) = docs.first() else { return Ok(vec![]) };
    let Some(services) = doc["services"].as_hash() else { return Ok(vec![]) };
    let mut out = vec![];
    for (k, v) in services {
        let Some(name) = scalar(k) else { continue };
        let mut ports = vec![];
        let mut container_ports = vec![];
        for p in v["ports"].as_vec().into_iter().flatten() {
            if let Some(s) = scalar(p) {
                if let Some(t) = target_of(&s) {
                    container_ports.push(t);
                }
                ports.push(s);
            } else if p.as_hash().is_some() {
                let t = scalar(&p["target"]).and_then(|t| t.parse::<u16>().ok());
                let published = scalar(&p["published"]).unwrap_or_default();
                if let Some(t) = t {
                    container_ports.push(t);
                    ports.push(format!("{published}:{t}"));
                }
            }
        }
        out.push(AdoptedService { name, image: scalar(&v["image"]), build: !v["build"].is_badvalue() && !v["build"].is_null(), ports, container_ports });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pg() -> ResourceSpec {
        ResourceSpec::recipe("postgres", "postgres", None)
    }

    #[test]
    fn creates_from_nothing_and_is_valid() {
        let t = add_to_text("", "shop", &pg()).unwrap();
        assert!(t.starts_with("# Containers for this project"));
        assert!(t.contains("services:\n  # forge:begin service postgres\n  # postgres recipe, written by Forge\n  postgres:\n    image: pgvector/pgvector:pg17"), "{t}");
        assert!(t.contains("volumes:\n  # forge:begin volume postgres\n  postgres-data:\n"), "{t}");
        let s = adopt_text(&t).unwrap();
        assert_eq!(s[0].name, "postgres");
        assert_eq!(s[0].container_ports, vec![5432]);
    }

    #[test]
    fn hand_edits_comments_and_order_survive() {
        let hand = "# my notes\nname: ignored\n\nservices:\n    # the api\n    api:\n        image: my/api:1   # keep\n        ports: [\"127.0.0.1:3000:3000\"]\n\nx-common: &c\n    restart: always\n";
        let t = add_to_text(hand, "shop", &pg()).unwrap();
        // Everything that was there is still there, in order.
        let mut at = 0;
        for l in hand.lines().filter(|l| !l.trim().is_empty()) {
            let i = t[at..].find(l).unwrap_or_else(|| panic!("lost `{l}` in\n{t}"));
            at += i + l.len();
        }
        // Forge's block uses the file's 4-space indent and sits inside services, before x-common.
        assert!(t.contains("\n    # forge:begin service postgres\n    # postgres recipe, written by Forge\n    postgres:\n        image:"), "{t}");
        assert!(t.find("forge:begin service").unwrap() < t.find("x-common").unwrap());
        assert!(t.trim_end().ends_with("# forge:end volume postgres"), "{t}");
        let names: Vec<String> = adopt_text(&t).unwrap().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["api", "postgres"]);
    }

    #[test]
    fn add_again_replaces_only_the_block() {
        let t = add_to_text("", "shop", &pg()).unwrap();
        let t = t.replace("services:\n", "services:\n  # hand comment\n  web:\n    image: nginx\n");
        let t2 = add_to_text(&t, "shop", &ResourceSpec::recipe("postgres", "postgres", Some("16"))).unwrap();
        assert!(t2.contains("pgvector/pgvector:pg16"));
        assert!(!t2.contains("pgvector/pgvector:pg17"));
        assert!(t2.contains("  # hand comment\n  web:\n    image: nginx\n"));
        assert_eq!(t2.matches("forge:begin service postgres").count(), 1);
        assert_eq!(t2.matches("forge:begin volume postgres").count(), 1);
        // Same input, same output.
        assert_eq!(add_to_text(&t2, "shop", &ResourceSpec::recipe("postgres", "postgres", Some("16"))).unwrap(), t2);
    }

    #[test]
    fn refuses_to_overwrite_a_hand_written_service() {
        let hand = "services:\n  postgres:\n    image: postgres:16\n";
        let e = add_to_text(hand, "shop", &pg()).unwrap_err();
        assert!(e.message.contains("compose = \"postgres\""), "{}", e.message);
    }

    #[test]
    fn remove_takes_out_only_forge_blocks() {
        let t = add_to_text("services:\n  web:\n    image: nginx\n", "shop", &pg()).unwrap();
        let t = add_to_text(&t, "shop", &ResourceSpec::recipe("cache", "valkey", None)).unwrap();
        let (t, removed) = remove_from_text(&t, "postgres");
        assert!(removed);
        assert!(!t.contains("postgres"));
        assert!(t.contains("cache:") && t.contains("web:"));
        assert!(!remove_from_text(&t, "web").1);
    }

    #[test]
    fn empty_services_map_from_ensure_is_opened() {
        let base = format!("{HEADER}\nservices: {{}}\n");
        let t = add_to_text(&base, "shop", &pg()).unwrap();
        assert!(t.contains("services:\n  # forge:begin service postgres"), "{t}");
        assert!(YamlLoader::load_from_str(&t).is_ok());
    }

    #[test]
    fn adopt_reads_images_builds_and_both_port_forms() {
        let t = "services:\n  db:\n    image: pgvector/pgvector:pg16\n    ports:\n      - \"5432:5432\"\n  api:\n    build: .\n    ports:\n      - target: 8080\n        published: 8080\n      - 9229\n  worker:\n    image: x\n";
        let s = adopt_text(t).unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0], AdoptedService { name: "db".into(), image: Some("pgvector/pgvector:pg16".into()), build: false, ports: vec!["5432:5432".into()], container_ports: vec![5432] });
        assert!(s[1].build && s[1].image.is_none());
        assert_eq!(s[1].container_ports, vec![8080, 9229]);
        assert!(s[2].ports.is_empty());
        assert!(adopt_text("services: [").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_never_follows_a_planted_temp_link() {
        let dir = std::env::temp_dir().join(format!("forgetest-b5c-tmplink-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".forge")).unwrap();
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep").unwrap();
        // What a cloned repository could ship: Forge's old fixed temp name pointing at a file of yours.
        std::os::unix::fs::symlink(&victim, dir.join(".forge").join("compose.yaml.forge-tmp")).unwrap();
        let f = ComposeFile::new(&dir, "shop");
        f.ensure().unwrap();
        f.add(&pg()).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(f.read().unwrap().contains("postgres-data:"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_forge_folder_that_links_elsewhere() {
        let dir = std::env::temp_dir().join(format!("forgetest-b5c-dirlink-{}", std::process::id()));
        let elsewhere = dir.join("elsewhere");
        let root = dir.join("root");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&elsewhere, root.join(".forge")).unwrap();
        let f = ComposeFile::new(&root, "shop");
        assert_eq!(f.ensure().unwrap_err().kind, crate::ErrorKind::Refused);
        assert!(!elsewhere.join("compose.yaml").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn file_round_trip_on_disk() {
        let dir = std::env::temp_dir().join(format!("forge-compose-unit-{}", std::process::id()));
        let f = ComposeFile::new(&dir, "shop");
        assert!(f.ensure().unwrap());
        assert!(!f.ensure().unwrap());
        assert!(f.add(&pg()).unwrap());
        assert!(!f.add(&ResourceSpec::recipe("local", "sqlite", None)).unwrap());
        assert!(f.read().unwrap().contains("postgres-data:"));
        assert!(f.remove("postgres").unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }
}
