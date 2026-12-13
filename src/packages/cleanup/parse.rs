//! Docker's own words, read (from the 3.10 dockerclean, trimmed): `docker system df -v --format '{{json .}}'`
//! (sizes, which images and volumes are in use), and what may go on a command line. Nothing here runs a command.

use serde_json::Value;

/// Bytes from Docker's size text (`63B`, `170kB`, `442.9MB`, `15.47GB`; Docker counts in 1000s, `KiB`-style in
/// 1024s). `N/A`, empty or anything else: None (never guessed). Docker rounds these to about 4 digits.
pub fn bytes(text: &str) -> Option<u64> {
    let t = text.trim();
    // `ps --size` style: "170kB (virtual 1.1GB)": the first number is the container's own.
    let t = t.split(" (").next().unwrap_or(t).trim();
    let cut = t.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (num, unit) = t.split_at(cut);
    if num.is_empty() {
        return None;
    }
    let n: f64 = num.parse().ok()?;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "b" => 1.0,
        "kb" => 1e3,
        "mb" => 1e6,
        "gb" => 1e9,
        "tb" => 1e12,
        "pb" => 1e15,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024f64.powi(4),
        _ => return None,
    };
    let v = n * mult;
    (v.is_finite() && v >= 0.0).then(|| v.round() as u64)
}

/// A whole number Docker printed (`"0"`, `"2"`); `N/A`: None.
fn count(v: &Value) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn text(v: &Value, k: &str) -> String {
    match &v[k] {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        x => x.to_string(),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Bool(b) => *b,
        Value::String(s) => s.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// `k=v,k=v` as Docker prints labels: is `key=value` one of them.
pub fn has_label(labels: &str, kv: &str) -> bool {
    labels.split(',').any(|p| p.trim() == kv)
}

/// The value of label `key` (`com.docker.compose.project=shop` -> `shop`).
pub fn label<'a>(labels: &'a str, key: &str) -> Option<&'a str> {
    labels.split(',').find_map(|p| p.trim().strip_prefix(key)?.strip_prefix('='))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    pub name: String,
    /// `running`, `exited`, `created`, `paused`, `restarting`, `dead`, `removing`.
    pub state: String,
    pub image: String,
    pub labels: String,
    /// Volume names and bind paths, as Docker lists them.
    pub mounts: Vec<String>,
    /// Its own (writable layer) size, as Docker reports it.
    pub size: Option<u64>,
    pub size_text: String,
    pub status: String,
}

impl Container {
    /// Not running: Docker can remove it without force.
    pub fn stopped(&self) -> bool {
        matches!(self.state.as_str(), "exited" | "created" | "dead")
    }
    pub fn forge(&self) -> bool {
        has_label(&self.labels, "forge.managed=1")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Image {
    pub id: String,
    pub repo: String,
    pub tag: String,
    /// Containers (running or stopped) made from it; None when Docker didn't say.
    pub containers: Option<u64>,
    /// What removing it frees (its unique size), as Docker reports it.
    pub size: Option<u64>,
    pub size_text: String,
    pub created_since: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Volume {
    pub name: String,
    pub labels: String,
    /// Containers (running or stopped) that reference it; None when Docker didn't say.
    pub links: Option<u64>,
    pub size: Option<u64>,
    pub size_text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cache {
    pub id: String,
    pub in_use: bool,
    pub shared: bool,
    pub size: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Df {
    pub containers: Vec<Container>,
    pub images: Vec<Image>,
    pub volumes: Vec<Volume>,
    pub cache: Vec<Cache>,
}

/// `docker system df -v --format '{{json .}}'`: one JSON object with Images, Containers, Volumes, BuildCache.
pub fn df(out: &str) -> Result<Df, String> {
    let v: Value = serde_json::from_str(out.trim()).map_err(|_| "Docker's disk report couldn't be read".to_string())?;
    if !v.is_object() || !(v.get("Images").is_some() || v.get("Containers").is_some() || v.get("Volumes").is_some()) {
        return Err("Docker's disk report couldn't be read".into());
    }
    let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    let containers = list("Containers")
        .iter()
        .map(|c| Container {
            id: text(c, "ID"),
            name: text(c, "Names"),
            state: text(c, "State"),
            image: text(c, "Image"),
            labels: text(c, "Labels"),
            mounts: text(c, "Mounts").split(',').map(str::trim).filter(|m| !m.is_empty()).map(String::from).collect(),
            size: bytes(&text(c, "Size")),
            size_text: text(c, "Size"),
            status: text(c, "Status"),
        })
        .filter(|c| !c.id.is_empty())
        .collect();
    let images = list("Images")
        .iter()
        .map(|i| Image {
            id: text(i, "ID"),
            repo: text(i, "Repository"),
            tag: text(i, "Tag"),
            containers: count(&i["Containers"]),
            size: bytes(&text(i, "UniqueSize")),
            size_text: text(i, "UniqueSize"),
            created_since: text(i, "CreatedSince"),
        })
        .filter(|i| !i.id.is_empty())
        .collect();
    let volumes = list("Volumes")
        .iter()
        .map(|x| Volume { name: text(x, "Name"), labels: text(x, "Labels"), links: count(&x["Links"]), size: bytes(&text(x, "Size")), size_text: text(x, "Size") })
        .filter(|x| !x.name.is_empty())
        .collect();
    let cache = list("BuildCache")
        .iter()
        .map(|c| Cache { id: text(c, "ID"), in_use: truthy(&c["InUse"]), shared: truthy(&c["Shared"]), size: bytes(&text(c, "Size")) })
        .collect();
    Ok(Df { containers, images, volumes, cache })
}

/// What `docker builder prune -f` says it freed (`Total reclaimed space: 1.2GB`, or `Total:\t1.2GB`).
pub fn reclaimed(out: &str) -> Option<u64> {
    out.lines().rev().find_map(|l| {
        let l = l.trim();
        let rest = l.strip_prefix("Total reclaimed space:").or_else(|| l.strip_prefix("Total:"))?;
        bytes(rest)
    })
}

// what may go on a command line ------------------------------------------------------------------------------------------

/// A container id as `ps --no-trunc` prints it: exactly 64 hex. A short id could match another container.
pub fn container_id_ok(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// An image id: exactly 64 hex, optionally `sha256:`. Never starts with `-`.
pub fn image_id_ok(s: &str) -> bool {
    container_id_ok(s.strip_prefix("sha256:").unwrap_or(s))
}

/// Docker's (and Podman's) own words for "there is no such thing" for `kind` (`container`, `image`, `volume`), and
/// nothing wider: a missing volume driver or context says "not found" and is a failure, never "already gone".
/// Docker: `No such container: <id>`, `No such image: <ref>`, `get <name>: no such volume` (older: `No such volume`).
/// Podman: `...: no such container`, `...: image not known`, `...: no such volume`.
pub fn gone(kind: &str, m: &str) -> bool {
    let l = m.to_ascii_lowercase();
    match kind {
        "container" => l.contains("no such container"),
        "image" => l.contains("no such image") || l.contains("image not known"),
        "volume" => l.contains("no such volume"),
        _ => false,
    }
}

/// A volume name as Docker allows them (`[a-zA-Z0-9][a-zA-Z0-9_.-]*`): never one that reads as an option.
pub fn volume_ok(s: &str) -> bool {
    let mut b = s.bytes();
    s.len() <= 255 && b.next().is_some_and(|c| c.is_ascii_alphanumeric()) && b.all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// Names Docker makes for anonymous volumes: 64 hex.
pub fn anonymous_name(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}
