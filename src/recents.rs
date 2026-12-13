//! Recent projects other tools remember: Claude Code (`~/.claude.json`) and the VS Code family (Code, Insiders,
//! Cursor, Windsurf, VSCodium: `User/globalStorage/state.vscdb`). Cheap and optional: two small files, read only
//! (the SQLite file is opened read-only and immutable), and every source fails silently. Never runs anything.

use serde_json::Value;
use std::path::{Path, PathBuf};

/// One folder another tool opened lately.
#[derive(Clone, Debug, PartialEq)]
pub struct Recent {
    /// Absolute path, `/` separators.
    pub path: String,
    /// `claude` | `vscode` | `cursor` | `windsurf` | `vscodium` | `insiders`.
    pub source: &'static str,
    /// When it was last used (ms), when the source says so.
    pub at: Option<i64>,
    /// Position in the source's own list (0 = most recent).
    pub rank: usize,
}

fn mtime_ms(p: &Path) -> Option<i64> {
    let t = std::fs::metadata(p).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
}

/// Claude Code's folder for a project's sessions: every `/`, `\`, `:` and `.` becomes `-`.
pub fn claude_dir_name(path: &str) -> String {
    path.chars().map(|c| if matches!(c, '/' | '\\' | ':' | '.') { '-' } else { c }).collect()
}

/// The projects Claude Code knows (`projects` keys of `~/.claude.json`), newest session first.
pub fn claude_code(home: &Path) -> Vec<Recent> {
    let Ok(text) = std::fs::read_to_string(home.join(".claude.json")) else { return vec![] };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return vec![] };
    let home_s = home.to_string_lossy().replace('\\', "/");
    let mut out: Vec<Recent> = v["projects"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| k.replace('\\', "/"))
        .filter(|p| !p.is_empty() && p.trim_end_matches('/') != home_s.trim_end_matches('/') && p != "/")
        .map(|p| {
            let at = mtime_ms(&home.join(".claude").join("projects").join(claude_dir_name(&p)));
            Recent { path: p, source: "claude", at, rank: 0 }
        })
        .collect();
    out.sort_by(|a, b| b.at.cmp(&a.at).then(a.path.cmp(&b.path)));
    for (i, r) in out.iter_mut().enumerate() {
        r.rank = i;
    }
    out
}

/// The VS Code family's config folders on this OS: (app folder name, source).
pub const VSCODE_APPS: &[(&str, &str)] = &[("Code", "vscode"), ("Code - Insiders", "insiders"), ("Cursor", "cursor"), ("Windsurf", "windsurf"), ("VSCodium", "vscodium")];

/// Where each app keeps `User/globalStorage/state.vscdb` (Linux `~/.config`, macOS Application Support, Windows
/// `%APPDATA%`).
pub fn vscode_dirs(home: &Path) -> Vec<(PathBuf, &'static str)> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home.join("AppData").join("Roaming"))
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"))
    };
    VSCODE_APPS.iter().map(|(app, src)| (base.join(app), *src)).collect()
}

/// The same apps' folders on the Windows side, for an engine inside WSL (`/mnt/c/Users/<u>/AppData/Roaming`).
/// One small file each; the folders themselves are never walked.
pub fn windows_vscode_dirs() -> Vec<(PathBuf, &'static str)> {
    let mut out = vec![];
    for home in crate::runtime::windows_homes_from_wsl() {
        let base = home.join("AppData").join("Roaming");
        out.extend(VSCODE_APPS.iter().map(|(app, src)| (base.join(app), *src)));
    }
    out
}

/// `history.recentlyOpenedPathsList` JSON: the folders, in order (files and workspaces skipped).
pub fn parse_vscode_list(json: &str) -> Vec<String> {
    let Ok(v) = serde_json::from_str::<Value>(json) else { return vec![] };
    v["entries"].as_array().into_iter().flatten().filter_map(|e| e["folderUri"].as_str().map(String::from)).collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(x) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(x);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A folder URI to a path on this engine: `file:///home/me/app`, `file:///c%3A/Users/me/app` (-> `C:/Users/me/app`),
/// `vscode-remote://wsl+<distro>/home/me/app` (kept only when the engine runs in that distro). Other remotes: None.
pub fn decode_uri(uri: &str, distro: Option<&str>) -> Option<String> {
    if let Some(rest) = uri.strip_prefix("file://") {
        let p = percent_decode(rest);
        // file:///c:/x -> /c:/x -> C:/x
        let b = p.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            return Some(format!("{}{}", (b[1] as char).to_ascii_uppercase(), &p[2..]));
        }
        return p.starts_with('/').then_some(p);
    }
    if let Some(rest) = uri.strip_prefix("vscode-remote://") {
        let rest = percent_decode(rest);
        let (authority, path) = rest.split_once('/')?;
        let d = authority.strip_prefix("wsl+")?;
        let mine = distro?;
        return d.eq_ignore_ascii_case(mine).then(|| format!("/{path}"));
    }
    None
}

/// One `state.vscdb`'s recent folders, opened read-only so a running editor is never disturbed.
fn read_state_db(db: &Path) -> Vec<String> {
    use rusqlite::{Connection, OpenFlags};
    if !db.is_file() {
        return vec![];
    }
    let uri = format!("file:{}?immutable=1", db.to_string_lossy().replace('\\', "/").replace('?', "%3f").replace('#', "%23"));
    let Ok(c) = Connection::open_with_flags(uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return vec![] };
    let v: Option<Value> = c
        .query_row("SELECT value FROM ItemTable WHERE key='history.recentlyOpenedPathsList'", [], |r| {
            let v: rusqlite::types::Value = r.get(0)?;
            Ok(match v {
                rusqlite::types::Value::Text(t) => Some(Value::String(t)),
                rusqlite::types::Value::Blob(b) => Some(Value::String(String::from_utf8_lossy(&b).into_owned())),
                _ => None,
            })
        })
        .ok()
        .flatten();
    v.and_then(|x| x.as_str().map(parse_vscode_list)).unwrap_or_default()
}

/// Recent folders of every VS Code-family app in `dirs`. No timestamps in that list: the rank is the order.
pub fn vscode_family(dirs: &[(PathBuf, &'static str)], distro: Option<&str>) -> Vec<Recent> {
    let mut out = vec![];
    for (dir, src) in dirs {
        let db = dir.join("User").join("globalStorage").join("state.vscdb");
        let at = mtime_ms(&db);
        for (i, uri) in read_state_db(&db).iter().enumerate() {
            if let Some(p) = decode_uri(uri, distro) {
                // Only the newest entry gets the file's time; the rest are ordered by rank.
                out.push(Recent { path: p, source: src, at: if i == 0 { at } else { None }, rank: i });
            }
        }
    }
    out
}

/// Every source on this computer, Claude Code first.
pub fn all(home: &Path) -> Vec<Recent> {
    let distro = if crate::platform::in_wsl() { std::env::var("WSL_DISTRO_NAME").ok() } else { None };
    let mut v = claude_code(home);
    let mut dirs = vscode_dirs(home);
    // FORGE_RECENTS_HOME_ONLY: sandboxes with a stand-in home don't read the real Windows side.
    if distro.is_some() && std::env::var_os("FORGE_RECENTS_HOME_ONLY").is_none() {
        dirs.extend(windows_vscode_dirs());
    }
    v.extend(vscode_family(&dirs, distro.as_deref()));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("forge-recents-{tag}-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn claude_json_projects() {
        let home = tmp("claude");
        let home_s = home.to_string_lossy().replace('\\', "/");
        std::fs::write(
            home.join(".claude.json"),
            format!(r#"{{"numStartups": 3, "projects": {{"{home_s}": {{}}, "/srv/shop-api": {{"allowedTools": []}}, "/srv/blog": {{}}}}}}"#),
        )
        .unwrap();
        // shop-api has a session folder: it's the newest.
        std::fs::create_dir_all(home.join(".claude").join("projects").join(claude_dir_name("/srv/shop-api"))).unwrap();
        let r = claude_code(&home);
        assert_eq!(r.len(), 2, "home itself is skipped: {r:?}");
        assert_eq!(r[0].path, "/srv/shop-api");
        assert!(r[0].at.is_some() && r[1].at.is_none());
        assert_eq!((r[0].rank, r[1].rank), (0, 1));
        assert_eq!(claude_dir_name("/home/me/my.app"), "-home-me-my-app");
        assert!(claude_code(&home.join("nope")).is_empty(), "no file: nothing, no error");
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn vscode_state_db() {
        let dir = tmp("vscode");
        let app = dir.join("Code");
        let gs = app.join("User").join("globalStorage");
        std::fs::create_dir_all(&gs).unwrap();
        {
            let c = rusqlite::Connection::open(gs.join("state.vscdb")).unwrap();
            c.execute_batch("CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)").unwrap();
            let list = r#"{"entries":[{"folderUri":"file:///home/me/shop"},{"fileUri":"file:///home/me/notes.md"},{"folderUri":"vscode-remote://wsl%2Bubuntu/home/me/api"},{"folderUri":"vscode-remote://ssh-remote%2Bbox/srv/x"},{"workspace":{"configPath":"file:///w.code-workspace"}}]}"#;
            c.execute("INSERT INTO ItemTable(key, value) VALUES('history.recentlyOpenedPathsList', ?)", [list]).unwrap();
        }
        let r = vscode_family(&[(app.clone(), "vscode"), (dir.join("Cursor"), "cursor")], Some("Ubuntu"));
        let paths: Vec<&str> = r.iter().map(|x| x.path.as_str()).collect();
        assert_eq!(paths, vec!["/home/me/shop", "/home/me/api"]);
        assert_eq!(r[0].source, "vscode");
        assert!(r[0].at.is_some());
        let r = vscode_family(&[(app, "vscode")], None);
        assert_eq!(r.len(), 1, "a WSL folder is dropped outside WSL");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn decodes_uris() {
        assert_eq!(decode_uri("file:///c%3A/Users/me/app", None).as_deref(), Some("C:/Users/me/app"));
        assert_eq!(decode_uri("file:///home/me/my%20app", None).as_deref(), Some("/home/me/my app"));
        assert_eq!(decode_uri("vscode-remote://wsl%2Bubuntu/home/me/app", Some("ubuntu")).as_deref(), Some("/home/me/app"));
        assert_eq!(decode_uri("vscode-remote://wsl%2Bubuntu/home/me/app", Some("Ubuntu")).as_deref(), Some("/home/me/app"));
        assert_eq!(decode_uri("vscode-remote://wsl%2Bdebian/home/me/app", Some("ubuntu")), None);
        assert_eq!(decode_uri("vscode-remote://wsl%2Bubuntu/home/me/app", None), None);
        assert_eq!(decode_uri("vscode-remote://ssh-remote%2Bbox/srv/x", Some("ubuntu")), None);
        assert_eq!(decode_uri("untitled:Untitled-1", None), None);
        assert_eq!(parse_vscode_list("not json"), Vec::<String>::new());
    }
}
